use anyhow::{Context, Result};
use std::{fs, io::ErrorKind, path::Path};

/// Inspect the entry itself, including dangling symlinks. Only absence is benign.
pub fn stat(path: &Path) -> Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("Cannot inspect {}", path.display())),
    }
}

pub fn valid_path(path: &str) -> bool {
    !path.contains(|c: char| c == '\\' || c.is_control())
        && path
            .split('/')
            .all(|s| !matches!(s, "" | "." | "..") && !s.eq_ignore_ascii_case(".git"))
}
