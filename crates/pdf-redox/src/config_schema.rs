//! Typed, presentation-independent metadata for editing optimizer configuration.
//!
//! Struct field declarations generate the visitor and reuse their Rustdoc as
//! descriptions. Adding a field requires declaring its editor type alongside
//! its Rust type, so front ends cannot silently omit new options.
use crate::{
    AnnotationPolicy, Config, HiddenTextAction, HiddenTextCategory, ImagePolicy, OptimizationGoal,
    PrivacyLevel,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
};

/// Stable identifier and human-readable metadata for a configuration field.
#[derive(Debug, Clone, Copy)]
pub struct FieldMeta {
    /// Stable group identifier.
    pub group: &'static str,
    /// Stable field identifier within the group.
    pub key: &'static str,
    /// Documentation from the configuration declaration.
    pub description: &'static str,
}

/// An exact unsigned integer edit, without floating-point coercion.
pub trait IntegerField {
    /// Current value.
    fn get(&self) -> u64;
    /// Set a representable value. Return false on overflow or invalid zero.
    fn set(&mut self, value: u64) -> bool;
}

macro_rules! integers {
    ($($ty:ty),*) => {$(
        impl IntegerField for $ty {
            fn get(&self) -> u64 { (*self).into() }
            fn set(&mut self, value: u64) -> bool {
                Self::try_from(value).is_ok_and(|value| { *self = value; true })
            }
        }
    )*};
}
integers!(u8, u16);
impl IntegerField for usize {
    fn get(&self) -> u64 {
        *self as u64
    }
    fn set(&mut self, value: u64) -> bool {
        Self::try_from(value).is_ok_and(|value| {
            *self = value;
            true
        })
    }
}
impl IntegerField for u64 {
    fn get(&self) -> u64 {
        *self
    }
    fn set(&mut self, value: u64) -> bool {
        *self = value;
        true
    }
}
impl IntegerField for NonZeroUsize {
    fn get(&self) -> u64 {
        (*self).get() as u64
    }
    fn set(&mut self, value: u64) -> bool {
        usize::try_from(value)
            .ok()
            .and_then(Self::new)
            .is_some_and(|value| {
                *self = value;
                true
            })
    }
}

/// A typed enum with explicit choices, not a stringly typed JSON value.
pub trait ChoiceField {
    /// Human-readable choices in index order.
    fn choices(&self) -> &'static [&'static str];
    /// Index of the current selection.
    fn selected(&self) -> usize;
    /// Set an existing choice, returning false for an invalid index.
    fn select(&mut self, index: usize) -> bool;
}

macro_rules! choices {
    ($ty:ty, $($variant:path => $label:literal),+ $(,)?) => {
        impl ChoiceField for $ty {
            fn choices(&self) -> &'static [&'static str] { &[$($label),+] }
            fn selected(&self) -> usize {
                let variants = [$($variant),+];
                variants.iter().position(|v| v == self).unwrap_or_default()
            }
            fn select(&mut self, index: usize) -> bool {
                if let Some(value) = [$($variant),+].get(index) { *self = *value; true } else { false }
            }
        }
    };
}
choices!(AnnotationPolicy, AnnotationPolicy::Preserve => "Preserve", AnnotationPolicy::AppearanceOnly => "Appearance only", AnnotationPolicy::Discard => "Discard");
choices!(PrivacyLevel, PrivacyLevel::None => "None", PrivacyLevel::Metadata => "Metadata", PrivacyLevel::BestEffort => "Best effort");
choices!(OptimizationGoal, OptimizationGoal::Size => "File size", OptimizationGoal::Processing => "Processing");

