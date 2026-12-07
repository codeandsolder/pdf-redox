use pdf_redox::{Config, ImagePolicy};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy)]
pub enum Preset {
    Size,
    Processing,
    Perceptual,
    Print,
}

impl Preset {
    fn config(self) -> Config {
        match self {
            Self::Size => Config::optimize_only(),
            Self::Processing => Config::optimize_only().for_processing(),
            Self::Perceptual => Config::perceptual(),
            Self::Print => Config::print(),
        }
    }
}

#[derive(Debug)]
pub struct Field {
    pub path: String,
    pub value: Value,
    pub draft: String,
}

/// Reflect the serialized Config rather than maintaining a second list of
/// optimizer flags. Drafts preserve incomplete numeric/JSON edits until Run.
pub struct ConfigEditor {
    value: Value,
    drafts: BTreeMap<String, String>,
}

impl ConfigEditor {
    pub fn new() -> serde_json::Result<Self> {
        Ok(Self {
            value: serde_json::to_value(Config::default())?,
            drafts: BTreeMap::new(),
        })
    }

    pub fn preset(&mut self, preset: Preset) -> serde_json::Result<()> {
        self.value = serde_json::to_value(preset.config())?;
        self.drafts.clear();
        Ok(())
    }

    pub fn image_mode(&mut self, mode: &str) -> serde_json::Result<()> {
        let policy = match mode {
            "perceptual" => Config::perceptual().image_policy,
            "print" => Config::print().image_policy,
            _ => ImagePolicy::Preserve,
        };
        self.set("/image_policy", serde_json::to_value(policy)?);
        self.drafts
            .retain(|key, _| !key.starts_with("/image_policy/"));
        Ok(())
    }

    pub fn set(&mut self, path: &str, value: Value) {
        if let Some(target) = self.value.pointer_mut(path) {
            *target = value;
            self.drafts.remove(path);
        }
    }

    pub fn edit(&mut self, path: String, text: String) {
        self.drafts.insert(path, text);
    }

    pub fn fields(&self) -> Vec<Field> {
        let mut fields = Vec::new();
        let mut pending = vec![(String::new(), &self.value)];
        while let Some((path, value)) = pending.pop() {
            if let Some(object) = value.as_object()
                && path != "/hidden_text/overrides"
            {
                pending.extend(object.iter().rev().map(|(key, value)| {
                    (
                        format!("{path}/{}", key.replace('~', "~0").replace('/', "~1")),
                        value,
                    )
                }));
            } else {
                fields.push(Field {
                    draft: self
                        .drafts
                        .get(&path)
                        .cloned()
                        .unwrap_or_else(|| value.to_string()),
                    path,
                    value: value.clone(),
                });
            }
        }
        fields
    }

    pub fn config(&self) -> Result<Config, String> {
        let mut value = self.value.clone();
        for (path, text) in &self.drafts {
            let target = value
                .pointer_mut(path)
                .ok_or_else(|| format!("Unknown field {path}"))?;
            *target = serde_json::from_str(text).map_err(|error| format!("{path}: {error}"))?;
        }
        serde_json::from_value(value).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn editor_round_trips_and_changes_policy_fields() -> Result<(), Box<dyn std::error::Error>> {
        let mut editor = ConfigEditor::new()?;
        assert_eq!(editor.config()?, Config::default());
        editor.image_mode("print")?;
        editor.edit("/image_policy/target_ppi".to_owned(), "300".to_owned());
        editor.edit("/max_image_ppi".to_owned(), "150".to_owned());
        editor.set("/preservation/links", Value::Bool(false));
        let config = editor.config()?;
        assert!(matches!(
            config.image_policy,
            ImagePolicy::Print {
                target_ppi: 300,
                ..
            }
        ));
        assert_eq!(config.max_image_ppi, Some(150));
        assert!(!config.preservation.links);
        editor.edit(
            "/image_policy/target_ppi".to_owned(),
            "not a number".to_owned(),
        );
        assert!(editor.config().is_err());
        editor.image_mode("preserve")?;
        assert!(matches!(
            editor.config()?.image_policy,
            ImagePolicy::Preserve
        ));
        Ok(())
    }
}
