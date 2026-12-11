//! Source-bound configuration exchange and complete, no-clobber exports.
use pdf_redox::{Config, SourcePdf};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, BufWriter, Write},
    path::Path,
};

/// Occurrence overrides are keyed by page/operator identity, not by content.
/// A portable configuration has no occurrence overrides; a snapshot carrying
/// them must identify the exact original bytes before they can be applied.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsFile {
    input_sha256: Option<String>,
    config: Config,
}

impl SettingsFile {
    fn new(config: Config, source: Option<&SourcePdf>) -> Result<Self, String> {
        config.validate().map_err(|error| error.to_string())?;
        let input_sha256 = if config.hidden_text.overrides.is_empty() {
            None
        } else {
            Some(
                source
                    .ok_or("Open the original PDF before exporting occurrence overrides")?
                    .sha256_hex(),
            )
        };
        Ok(Self {
            input_sha256,
            config,
        })
    }

    fn into_config(self, source: Option<&SourcePdf>) -> Result<Config, String> {
        match self.input_sha256 {
            Some(expected) => {
                let actual = source
                    .ok_or("Open the original PDF before loading source-bound settings")?
                    .sha256_hex();
                if actual != expected {
                    return Err(
                        "Settings belong to a different original PDF (SHA-256 mismatch)".to_owned(),
                    );
                }
            }
            None if !self.config.hidden_text.overrides.is_empty() => {
                return Err("Occurrence overrides require an original PDF SHA-256".to_owned());
            }
            None => {}
        }
        self.config.validate().map_err(|error| error.to_string())?;
        Ok(self.config)
    }
}

/// Publish a complete file in the destination directory without replacing
/// an existing path, including a symlink or hard link. Failed serialization
/// or writes leave the destination untouched.
pub fn write_new(
    path: &Path,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::Builder::new()
        .prefix(".pdf-redox-")
        .tempfile_in(directory)?;
    {
        let mut writer = BufWriter::new(temporary.as_file_mut());
        write(&mut writer)?;
        writer.flush()?;
    }
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    Ok(())
}

pub fn load_settings(path: &Path, source: Option<&SourcePdf>) -> Result<Config, String> {
    let file = fs::File::open(path).map_err(|error| error.to_string())?;
    let settings: SettingsFile =
        serde_json::from_reader(io::BufReader::new(file)).map_err(|error| error.to_string())?;
    settings.into_config(source)
}

pub fn save_settings(
    path: &Path,
    config: Config,
    source: Option<&SourcePdf>,
) -> Result<(), String> {
    let settings = SettingsFile::new(config, source)?;
    write_new(path, |writer| {
        serde_json::to_writer_pretty(&mut *writer, &settings).map_err(io::Error::other)?;
        writeln!(writer)
    })
    .map_err(|error| error.to_string())
}

pub fn save_report(path: &Path, lines: &[String]) -> io::Result<()> {
    write_new(path, |writer| {
        for line in lines {
            writeln!(writer, "{line}")?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdf_redox::HiddenTextAction;

    #[test]
    fn settings_round_trip_and_bind_occurrence_overrides_to_exact_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let bytes = crate::worker::tests::fixture()?;
        let original = SourcePdf::from_bytes(bytes.clone())?;
        let mut changed_bytes = bytes;
        let offset = changed_bytes
            .windows(b"0 0 1 rg".len())
            .position(|window| window == b"0 0 1 rg")
            .ok_or("fixture paint missing")?;
        changed_bytes[offset] = b'1';
        let other = SourcePdf::from_bytes(changed_bytes)?;
        let mut config = Config::print();
        config.preservation.links = false;
        let portable_path = directory.path().join("portable.json");
        save_settings(&portable_path, config.clone(), None)?;
        assert_eq!(load_settings(&portable_path, None)?, config);
        assert_eq!(load_settings(&portable_path, Some(&other))?, config);

        config
            .hidden_text
            .overrides
            .insert("p1-o2".to_owned(), HiddenTextAction::Remove);
        let bound_path = directory.path().join("bound.json");
        assert!(save_settings(&bound_path, config.clone(), None).is_err());
        assert!(!bound_path.exists());
        save_settings(&bound_path, config.clone(), Some(&original))?;
        assert_eq!(load_settings(&bound_path, Some(&original))?, config);
        assert!(load_settings(&bound_path, Some(&other)).is_err());
        assert!(load_settings(&bound_path, None).is_err());
        assert!(
            SettingsFile {
                input_sha256: None,
                config
            }
            .into_config(Some(&original))
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_unknown_and_invalid_configuration_fields() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        let mut value = serde_json::to_value(SettingsFile::new(Config::print(), None)?)?;
        value["config"]["unknown_option"] = serde_json::Value::Bool(true);
        fs::write(&path, serde_json::to_vec(&value)?)?;
        assert!(load_settings(&path, None).is_err());
        value["config"]
            .as_object_mut()
            .ok_or("configuration is not an object")?
            .remove("unknown_option");
        value["config"]["max_image_ppi"] = serde_json::json!(0);
        fs::write(&path, serde_json::to_vec(&value)?)?;
        assert!(load_settings(&path, None).is_err());
        Ok(())
    }

    #[test]
    fn exports_are_complete_and_do_not_replace_existing_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("report.json");
        let lines = vec!["{".to_owned(), "  \"a\": [1,2]".to_owned(), "}".to_owned()];
        save_report(&path, &lines)?;
        let original = fs::read(&path)?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&original)?,
            serde_json::json!({"a":[1,2]})
        );
        assert!(save_report(&path, &["null".to_owned()]).is_err());
        assert_eq!(fs::read(&path)?, original);

        let alias = directory.path().join("alias.json");
        fs::hard_link(&path, &alias)?;
        assert!(save_report(&alias, &lines).is_err());
        assert_eq!(fs::read(&path)?, original);
        let incomplete = directory.path().join("incomplete.json");
        assert!(
            write_new(&incomplete, |writer| {
                writer.write_all(b"partial")?;
                Err(io::Error::other("simulated failure"))
            })
            .is_err()
        );
        assert!(!incomplete.exists());
        assert_eq!(fs::read_dir(directory.path())?.count(), 2);
        Ok(())
    }
}
