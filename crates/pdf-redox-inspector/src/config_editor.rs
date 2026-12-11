use pdf_redox::{
    Config, HiddenTextAction, HiddenTextCategory, HiddenTextPolicy,
    config_schema::{ConfigField, FieldMeta},
};
use std::collections::{BTreeMap, BTreeSet};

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

pub type FieldKey = (&'static str, &'static str);

#[derive(Debug)]
pub enum FieldValue {
    Bool(bool),
    Integer {
        value: u64,
        min: u64,
        max: u64,
    },
    Nonnegative(f32),
    OptionalPpi(Option<u16>),
    Choice {
        selected: usize,
        choices: &'static [&'static str],
    },
    Categories(BTreeSet<HiddenTextCategory>),
    Overrides(usize),
}

#[derive(Debug)]
pub struct Field {
    pub meta: FieldMeta,
    pub value: FieldValue,
    pub draft: Option<String>,
    pub error: Option<String>,
}

pub struct ConfigEditor {
    value: Config,
    // Preserve incomplete numeric input while keeping the underlying Rust
    // value valid. Failed drafts block optimization rather than being ignored.
    drafts: BTreeMap<FieldKey, (String, Option<String>)>,
    revision: u64,
}

impl ConfigEditor {
    pub fn new() -> Self {
        Self {
            value: Config::default(),
            drafts: BTreeMap::new(),
            revision: 0,
        }
    }

    pub fn preset(&mut self, preset: Preset) {
        self.replace(preset.config());
    }

    pub fn replace(&mut self, value: Config) {
        self.value = value;
        self.drafts.clear();
        self.changed();
    }

    pub fn matches(&self, value: &Config) -> bool {
        &self.value == value && self.drafts.values().all(|(_, error)| error.is_none())
    }

    pub const fn revision(&self) -> u64 {
        self.revision
    }

    const fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn mutate(&mut self, key: FieldKey, mut edit: impl FnMut(ConfigField<'_>)) {
        self.changed();
        self.value.visit_fields(&mut |meta, field| {
            if (meta.group, meta.key) == key {
                edit(field);
            }
        });
    }

    pub fn boolean(&mut self, key: FieldKey, checked: bool) {
        self.mutate(key, |field| {
            if let ConfigField::Bool(value) = field {
                *value = checked;
            }
        });
    }

    pub fn choice(&mut self, key: FieldKey, index: usize) {
        self.mutate(key, |field| {
            if let ConfigField::Choice(value) = field {
                value.select(index);
            }
        });
        if key == ("Image policy", "mode") {
            self.drafts.retain(|(group, _), _| *group != key.0);
        }
    }

    pub fn optional(&mut self, key: FieldKey, enabled: bool) {
        self.mutate(key, |field| {
            if let ConfigField::OptionalPpi(value) = field {
                *value = enabled.then(|| value.unwrap_or(600));
            }
        });
        self.drafts.remove(&key);
    }

    pub fn number(&mut self, key: FieldKey, draft: String) {
        let mut result = Err("Unknown numeric field".to_owned());
        self.mutate(key, |field| {
            result = match field {
                ConfigField::Integer(value, min, max) => {
                    let parsed = draft.trim().parse::<u64>();
                    if let Ok(number) = parsed
                        && (min..=max).contains(&number)
                        && value.set(number)
                    {
                        Ok(())
                    } else {
                        Err(format!("Enter an integer from {min} to {max}"))
                    }
                }
                ConfigField::Nonnegative(value) => {
                    if let Ok(number) = draft.trim().parse::<f32>()
                        && number.is_finite()
                        && number >= 0.0
                    {
                        *value = number;
                        Ok(())
                    } else {
                        Err("Enter a finite, nonnegative number".to_owned())
                    }
                }
                ConfigField::OptionalPpi(value) => {
                    if let Ok(number) = draft.trim().parse::<u16>()
                        && number > 0
                    {
                        *value = Some(number);
                        Ok(())
                    } else {
                        Err("Enter a positive PPI (1–65535)".to_owned())
                    }
                }
                _ => Err("Not a numeric field".to_owned()),
            };
        });
        self.drafts.insert(key, (draft, result.err()));
    }

    pub fn category(&mut self, category: HiddenTextCategory, remove: bool) {
        self.changed();
        if remove {
            self.value.hidden_text.remove_categories.insert(category);
        } else {
            self.value.hidden_text.remove_categories.remove(&category);
        }
    }

    pub const fn hidden_policy(&self) -> &HiddenTextPolicy {
        &self.value.hidden_text
    }

    pub fn override_action(&mut self, id: &str, action: Option<HiddenTextAction>) {
        self.override_actions([id], action);
    }

    pub fn override_actions<'a>(
        &mut self,
        ids: impl IntoIterator<Item = &'a str>,
        action: Option<HiddenTextAction>,
    ) {
        let overrides = &mut self.value.hidden_text.overrides;
        let mut changed = false;
        for id in ids {
            let previous = if let Some(action) = action {
                overrides.insert(id.to_owned(), action)
            } else {
                overrides.remove(id)
            };
            changed |= previous != action;
        }
        if changed {
            self.changed();
        }
    }

