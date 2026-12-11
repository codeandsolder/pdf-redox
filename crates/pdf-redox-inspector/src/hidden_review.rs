//! Source-finding review, using exactly the optimizer's occurrence policy.
use pdf_redox::{HiddenTextAction, HiddenTextFinding, HiddenTextPolicy};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HiddenFilter {
    #[default]
    All,
    Configured(HiddenTextAction),
    Overridden,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HiddenCounts {
    pub keep: usize,
    pub remove: usize,
    pub overridden: usize,
    pub differs_from_recommendation: usize,
}

#[derive(Default)]
pub struct HiddenReview {
    pub filter: HiddenFilter,
    pub counts: HiddenCounts,
    pub rows: Vec<usize>,
    pub generation: u64,
}

impl HiddenReview {
    pub fn refresh(
        &mut self,
        findings: &[HiddenTextFinding],
        policy: &HiddenTextPolicy,
        query: &str,
    ) {
        self.generation = self.generation.wrapping_add(1);
        self.rows.clear();
        self.counts = HiddenCounts::default();
        for (index, finding) in findings.iter().enumerate() {
            let action = policy.action_for(finding);
            let overridden = policy.overrides.contains_key(&finding.id);
            match action {
                HiddenTextAction::Keep => self.counts.keep += 1,
                HiddenTextAction::Remove => self.counts.remove += 1,
            }
            self.counts.overridden += usize::from(overridden);
            self.counts.differs_from_recommendation +=
                usize::from(action != finding.suggested_action);
            let matches_filter = match self.filter {
                HiddenFilter::All => true,
                HiddenFilter::Configured(expected) => action == expected,
                HiddenFilter::Overridden => overridden,
            };
            if matches_filter
                && (query.is_empty()
                    || format!(
                        "page {} {:?} {:?} configured {:?} recommendation {:?} {} {} {}",
                        finding.page_number,
                        finding.category,
                        finding.mechanism,
                        action,
                        finding.suggested_action,
                        finding.text,
                        finding.raw_hex,
                        finding.id
                    )
                    .to_lowercase()
                    .contains(query))
            {
                self.rows.push(index);
            }
        }
    }
}
