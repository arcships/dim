use std::path::{Path, PathBuf};

use serde_json::Value;

use super::atomic;

pub(crate) const MODEL_SHORTLIST_KEY: &str = "tuiModelShortlist";

pub(crate) fn saved_model_shortlist(home: &Path) -> Vec<dim_agent_types::ModelId> {
    read(home, MODEL_SHORTLIST_KEY)
        .map(parse_model_shortlist)
        .unwrap_or_default()
}

pub(crate) fn parse_model_shortlist(value: Value) -> Vec<dim_agent_types::ModelId> {
    let Value::Array(entries) = value else {
        return Vec::new();
    };
    normalize_model_shortlist(
        entries
            .into_iter()
            .filter_map(|entry| serde_json::from_value::<dim_agent_types::ModelId>(entry).ok()),
    )
}

pub(crate) fn contains_model_shortlist(
    shortlist: &[dim_agent_types::ModelId],
    provider_id: &str,
    model_id: &str,
) -> bool {
    shortlist
        .iter()
        .any(|entry| entry.provider_id == provider_id && entry.model_id == model_id)
}

fn normalize_model_shortlist(
    entries: impl IntoIterator<Item = dim_agent_types::ModelId>,
) -> Vec<dim_agent_types::ModelId> {
    let mut normalized = Vec::new();
    for mut entry in entries {
        entry.provider_id = entry.provider_id.trim().to_owned();
        entry.model_id = entry.model_id.trim().to_owned();
        if entry.provider_id.is_empty() || entry.model_id.is_empty() {
            continue;
        }
        if !contains_model_shortlist(&normalized, &entry.provider_id, &entry.model_id) {
            normalized.push(entry);
        }
    }
    normalized
}

pub(crate) fn read(home: &Path, key: &str) -> Option<Value> {
    let text = std::fs::read_to_string(path(home)).ok()?;
    let mut value: Value = serde_json::from_str(&text).ok()?;
    value.get_mut(key).map(Value::take)
}

pub(crate) fn write(home: &Path, key: &str, value: Value) -> Option<String> {
    update(home, key, |_| Ok((Some(value), ()))).err()
}

pub(crate) fn remove(home: &Path, key: &str) -> Option<String> {
    update(home, key, |_| Ok((None, ()))).err()
}

pub(crate) fn update<T>(
    home: &Path,
    key: &str,
    transform: impl FnOnce(Option<Value>) -> std::io::Result<(Option<Value>, T)>,
) -> Result<T, String> {
    let file = path(home);
    let mut output = None;
    atomic::update(&file, None, |current| {
        let existing = stored(current, &file)?;
        let value = existing
            .as_ref()
            .and_then(|config| config.get(key))
            .cloned();
        let (next, result) = transform(value)?;
        output = Some(result);
        match (existing, next) {
            (None, None) => Ok(None),
            (Some(mut config), None) => {
                if let Some(map) = config.as_object_mut() {
                    map.remove(key);
                }
                Ok(Some(text(config)?))
            }
            (existing, Some(value)) => {
                let mut config = existing.unwrap_or_else(|| serde_json::json!({}));
                config[key] = value;
                Ok(Some(text(config)?))
            }
        }
    })
    .map_err(|error| error.to_string())?;
    Ok(output.expect("atomic update ran transform"))
}

fn stored(current: Option<&[u8]>, file: &Path) -> std::io::Result<Option<Value>> {
    let Some(bytes) = current else {
        return Ok(None);
    };
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} is not valid JSON: {error}", file.display()),
        )
    })?;
    if !value.is_object() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} does not hold a JSON object", file.display()),
        ));
    }
    Ok(Some(value))
}

fn text(config: Value) -> std::io::Result<Vec<u8>> {
    let mut text = serde_json::to_string_pretty(&config)?;
    text.push('\n');
    Ok(text.into_bytes())
}

fn path(home: &Path) -> PathBuf {
    home.join("config.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUNDS: usize = 8;
    const WRITERS: usize = 4;

    #[test]
    fn concurrent_writers_keep_every_key() {
        if super::atomic::test_in_child() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for round in 0..ROUNDS {
            let home = dir.path().join(format!("round-{round}"));
            std::thread::scope(|scope| {
                for writer in 0..WRITERS {
                    let home = home.clone();
                    scope.spawn(move || {
                        for value in 0..8 {
                            let key = format!("key{writer}");
                            assert_eq!(write(&home, &key, value.into()), None);
                        }
                    });
                }
            });
            let text = std::fs::read_to_string(path(&home)).unwrap();
            let config: Value = serde_json::from_str(&text).unwrap();
            for writer in 0..WRITERS {
                let key = format!("key{writer}");
                assert_eq!(config[&key], 7, "round {round} lost {key}: {text}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_write_that_cannot_replace_the_file_keeps_the_old_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert_eq!(write(home, "kept", true.into()), None);
        let before = std::fs::read(path(home)).unwrap();
        let writable = std::fs::metadata(home).unwrap().permissions();
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o500)).unwrap();
        let error = write(home, "lost", 1.into());
        std::fs::set_permissions(home, writable).unwrap();
        assert!(error.is_some(), "the write must report its failure");
        assert_eq!(std::fs::read(path(home)).unwrap(), before);
        assert_eq!(read(home, "kept"), Some(true.into()));
        assert_eq!(read(home, "lost"), None);
    }

    #[test]
    fn a_malformed_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        for malformed in [&b"{\"kept\": true, \"broken\": }"[..], b"[1, 2]"] {
            std::fs::write(path(home), malformed).unwrap();
            for error in [write(home, "lost", 1.into()), remove(home, "kept")] {
                let error = error.expect("a malformed file must be reported");
                assert!(error.contains("config.json"), "{error}");
                assert_eq!(std::fs::read(path(home)).unwrap(), malformed);
            }
            assert_eq!(read(home, "kept"), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_stays_a_link() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let linked = dir.path().join("dotfiles");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        let target = linked.join("config.json");
        std::fs::write(&target, "{\"kept\": true}\n").unwrap();
        symlink(&target, path(&home)).unwrap();
        assert_eq!(write(&home, "added", 1.into()), None);
        assert!(std::fs::symlink_metadata(path(&home)).unwrap().is_symlink());
        let config: Value = serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
        assert_eq!(config["kept"], true);
        assert_eq!(config["added"], 1);
        assert!(!linked.join("config.json.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_write_keeps_the_files_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(path(home), "{}\n").unwrap();
        std::fs::set_permissions(path(home), std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(write(home, "kept", true.into()), None);
        assert_eq!(
            std::fs::metadata(path(home)).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_is_left_alone() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        symlink(path(home), path(home)).unwrap();
        let error = write(home, "lost", 1.into());
        assert!(error.is_some(), "the read failure must be reported");
        assert!(
            std::fs::symlink_metadata(path(home)).unwrap().is_symlink(),
            "the unreadable path must not be replaced"
        );
    }
}
