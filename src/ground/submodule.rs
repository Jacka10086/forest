//! A submodule Tree gets its pin from the containing Git index, not ground.lock.
use super::{checkout::checkout_marker, tree_path};
use crate::git::{git_isolated as git, gitlinks, submodule_config, SubmoduleConfig};
use crate::util::{stat, valid_path};
use anyhow::{ensure, Context, Result};
use indexmap::IndexMap;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub(crate) fn declared(tree: &Value) -> bool {
    tree["type"] == "submodule"
}

pub(super) fn relative<'a>(root: &Path, path: &'a str) -> Result<&'a str> {
    Path::new(path)
        .strip_prefix(root)
        .with_context(|| format!("Submodule must be inside the Ground: {path}"))?
        .to_str()
        .context("Non-UTF8 submodule path")
}

pub(super) struct Project {
    modules: SubmoduleConfig,
    links: IndexMap<String, String>,
}

impl Project {
    pub(super) fn for_manifest(root: &Path, manifest: &Value) -> Result<Option<Self>> {
        let trees = manifest["trees"].as_object().context("Missing trees")?;
        trees
            .values()
            .any(declared)
            .then(|| Self::read(root))
            .transpose()
    }

    fn read(root: &Path) -> Result<Self> {
        let modules = submodule_config(root)?;
        ensure!(
            root.starts_with(&modules.parent),
            "Invalid superproject root"
        );
        Ok(Self {
            modules,
            links: gitlinks(root, true)?,
        })
    }

    // A previous deployment can bind a Tree to an arbitrary section name.
    // For older layouts only an exact, unique Tree ID is safe to infer.
    pub(super) fn current(
        &self,
        root: &Path,
        id: &str,
        dest: &str,
        previous: Option<&str>,
    ) -> Result<String> {
        let rel = relative(root, dest)?;
        if self.links.contains_key(rel) {
            let (name, _) = self.lookup(root, dest)?;
            let expected = previous.or_else(|| {
                self.modules
                    .config
                    .values()
                    .flatten()
                    .any(|n| n == id)
                    .then_some(id)
            });
            ensure!(
                expected.is_none_or(|old| old == name),
                "Submodule ownership changed for {id}: {dest}"
            );
            return Ok(dest.to_owned());
        }
        let name = previous.unwrap_or(id);
        let mut matches = self
            .modules
            .config
            .iter()
            .filter(|(_, names)| names.iter().any(|n| n == name));
        let (from, _) = matches
            .next()
            .with_context(|| format!("Missing Gitlink for {dest}; no submodule section {name}"))?;
        ensure!(
            matches.next().is_none() && valid_path(from),
            "Ambiguous or invalid submodule section {name}"
        );
        Ok(root
            .join(from)
            .to_str()
            .context("Invalid submodule path")?
            .to_owned())
    }

    pub(super) fn lookup(&self, root: &Path, path: &str) -> Result<(&str, &str)> {
        let rel = relative(root, path)?;
        let pin = self
            .links
            .get(rel)
            .with_context(|| format!("Missing Gitlink for {path}"))?;
        let names = self
            .modules
            .config
            .get(rel)
            .with_context(|| format!("Missing .gitmodules entry for {path}"))?;
        ensure!(
            names.len() == 1 && valid_path(&names[0]),
            "Invalid or duplicate .gitmodules mapping for {path}"
        );
        Ok((&names[0], pin))
    }
}

pub(crate) fn bind(root: &Path, manifest: &mut Value) -> Result<()> {
    let Some(project) = Project::for_manifest(root, manifest)? else {
        return Ok(());
    };
    for (id, tree) in manifest["trees"].as_object_mut().unwrap().iter_mut() {
        if !declared(tree) {
            continue;
        }
        let path = tree_path(id, tree)?;
        let (_, pin) = project.lookup(root, path)?;
        tree["commit"] = Value::String(pin.to_owned());
    }
    Ok(())
}

// A gitfile alone is not proof of ownership: it can also be a linked worktree,
// or point at a different checkout. Match Git's actual paths against both the
// superproject's Gitlink and its modules/<name> directory (name survives git mv).
pub(crate) fn checkout(root: &Path, path: &str, expected: Option<&str>) -> Result<Option<PathBuf>> {
    Project::read(root)?.checkout(root, path, expected)
}

impl Project {
    pub(super) fn checkout(
        &self,
        root: &Path,
        path: &str,
        expected: Option<&str>,
    ) -> Result<Option<PathBuf>> {
        let (name, pin) = self.lookup(root, path)?;
        ensure!(
            expected.is_none_or(|old| old == pin),
            "Gitlink changed; retry: {path}"
        );
        let Some(marker) = checkout_marker(root, path)? else {
            return Ok(None);
        };
        ensure!(marker.is_file(), "Expected a submodule gitfile: {path}");
        let parent = &self.modules.parent;
        let common = git(
            parent,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let metadata = Path::new(common.trim_end()).join("modules").join(name);
        let dir = Path::new(path);
        ensure!(
            metadata.canonicalize()? == metadata
                && stat(&metadata.join("commondir"))?.is_none()
                && Path::new(git(dir, &["rev-parse", "--absolute-git-dir"])?.trim_end())
                    == metadata
                && Path::new(git(dir, &["rev-parse", "--show-toplevel"])?.trim_end()) == dir
                && Path::new(
                    git(dir, &["rev-parse", "--show-superproject-working-tree"])?.trim_end()
                ) == parent,
            "Invalid submodule checkout: {path}"
        );
        Ok(Some(metadata))
    }
}

// Staging is a separate, explicit operation. It never checks out a commit or
// copies child files into the parent, even if the path disappears mid-update.
pub(super) fn clean_head(root: &Path, path: &str, old: &str) -> Result<String> {
    ensure!(
        checkout(root, path, Some(old))?.is_some(),
        "Uninitialized submodule: {path}"
    );
    let dir = Path::new(path);
    ensure!(
        git(
            dir,
            &[
                "status",
                "--porcelain=v1",
                "--untracked-files=normal",
                "--ignore-submodules=none"
            ]
        )?
        .is_empty(),
        "Commit local changes before updating submodule {path}"
    );
    let head = git(dir, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    Ok(head.trim_end().to_owned())
}

pub(super) fn stage(root: &Path, updates: &[(&str, &str, String)], apply: bool) -> Result<()> {
    let project = Project::read(root)?;
    let parent = &project.modules.parent;
    let mut specs = Vec::new();
    for (path, _, head) in updates {
        let rel = Path::new(path)
            .strip_prefix(parent)?
            .to_str()
            .context("Invalid Gitlink path")?;
        git(
            parent,
            &[
                "--literal-pathspecs",
                "diff",
                "--cached",
                "--quiet",
                "--ignore-submodules=none",
                "--",
                rel,
            ],
        )
        .with_context(|| format!("Refusing to replace a staged Gitlink: {path}"))?;
        specs.push(format!("160000,{head},{rel}"));
    }
    if apply {
        crate::git::stage_gitlinks(parent, &specs, || {
            for (path, old, head) in updates {
                ensure!(
                    clean_head(root, path, old)? == *head,
                    "Submodule changed; retry: {path}"
                );
            }
            Ok(())
        })?;
    }
    Ok(())
}
