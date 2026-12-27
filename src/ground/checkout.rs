use super::manifest::check_root;
use super::{check_path, register, tree_path, trees};
use crate::git::{git, status, Repository};
use crate::{util::stat, Action, Change};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs::Metadata, path::Path};

// Check from /, even for checkouts inside the Ground. Only Git parents strictly
// below the Ground are forbidden: an external source can have unrelated ancestors.
pub(super) fn checkout_marker(root: &Path, path: &str) -> Result<Option<Metadata>> {
    check_path(path)?;
    let path = Path::new(path);
    let mut dir = Path::new("/").to_owned();
    for part in path.components().skip(1) {
        dir.push(part);
        let Some(info) = stat(&dir)? else {
            return Ok(None);
        };
        ensure!(info.is_dir(), "Unsafe Ground path: {}", dir.display());
        if dir != path && dir != root && dir.starts_with(root) {
            ensure!(
                stat(&dir.join(".git"))?.is_none(),
                "Nested Git parent: {}",
                dir.display()
            );
        }
    }
    stat(&path.join(".git"))
}

pub(super) fn initialized(root: &Path, path: &str) -> Result<bool> {
    let Some(marker) = checkout_marker(root, path)? else {
        return Ok(false);
    };
    ensure!(marker.is_dir(), "Tree needs its own .git directory: {path}");
    Ok(true)
}

// Read-only export and external listings may refer to a submodule or linked
// worktree. A broken marker must never make Git report a parent's HEAD.
fn readable_checkout(root: &Path, path: &str) -> Result<bool> {
    let Some(marker) = checkout_marker(root, path)? else {
        return Ok(false);
    };
    ensure!(
        (marker.is_dir() || marker.is_file())
            && git(Path::new(path), &["rev-parse", "--show-toplevel"])?.trim_end_matches('\n')
                == path,
        "Invalid source checkout: {path}"
    );
    Ok(true)
}

pub fn entries(root: &Path, manifest: &Value) -> Result<Vec<Repository>> {
    registered_entries(root, manifest, &Default::default(), false)
}

impl super::local::Registrations {
    pub fn initialized(&self, root: &Path, child: &super::local::Checkout) -> Result<bool> {
        let Some(leaf) = &child.leaf else {
            return initialized(root, &child.path);
        };
        if checkout_marker(root, &child.path)?.is_none() {
            return Ok(false);
        }
        let owner = self.leaf(&super::leaf_key(&child.tree, leaf))?;
        ensure!(initialized(root, &owner.path)?, "Missing Leaf: {leaf}");
        super::leaf::worktree::verify(root, &owner.path, &child.path)?;
        Ok(true)
    }
}

pub(crate) fn registered_entries(
    root: &Path,
    manifest: &Value,
    registrations: &super::local::Registrations,
    defer_modules: bool,
) -> Result<Vec<Repository>> {
    if !crate::registry::is_managed(root)? {
        check_root(root)?;
    }
    let mut result = Vec::new();
    let project = if defer_modules {
        None
    } else {
        super::submodule::Project::for_manifest(root, manifest)?
    };
    for (id, tree) in trees(manifest)? {
        let path = tree_path(&id, &tree)?.to_owned();
        let initialized = if super::submodule::declared(&tree) {
            !defer_modules
                && project
                    .as_ref()
                    .context("Missing superproject")?
                    .checkout(root, &path, tree["commit"].as_str())?
                    .is_some()
        } else if Path::new(&path).starts_with(root) {
            initialized(root, &path)?
        } else {
            readable_checkout(root, &path)?
        };
        result.push(Repository {
            initialized,
            kind: if registrations.trees.contains(&id) {
                "local"
            } else {
                "tree"
            }
            .into(),
            id,
            path,
            pinned: tree["commit"].as_str().map(str::to_owned),
        });
    }
    for (id, child) in &registrations.children {
        result.push(Repository {
            initialized: registrations.initialized(root, child)?,
            id: registrations.display(id).into(),
            path: child.path.clone(),
            kind: child.kind().into(),
            pinned: None,
        });
    }
    Ok(result)
}

fn logical_id(entry: &Repository) -> &str {
    if entry.id.is_empty() {
        &entry.path
    } else {
        &entry.id
    }
}

pub fn capture(name: &str, root: &Path, repos: &[Repository]) -> Result<Value> {
    let mut manifest = json!({"version": 1, "ground": name, "trees": {}});
    manifest["directories"] = json!([]);
    let mut dirty = Vec::new();
    for entry in repos {
        if entry.kind == "directory" {
            manifest["directories"]
                .as_array_mut()
                .unwrap()
                .push(json!(entry.path));
            continue;
        }
        let path = root.join(&entry.path);
        let absolute = path.to_str().context("Non-UTF8 repository path")?;
        ensure!(
            entry.initialized && readable_checkout(root, absolute)?,
            "Invalid source checkout: {}",
            entry.path
        );
        let state = status(root, entry)?;
        let commit = state
            .commit
            .with_context(|| format!("No checked out commit: {}", entry.path))?;
        if state.state.contains("dirty") {
            dirty.push(entry.path.as_str());
        }
        let tree = json!({"path": absolute, "ref": "HEAD", "commit": commit});
        register(&mut manifest, logical_id(entry), tree)?;
    }
    if !dirty.is_empty() {
        eprintln!(
            "Only commits will be recorded; local edits excluded: {}",
            dirty.join(", ")
        );
    }
    Ok(manifest)
}

