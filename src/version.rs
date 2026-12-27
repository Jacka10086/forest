//! Project versions are desired source edits, never revision pins or boot-time writes.
mod files;

use crate::{git::git_isolated as git, ground, util::valid_path, workspace, Action, Change};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub(crate) fn validate(spec: &Value) -> Result<()> {
    if let Some(version) = spec.get("version") {
        let version = version.as_str().context("Expected a version string")?;
        semver::Version::parse(version)
            .with_context(|| format!("Invalid project version: {version}"))?;
    }
    if spec.get("versionFile").is_some() || spec.get("versionField").is_some() {
        let file = spec["versionFile"]
            .as_str()
            .context("Expected versionFile")?;
        let field = spec["versionField"]
            .as_str()
            .context("Expected versionField")?;
        ensure!(spec["version"].is_string(), "versionFile requires version");
        ensure!(
            valid_path(file) && (file.ends_with(".toml") || file.ends_with(".json")),
            "Invalid versionFile: {file}"
        );
        ensure!(
            field.split('.').all(|part| !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))),
            "Invalid versionField: {field}"
        );
    }
    Ok(())
}

struct Edit {
    path: PathBuf,
    before: String,
    after: String,
}

impl Edit {
    fn replace(&self, reverse: bool) -> Result<()> {
        let (before, after) = if reverse {
            (&self.after, &self.before)
        } else {
            (&self.before, &self.after)
        };
        let path = &self.path;
        let mut stage = tempfile::NamedTempFile::new_in(path.parent().context("Missing parent")?)?;
        stage.write_all(after.as_bytes())?;
        stage
            .as_file()
            .set_permissions(fs::symlink_metadata(path)?.permissions())?;
        stage.as_file().sync_all()?;
        ensure!(
            files::read(path)? == *before,
            "File changed during version sync: {}",
            path.display()
        );
        stage.persist(path)?;
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Plan {
    pub changes: Vec<Change>,
    edits: Vec<Edit>,
}

impl Plan {
    pub fn inspect(&mut self, id: &str, path: &str, spec: &Value) -> Result<()> {
        let Some(version) = spec["version"].as_str() else {
            return Ok(());
        };
        let dir = Path::new(path);
        let start = self.edits.len();
        let old = files::plan(dir, spec, version, &mut self.edits)
            .with_context(|| format!("Cannot inspect project version for {id} at {path}"))?;
        if self.edits.len() > start {
            let files = self.edits[start..]
                .iter()
                .map(|edit| {
                    edit.path
                        .strip_prefix(dir)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            self.changes.push(Change::new(
                id,
                path,
                Action::Version {
                    from: old,
                    to: version.into(),
                    files,
                },
            ));
        }
        Ok(())
    }

    fn write(&self) -> Result<()> {
        // Validate the entire selection before touching any source or lock file.
        for change in &self.changes {
            let dir = &change.path;
            let Action::Version { files, .. } = &change.action else {
                bail!("Unexpected non-version change for {}", change.id);
            };
            for name in files {
                git(
                    dir,
                    &[
                        "--literal-pathspecs",
                        "ls-files",
                        "--error-unmatch",
                        "--",
                        name,
                    ],
                )
                .with_context(|| format!("Refusing to overwrite untracked file: {name}"))?;
                ensure!(
                    git(
                        dir,
                        &[
                            "--literal-pathspecs",
                            "status",
                            "--porcelain=v1",
                            "--",
                            name
                        ]
                    )?
                    .is_empty(),
                    "Commit local changes before syncing {}: {name}",
                    change.id
                );
            }
        }
        for (i, edit) in self.edits.iter().enumerate() {
            if let Err(error) = edit.replace(false) {
                for applied in self.edits[..i].iter().rev() {
                    applied.replace(true).with_context(|| {
                        format!("{error:#}; cannot restore {}", applied.path.display())
                    })?;
                }
                return Err(error);
            }
        }
        Ok(())
    }
}

pub(crate) fn sync(root: &Path, selectors: &[String], write: bool) -> Result<crate::Plan> {
    let manifest = workspace::load(root, None)?;
    ensure!(manifest.get("ground").is_some(), "Expected a Forest Ground");
    let mut wanted: BTreeSet<&str> = selectors.iter().map(String::as_str).collect();
    let mut plan = Plan::default();
    for repo in ground::entries(root, &manifest)? {
        let tree = &manifest["trees"][&repo.id];
        let mut select = |id: &str, spec: &Value| -> Result<bool> {
            if selectors.is_empty() {
                return Ok(spec["version"].is_string());
            }
            if !wanted.remove(id) {
                return Ok(false);
            }
            ensure!(spec["version"].is_string(), "No declared version for {id}");
            Ok(true)
        };
        if select(&repo.id, tree)? {
            ensure!(repo.initialized, "Missing checkout: {}", repo.path);
            let dir = Path::new(&repo.path);
            ensure!(
                git(dir, &["rev-parse", "--show-toplevel"])?.trim_end() == repo.path,
                "Invalid checkout: {}",
                repo.path
            );
            plan.inspect(&repo.id, &repo.path, tree)?;
        }
        for (leaf, spec) in tree["leaves"].as_object().into_iter().flatten() {
            let id = format!("{}#{leaf}", repo.id);
            if select(&id, spec)? {
                let path = spec["path"].as_str().context("Missing Leaf path")?;
                let source = tree["defaultRepo"].as_str().unwrap_or(&repo.path);
                ground::leaf::verify_move(root, source, path)?;
                plan.inspect(&id, path, spec)?;
            }
        }
    }
    if let Some(id) = wanted.first() {
        bail!("Expected a declared Tree or TREE#LEAF, got {id}")
    }
    if write {
        plan.write()?;
    }
    Ok(crate::Plan {
        changes: plan.changes,
    })
}