    pub fn override_for(&self, id: &str) -> Option<HiddenTextAction> {
        self.value.hidden_text.overrides.get(id).copied()
    }

    pub fn clear_overrides(&mut self) {
        self.changed();
        self.value.hidden_text.overrides.clear();
    }

    pub fn fields(&self) -> Vec<Field> {
        let mut config = self.value.clone();
        let mut fields = Vec::new();
        config.visit_fields(&mut |meta, field| {
            let value = match field {
                ConfigField::Bool(value) => FieldValue::Bool(*value),
                ConfigField::Integer(value, min, max) => FieldValue::Integer {
                    value: value.get(),
                    min,
                    max,
                },
                ConfigField::Nonnegative(value) => FieldValue::Nonnegative(*value),
                ConfigField::OptionalPpi(value) => FieldValue::OptionalPpi(*value),
                ConfigField::Choice(value) => FieldValue::Choice {
                    selected: value.selected(),
                    choices: value.choices(),
                },
                ConfigField::Categories(value) => FieldValue::Categories(value.clone()),
                ConfigField::Overrides(value) => FieldValue::Overrides(value.len()),
            };
            let draft = self.drafts.get(&(meta.group, meta.key));
            fields.push(Field {
                meta,
                value,
                draft: draft.map(|(text, _)| text.clone()),
                error: draft.and_then(|(_, error)| error.clone()),
            });
        });
        fields
    }

    pub fn config(&self) -> Result<Config, String> {
        if let Some(((group, key), (_, Some(error)))) =
            self.drafts.iter().find(|(_, (_, error))| error.is_some())
        {
            return Err(format!("{group}: {key}: {error}"));
        }
        self.value.validate().map_err(|error| error.to_string())?;
        Ok(self.value.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdf_redox::ImagePolicy;

    #[test]
    fn typed_edits_preserve_exact_values_and_validate_input() -> Result<(), String> {
        let mut editor = ConfigEditor::new();
        assert_eq!(editor.config()?, Config::default());
        editor.choice(("Image policy", "mode"), 2);
        editor.number(("Image policy", "target_ppi"), "300".to_owned());
        editor.optional(("General", "max_image_ppi"), true);
        editor.number(("General", "max_image_ppi"), "150".to_owned());
        editor.boolean(("Preservation", "links"), false);
        editor.number(
            ("Raster layout", "max_reconstructed_pixels"),
            u64::MAX.to_string(),
        );
        editor.category(HiddenTextCategory::OcrOverlay, true);
        editor.override_action("1:3", Some(HiddenTextAction::Keep));
        let config = editor.config()?;
        assert!(matches!(
            config.image_policy,
            ImagePolicy::Print {
                target_ppi: 300,
                ..
            }
        ));
        assert_eq!(config.max_image_ppi, Some(150));
        assert_eq!(config.raster_layout.max_reconstructed_pixels, u64::MAX);
        assert!(!config.preservation.links);
        assert!(
            config
                .hidden_text
                .remove_categories
                .contains(&HiddenTextCategory::OcrOverlay)
        );
        assert_eq!(
            config.hidden_text.overrides.get("1:3"),
            Some(&HiddenTextAction::Keep)
        );
        editor.number(("Image policy", "jpeg_quality"), "101".to_owned());
        assert!(editor.config().is_err());
        editor.choice(("Image policy", "mode"), 0);
        assert!(matches!(
            editor.config()?.image_policy,
            ImagePolicy::Preserve
        ));
        Ok(())
    }
}