fn check_checkout(root: &Path, entry: &Repository, manifest: &Value) -> Result<()> {
    if super::submodule::declared(&manifest["trees"][&entry.id]) {
        ensure!(
            entry.initialized
                && super::submodule::checkout(root, &entry.path, entry.pinned.as_deref())?
                    .is_some(),
            "Uninitialized submodule: {}; run git submodule update --init in its superproject",
            entry.path
        );
        return Ok(());
    }
    ensure!(
        entry.initialized && initialized(root, &entry.path)?,
        "Missing local checkout: {}",
        entry.path
    );
    // A damaged .git directory must never let Git operate on the Ground itself.
    check_root(Path::new(&entry.path)).with_context(|| format!("Invalid checkout: {}", entry.path))
}

fn required_pin<'a>(root: &Path, entry: &'a Repository) -> Result<&'a str> {
    if let Some(pin) = entry.pinned.as_deref() {
        return Ok(pin);
    }
    let hint = if crate::registry::is_managed(root)? {
        "run forest lock --lock-file <source.lock> --apply and redeploy the NixOS configuration"
    } else {
        "run forest lock --apply"
    };
    anyhow::bail!("Missing or stale pin for {}; {hint}", entry.id)
}

pub(super) fn apply(
    root: &Path,
    manifest: &Value,
    selected: &[Repository],
    write: bool,
    require_clean: bool,
) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    let mut updates = Vec::new();
    // Preflight the entire selection locally before moving any HEAD.
    for repo in selected.iter().filter(|r| r.kind == "tree") {
        check_checkout(root, repo, manifest)?;
        let pin = required_pin(root, repo)?;
        let cwd = Path::new(&repo.path);
        let object = format!("{pin}^{{commit}}");
        ensure!(
            git(cwd, &["rev-parse", "--verify", &object]).is_ok_and(|rev| rev.trim() == pin),
            "Missing local commit {pin} for {}",
            repo.path
        );
        let current = status(root, repo)?;
        if current.commit == repo.pinned && !require_clean {
            continue;
        }
        ensure!(
            !current.state.contains("dirty"),
            "Refusing to update dirty checkout: {}",
            repo.path
        );
        if current.commit == repo.pinned {
            continue;
        }
        ensure!(
            current.branch.as_deref() == Some("(detached)"),
            "Refusing to change a local branch: {}",
            repo.path
        );
        let head = current.commit.context("Missing checkout commit")?;
        ensure!(
            git(cwd, &["merge-base", "--is-ancestor", &head, pin]).is_ok(),
            "Refusing non-fast-forward update: {}",
            repo.path
        );
        changes.push(Change::new(
            &repo.id,
            &repo.path,
            Action::Update {
                from: head.clone(),
                to: pin.into(),
            },
        ));
        updates.push((repo, head, pin));
    }
    if write {
        for (repo, head, pin) in updates {
            check_checkout(root, repo, manifest)?;
            let current = status(root, repo)?;
            ensure!(
                !current.state.contains("dirty")
                    && current.branch.as_deref() == Some("(detached)")
                    && current.commit.as_ref() == Some(&head),
                "Checkout changed; retry: {}",
                repo.path
            );
            git(
                Path::new(&repo.path),
                &[
                    "checkout",
                    "--no-overwrite-ignore",
                    "--no-recurse-submodules",
                    "--detach",
                    pin,
                ],
            )?;
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{discover, git_isolated};
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn exported_tree_keeps_its_original_checkout_under_another_git_parent() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let workspace = temp.path().join("workspace");
        let ground = temp.path().join("ground");
        let src = workspace.join("projects/app");
        git_isolated(temp.path(), &["init", "workspace"])?;
        git_isolated(&workspace, &["init", "projects/app"])?;
        git_isolated(
            &src,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        )?;
        let repos = discover(&workspace, false)?;
        let manifest = capture("demo", &workspace, &repos)?;
        assert_eq!(
            manifest["trees"]["projects/app"]["path"],
            src.to_str().unwrap()
        );
        git_isolated(temp.path(), &["init", "ground"])?;
        let trees = entries(&ground, &manifest)?;
        assert!(trees[0].initialized);
        assert_eq!(trees[0].path, src.to_str().unwrap());
        assert!(!ground.join("projects").exists());

        git_isolated(&src, &["worktree", "add", "--detach", "../linked", "HEAD"])?;
        let linked = workspace.join("projects/linked");
        let read_only = json!({
            "version": 1, "ground": "demo", "trees": {"linked": {"path": linked}}
        });
        let linked_trees = entries(&ground, &read_only)?;
        assert!(linked_trees[0].initialized);
        assert!(check_checkout(&ground, &linked_trees[0], &read_only).is_err());
        assert!(
            crate::ground::leaf::source_commit(&ground, linked.to_str().unwrap(), "HEAD").is_err()
        );

        fs::remove_dir_all(src.join(".git"))?;
        fs::create_dir(src.join(".git"))?;
        assert!(entries(&ground, &manifest).is_err());
        Ok(())
    }

    #[test]
    fn component_checks_start_above_ground_and_reject_embedded_git_below_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let outer = temp.path().join("outer");
        let ground = outer.join("ground");
        let tree = ground.join("app");
        for dir in [&outer, &ground, &tree] {
            fs::create_dir_all(dir.join(".git"))?;
        }
        assert!(initialized(&ground, tree.to_str().unwrap())?);
        assert!(initialized(&ground, "app").is_err());
        assert!(initialized(&ground, tree.join("nested").to_str().unwrap()).is_err());
        let alias = temp.path().join("alias");
        symlink(&outer, &alias)?;
        let linked = alias.join("ground/app");
        assert!(initialized(&ground, linked.to_str().unwrap()).is_err());
        assert!(initialized(&alias.join("ground"), linked.to_str().unwrap()).is_err());
        Ok(())
    }
}
