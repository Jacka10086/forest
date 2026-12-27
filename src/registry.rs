use std::{
    env, fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value;

// Registry aliases and systemd unit suffixes use the same restricted alphabet.
pub(crate) fn valid_alias(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Entry {
    Alias(String),
    Managed { path: String, manifest: PathBuf },
}

#[derive(Default)]
pub struct Registry {
    pub aliases: IndexMap<String, String>,
    // A user alias may override a name, but it cannot downgrade a managed
    // directory to a workspace that evaluates mutable files from that directory.
    managed: IndexMap<PathBuf, (String, PathBuf)>,
}

fn absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path.components().any(|part| part == Component::ParentDir)
        && !path
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|&b| b < 0x20)
}

pub fn config_home() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
}

impl Registry {
    fn merge(&mut self, file: &Path, required: bool) -> Result<()> {
        let bytes = match fs::read(file) {
            Err(err) if !required && err.kind() == ErrorKind::NotFound => return Ok(()),
            result => {
                result.with_context(|| format!("Cannot read registry: {}", file.display()))?
            }
        };
        let parsed: IndexMap<String, Entry> = serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid registry: {}", file.display()))?;
        for (name, entry) in parsed {
            let path = match entry {
                Entry::Alias(path) => path,
                Entry::Managed { path, manifest } => {
                    ensure!(
                        absolute(&manifest) && path != "/",
                        "Invalid managed Ground: {name}"
                    );
                    if let Some((other, _)) = self.managed.get(Path::new(&path)) {
                        ensure!(other == &name, "Duplicate managed Ground path: {path}");
                    }
                    self.managed
                        .insert(PathBuf::from(&path), (name.clone(), manifest));
                    path
                }
            };
            ensure!(
                valid_alias(&name) && absolute(Path::new(&path)),
                "Invalid Ground alias in {}: {name}",
                file.display()
            );
            self.aliases.insert(name, path);
        }
        Ok(())
    }

    pub fn read() -> Result<Self> {
        let mut registry = Self::default();
        registry.merge(Path::new("/etc/forest/grounds.json"), false)?;
        if let Some(config) = config_home() {
            registry.merge(&config.join("forest/grounds.json"), false)?;
        }
        if let Some(file) = env::var_os("FOREST_REGISTRY").filter(|s| !s.is_empty()) {
            registry.merge(Path::new(&file), true)?;
        }
        Ok(registry)
    }

    pub fn contains(&self, root: &Path) -> bool {
        self.managed.contains_key(root)
    }
}

pub fn grounds() -> Result<IndexMap<String, String>> {
    Ok(Registry::read()?.aliases)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    version: u32,
    pub path: PathBuf,
    pub declaration: Value,
    pub lock: Value,
}

impl Snapshot {
    fn read(file: &Path, alias: Option<&str>) -> Result<Self> {
        let bytes = fs::read(file)
            .with_context(|| format!("Cannot read managed Ground: {}", file.display()))?;
        let mut snapshot: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid managed Ground: {}", file.display()))?;
        ensure!(
            snapshot.version == 1 && absolute(&snapshot.path) && snapshot.path != Path::new("/"),
            "Invalid managed Ground version or path"
        );
        crate::ground::eval::prepare_declaration(&mut snapshot.declaration, file, &snapshot.path)?;
        if let Some(pins) = snapshot
            .lock
            .get_mut("repositories")
            .and_then(Value::as_object_mut)
        {
            for pin in pins.values_mut() {
                if let Some(path) = pin.get_mut("path") {
                    *path = Value::String(crate::ground::saved_path(
                        &snapshot.path,
                        path.as_str().context("Invalid pin path")?,
                    )?);
                }
            }
        }
        let name = crate::ground::name(&snapshot.declaration)?;
        ensure!(
            valid_alias(name) && alias.is_none_or(|a| a == name),
            "Managed Ground name mismatch: {name}"
        );
        Ok(snapshot)
    }
}

// System units pin a store file directly. Do not consult HOME, user aliases
// or local declarations when running under that explicit contract.
pub fn pinned_file() -> Option<PathBuf> {
    env::var_os("FOREST_GROUND_FILE").map(PathBuf::from)
}

pub fn is_managed(root: &Path) -> Result<bool> {
    Ok(pinned_file().is_some() || Registry::read()?.contains(root))
}

pub fn managed(root: &Path) -> Result<Option<Snapshot>> {
    let snapshot = if let Some(file) = pinned_file() {
        Snapshot::read(&file, None)?
    } else {
        let registry = Registry::read()?;
        let Some((name, file)) = registry.managed.get(root) else {
            return Ok(None);
        };
        Snapshot::read(file, Some(name))?
    };
    ensure!(
        snapshot.path == root,
        "Managed Ground path mismatch: expected {}, got {}",
        snapshot.path.display(),
        root.display()
    );
    Ok(Some(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_default_files_are_optional_and_overrides_preserve_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("grounds.json");
        let mut registry = Registry::default();
        registry.merge(&file, false)?;
        assert!(registry.merge(&file, true).is_err());
        fs::write(&file, r#"{"z-1":"/first","_a":"/second"}"#)?;
        registry.merge(&file, false)?;
        fs::write(&file, r#"{"z-1":"/override"}"#)?;
        registry.merge(&file, true)?;
        assert_eq!(registry.aliases["z-1"], "/override");
        assert_eq!(registry.aliases.keys().collect::<Vec<_>>(), ["z-1", "_a"]);
        Ok(())
    }

    #[test]
    fn rejects_unsafe_aliases_and_paths() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        for input in [
            "[]",
            "null",
            r#"{"-bad":"/a"}"#,
            r#"{"bad.name":"/a"}"#,
            r#"{"a":false}"#,
            r#"{"a":"../relative"}"#,
            r#"{"a":"/line\nbreak"}"#,
            r#"{"a":{"path":"/a","manifest":"../bad"}}"#,
            r#"{"a":{"path":"/","manifest":"/bad"}}"#,
        ] {
            fs::write(file.path(), input)?;
            assert!(
                Registry::default().merge(file.path(), true).is_err(),
                "{input}"
            );
        }
        Ok(())
    }
}
