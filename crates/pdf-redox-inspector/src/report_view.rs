//! Searchable, schema-driven projection of the complete optimizer report.
use pdf_redox::OptimizationReport;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportMode {
    Metrics,
    Timings,
    Json,
}

#[derive(Debug)]
pub struct Metric {
    pub path: String,
    pub value: String,
    inactive: bool,
}

#[derive(Debug)]
pub struct Timing {
    pub stage: String,
    pub millis: f64,
    pub relative: f64,
}

#[derive(Debug)]
pub struct ReportView {
    pub input_bytes: usize,
    pub output_bytes: usize,
    pub saved_bytes: isize,
    pub saved_percent: f64,
    pub metrics: Vec<Metric>,
    pub timings: Vec<Timing>,
    pub json: Arc<[String]>,
}

fn inactive(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(value) => value.is_empty(),
        Value::Array(values) => values.is_empty(),
        Value::Object(values) => values.is_empty(),
        Value::Bool(true) => false,
    }
}

fn metrics(value: &Value) -> Vec<Metric> {
    let mut result = Vec::new();
    let mut pending = vec![(String::new(), value)];
    while let Some((path, value)) = pending.pop() {
        match value {
            Value::Object(map) if !map.is_empty() => {
                pending.extend(map.iter().rev().map(|(key, value)| {
                    // JSON Pointer escapes preserve arbitrary map-key identity.
                    (
                        format!("{path}/{}", key.replace('~', "~0").replace('/', "~1")),
                        value,
                    )
                }));
            }
            Value::Array(values) if !values.is_empty() => {
                pending.extend(
                    values
                        .iter()
                        .enumerate()
                        .rev()
                        .map(|(index, value)| (format!("{path}/{index}"), value)),
                );
            }
            value => result.push(Metric {
                path,
                value: value.to_string(),
                inactive: inactive(value),
            }),
        }
    }
    result
}

fn timings(report: &OptimizationReport) -> Vec<Timing> {
    let max = report
        .stage_timings_ms
        .values()
        .copied()
        .filter(|value| value.is_finite() && *value > 0.0)
        .fold(0.0, f64::max);
    let mut timings = report
        .stage_timings_ms
        .iter()
        .map(|(stage, &millis)| Timing {
            stage: stage.clone(),
            millis,
            relative: if millis.is_finite() && max > 0.0 {
                (millis / max).clamp(0.0, 1.0)
            } else {
                0.0
            },
        })
        .collect::<Vec<_>>();
    timings.sort_by(|a, b| {
        b.millis
            .total_cmp(&a.millis)
            .then_with(|| a.stage.cmp(&b.stage))
    });
    timings
}

impl ReportView {
    pub fn new(report: &OptimizationReport) -> Result<Self, serde_json::Error> {
        let value = serde_json::to_value(report)?;
        let json = serde_json::to_string_pretty(&value)?
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .into();
        Ok(Self {
            input_bytes: report.before.report().input_bytes,
            output_bytes: report.after_bytes,
            saved_bytes: report.saved_bytes,
            saved_percent: report.saved_percent,
            metrics: metrics(&value),
            timings: timings(report),
            json,
        })
    }

    pub fn size_change(&self) -> String {
        let change = if self.saved_bytes >= 0 {
            "Saved"
        } else {
            "Grew by"
        };
        format!(
            "{change} {} B ({:.2}%)",
            self.saved_bytes.unsigned_abs(),
            self.saved_percent.abs()
        )
    }

    pub fn filter(&self, mode: ReportMode, query: &str, include_inactive: bool) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        let matches = |value: &str| query.is_empty() || value.to_lowercase().contains(&query);
        match mode {
            ReportMode::Metrics => self
                .metrics
                .iter()
                .enumerate()
                .filter_map(|(index, metric)| {
                    ((include_inactive || !metric.inactive)
                        && (matches(&metric.path) || matches(&metric.value)))
                    .then_some(index)
                })
                .collect(),
            ReportMode::Timings => self
                .timings
                .iter()
                .enumerate()
                .filter_map(|(index, timing)| matches(&timing.stage).then_some(index))
                .collect(),
            ReportMode::Json => self
                .json
                .iter()
                .enumerate()
                .filter_map(|(index, line)| matches(line).then_some(index))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn report_projection_preserves_nested_paths_and_signed_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = crate::worker::tests::fixture()?;
        let (_, mut report) = pdf_redox::optimize_pdf(&fixture, &pdf_redox::Config::default())?;
        report.after_bytes = fixture.len() + 50;
        report.saved_bytes = -50;
        report.saved_percent = -50.0;
        report.privacy_items_removed = BTreeMap::from([("a/b~c".to_owned(), 3)]);
        report.jpeg_metadata_bytes_removed = 0;
        report.notes = vec![
            "first diagnostic".to_owned(),
            "second diagnostic".to_owned(),
        ];
        let report = ReportView::new(&report)?;
        let indexes = report.filter(ReportMode::Metrics, "", false);
        let visible = indexes
            .iter()
            .map(|&index| &report.metrics[index])
            .collect::<Vec<_>>();
        assert!(
            visible
                .iter()
                .any(|metric| metric.path == "/saved_bytes" && metric.value == "-50")
        );
        assert!(
            visible.iter().any(
                |metric| metric.path == "/privacy_items_removed/a~1b~0c" && metric.value == "3"
            )
        );
        assert!(
            visible
                .iter()
                .any(|metric| metric.path == "/notes/1"
                    && metric.value.contains("second diagnostic"))
        );
        assert!(
            !visible
                .iter()
                .any(|metric| metric.path == "/jpeg_metadata_bytes_removed")
        );
        let zero = report.filter(ReportMode::Metrics, "jpeg_metadata_bytes_removed", true);
        assert_eq!(zero.len(), 1);
        assert_eq!(report.metrics[zero[0]].value, "0");
        assert_eq!(report.saved_bytes, -50);
        Ok(())
    }

    #[test]
    fn stages_are_ranked_by_measured_cost_not_summed_as_elapsed_time()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = crate::worker::tests::fixture()?;
        let (_, mut report) = pdf_redox::optimize_pdf(&fixture, &pdf_redox::Config::default())?;
        report.stage_timings_ms = BTreeMap::from([
            ("parse".to_owned(), 10.0),
            ("flate".to_owned(), 100.0),
            ("serialize".to_owned(), 50.0),
        ]);
        let report = ReportView::new(&report)?;
        assert_eq!(
            report
                .timings
                .iter()
                .map(|timing| timing.stage.as_str())
                .collect::<Vec<_>>(),
            ["flate", "serialize", "parse"]
        );
        assert_eq!(report.timings[0].relative.to_bits(), 1.0_f64.to_bits());
        assert_eq!(report.timings[1].relative.to_bits(), 0.5_f64.to_bits());
        assert_eq!(
            report.filter(ReportMode::Timings, " SERIAL ", false),
            vec![1]
        );
        Ok(())
    }
}