impl ChoiceField for ImagePolicy {
    fn choices(&self) -> &'static [&'static str] {
        &["Preserve", "Perceptual", "Print"]
    }
    fn selected(&self) -> usize {
        match self {
            Self::Preserve => 0,
            Self::Perceptual { .. } => 1,
            Self::Print { .. } => 2,
        }
    }
    fn select(&mut self, index: usize) -> bool {
        if index == self.selected() {
            return true;
        }
        let (quality, savings) = match self {
            Self::Preserve => (85, 20),
            Self::Perceptual {
                jpeg_quality,
                min_savings_percent,
                ..
            }
            | Self::Print {
                jpeg_quality,
                min_savings_percent,
                ..
            } => (*jpeg_quality, *min_savings_percent),
        };
        *self = match index {
            0 => Self::Preserve,
            1 => Self::Perceptual {
                jpeg_quality: quality,
                min_savings_percent: savings,
                preserve_resolution: true,
            },
            2 => Self::Print {
                jpeg_quality: quality,
                min_savings_percent: savings,
                target_ppi: 600,
            },
            _ => return false,
        };
        true
    }
}

/// Mutable reference to a field of the actual configuration.
pub enum ConfigField<'a> {
    /// Independent boolean switch.
    Bool(&'a mut bool),
    /// Exact integer with inclusive semantic bounds.
    Integer(&'a mut dyn IntegerField, u64, u64),
    /// Finite, nonnegative floating-point value.
    Nonnegative(&'a mut f32),
    /// Optional positive PPI override.
    OptionalPpi(&'a mut Option<u16>),
    /// Enum selection.
    Choice(&'a mut dyn ChoiceField),
    /// Set of hidden-text categories.
    Categories(&'a mut BTreeSet<HiddenTextCategory>),
    /// Per-finding hidden-text decisions.
    Overrides(&'a mut BTreeMap<String, HiddenTextAction>),
}

/// All current semantic hidden-text categories with display names.
pub const HIDDEN_CATEGORIES: &[(HiddenTextCategory, &str)] = &[
    (HiddenTextCategory::OcrOverlay, "OCR overlay"),
    (
        HiddenTextCategory::LikelyRedactionLeak,
        "Likely redaction leak",
    ),
    (HiddenTextCategory::Accessibility, "Accessibility"),
    (HiddenTextCategory::HiddenLayer, "Hidden layer"),
    (HiddenTextCategory::OutsidePage, "Outside page"),
    (HiddenTextCategory::OtherInvisible, "Other invisible text"),
];

macro_rules! docs {
    () => { "" };
    (#[doc = $line:literal] $($rest:tt)*) => { concat!($line, "\n", $crate::config_schema::docs!($($rest)*)) };
    (#[$($attr:tt)*] $($rest:tt)*) => { $crate::config_schema::docs!($($rest)*) };
}

macro_rules! emit_field {
    ($visitor:ident, $meta:expr, $value:expr, nested) => { $value.visit_fields($visitor); };
    ($visitor:ident, $meta:expr, $value:expr, $variant:ident $(, $args:expr)*) => {
        $visitor($meta, $crate::config_schema::ConfigField::$variant($value $(, $args)*));
    };
}

macro_rules! config_struct {
    (group $group:literal;
     $(#[$($attr:tt)*])* pub struct $name:ident {
        $($(#[$($field_attr:tt)*])* pub $field:ident: $ty:ty => $kind:ident $(($($arg:expr),*))?,)*
     }) => {
        $(#[$($attr)*])*
        pub struct $name {
            $($(#[$($field_attr)*])* pub $field: $ty,)*
        }
        impl $name {
            /// Visit every editable field, recursively, in declaration order.
            pub fn visit_fields(&mut self, visitor: &mut impl FnMut($crate::config_schema::FieldMeta, $crate::config_schema::ConfigField<'_>)) {
                $(
                    $crate::config_schema::emit_field!(visitor, $crate::config_schema::FieldMeta {
                        group: $group,
                        key: stringify!($field),
                        description: $crate::config_schema::docs!($(#[$($field_attr)*])*),
                    }, &mut self.$field, $kind $(, $($arg),*)?);
                )*
            }
        }
    };
}
pub(crate) use {config_struct, docs, emit_field};

impl ImagePolicy {
    /// Visit the mode and its active, typed parameters.
    pub fn visit_fields(&mut self, visitor: &mut impl FnMut(FieldMeta, ConfigField<'_>)) {
        let meta = |key, description| FieldMeta {
            group: "Image policy",
            key,
            description,
        };
        visitor(
            meta("mode", "Raster-image optimization policy."),
            ConfigField::Choice(self),
        );
        let quality = meta("jpeg_quality", "JPEG encoding quality (1–100).");
        let savings = meta("min_savings_percent", "Minimum encoded-size reduction (%).");
        match self {
            Self::Preserve => {}
            Self::Perceptual {
                jpeg_quality,
                min_savings_percent,
                preserve_resolution,
            } => {
                visitor(quality, ConfigField::Integer(jpeg_quality, 1, 100));
                visitor(savings, ConfigField::Integer(min_savings_percent, 0, 100));
                visitor(
                    meta(
                        "preserve_resolution",
                        "Keep original image pixel dimensions.",
                    ),
                    ConfigField::Bool(preserve_resolution),
                );
            }
            Self::Print {
                jpeg_quality,
                target_ppi,
                min_savings_percent,
            } => {
                visitor(quality, ConfigField::Integer(jpeg_quality, 1, 100));
                visitor(savings, ConfigField::Integer(min_savings_percent, 0, 100));
                visitor(
                    meta("target_ppi", "Effective pixels per inch for downsampling."),
                    ConfigField::Integer(target_ppi, 1, u64::from(u16::MAX)),
                );
            }
        }
    }
}

impl Config {
    /// Validate the complete configuration using the optimizer's own rules.
    ///
    /// # Errors
    ///
    /// Returns an error when active optimization parameters are invalid.
    pub fn validate(&self) -> crate::Result<()> {
        crate::optimize::validate_config(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn serialized_leaves(
        value: &serde_json::Value,
        group: &str,
        keys: &mut BTreeSet<(String, String)>,
    ) {
        let Some(map) = value.as_object() else { return };
        for (key, value) in map {
            let nested = match (group, key.as_str()) {
                ("General", "preservation") => Some("Preservation"),
                ("General", "raster_layout") => Some("Raster layout"),
                ("General", "privacy") => Some("Privacy"),
                ("General", "hidden_text") => Some("Hidden text"),
                ("General", "image_policy") => {
                    // Externally tagged enum: the variant itself is the mode,
                    // while its payload contains the active editable fields.
                    keys.insert(("Image policy".to_owned(), "mode".to_owned()));
                    if let Some(variants) = value.as_object() {
                        assert_eq!(variants.len(), 1);
                        for payload in variants.values() {
                            serialized_leaves(payload, "Image policy", keys);
                        }
                    } else {
                        assert!(value.is_string());
                    }
                    continue;
                }
                _ => None,
            };
            if let Some(nested) = nested {
                serialized_leaves(value, nested, keys);
            } else {
                keys.insert((group.to_owned(), key.clone()));
            }
        }
    }

    #[test]
    fn all_serialized_fields_are_visited_once_in_each_preset()
    -> std::result::Result<(), serde_json::Error> {
        for mut config in [
            Config::optimize_only(),
            Config::optimize_only().for_processing(),
            Config::perceptual(),
            Config::print(),
        ] {
            let serialized = serde_json::to_value(&config)?;
            let mut expected = BTreeSet::new();
            serialized_leaves(&serialized, "General", &mut expected);
            let mut visited = BTreeMap::new();
            config.visit_fields(&mut |meta, _field| {
                assert!(!meta.description.trim().is_empty(), "{meta:?}");
                *visited
                    .entry((meta.group.to_owned(), meta.key.to_owned()))
                    .or_insert(0_u32) += 1;
            });
            assert!(visited.values().all(|count| *count == 1));
            assert_eq!(visited.into_keys().collect::<BTreeSet<_>>(), expected);
            assert_eq!(serde_json::to_value(&config)?, serialized);
        }
        Ok(())
    }
}
