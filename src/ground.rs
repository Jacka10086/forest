//! Ground manifest names and local tree invariants.

mod checkout;
pub mod eval;
pub mod leaf;
pub mod local;
pub mod lock;
mod manifest;
mod reconcile;
mod relocate;
pub(crate) mod submodule;

pub(crate) use checkout::registered_entries;
pub use checkout::{capture, entries};
pub(crate) use manifest::check_root;
pub use manifest::{create, manifest_file, metadata};
pub use reconcile::{apply, ApplyOptions};

use anyhow::{ensure, Context, Result};
use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde_json::Value;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

pub(crate) const MANIFEST: &str = "forest.nix";

fn segment(s: &str) -> bool {
    static SEGMENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}_][\p{L}\p{N}_.-]*$").unwrap());
    // Keep manifests safe to read in clients that use JavaScript object keys.
    SEGMENT.is_match(s)
        && !matches!(
            s,
            MANIFEST
                | "ground.lock"
                | "flake.nix"
                | "flake.lock"
                | "ground.yaml"
                | "forest.yaml"
                | "__proto__"
                | "constructor"
                | "hasOwnProperty"
                | "isPrototypeOf"
                | "propertyIsEnumerable"
                | "toLocaleString"
                | "toString"
                | "valueOf"
                | "__defineGetter__"
                | "__defineSetter__"
                | "__lookupGetter__"
                | "__lookupSetter__"
        )
}

pub fn check_id(id: &str) -> Result<()> {
    ensure!(
        id.split('/')
            .all(|s| segment(s) && !matches!(s, "outPath" | "__toString")),
        "Invalid tree ID: {id}"
    );
    Ok(())
}

pub(crate) fn check_path(path: &str) -> Result<()> {
    ensure!(
        path.strip_prefix('/').is_some_and(|rest| {
            crate::util::valid_path(rest)
                && rest.split('/').all(|part| {
                    !matches!(
                        part,
                        MANIFEST
                            | "ground.lock"
                            | "flake.nix"
                            | "flake.lock"
                            | "ground.yaml"
                            | "forest.yaml"
                    )
                })
        }),
        "Unsafe tree path: expected a normalized absolute path, got {path:?}"
    );
    Ok(())
}

fn tree_path<'a>(id: &str, tree: &'a Value) -> Result<&'a str> {
    let path = tree["path"]
        .as_str()
        .with_context(|| format!("Missing absolute path for {id}"))?;
    check_path(path)?;
    Ok(path)
}

// Old deployed snapshots and saved user registrations predate absolute paths.
// New Nix and CLI input must pass check_path directly, without this conversion.
pub(crate) fn saved_path(root: &Path, path: &str) -> Result<String> {
    if path.starts_with('/') {
        check_path(path)?;
        return Ok(path.to_owned());
    }
    ensure!(path.split('/').all(segment), "Unsafe tree path: {path}");
    let absolute = root.join(path);
    let absolute = absolute.to_str().context("Non-UTF8 Ground path")?;
    check_path(absolute)?;
    Ok(absolute.to_owned())
}

pub(crate) fn check_location(
    root: &Path,
    manifest: &Value,
    id: &str,
    path: &str,
    leaf: bool,
) -> Result<()> {
    let path = Path::new(path);
    ensure!(
        !root.starts_with(path),
        "Checkout overlaps Ground: {}",
        path.display()
    );
    if leaf {
        ensure!(
            !path.starts_with(root.join("trees")) && !path.starts_with(root.join("modules")),
            "Reserved Ground module directory: {}",
            path.display()
        );
    }
    for dir in manifest["directories"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let absolute = root.join(dir.strip_suffix("/*").unwrap_or(dir));
        ensure!(
            id != dir && !path.starts_with(&absolute) && !absolute.starts_with(path),
            "Tree overlaps directory: {} and {dir}",
            path.display()
        );
    }
    Ok(())
}

pub(crate) fn validate_locations(root: &Path, config: &Value) -> Result<()> {
    for (id, tree) in config["trees"]
        .as_object()
        .context("Expected a trees mapping")?
    {
        check_location(root, config, id, tree_path(id, tree)?, false)?;
    }
    for leaf in declared_leaves(config)? {
        check_location(root, config, &leaf.key(), leaf.path, true)?;
    }
    for wt in declared_worktrees(config)? {
        check_location(root, config, &wt.key(), wt.path, true)?;
    }
    Ok(())
}

// Resolve `..` without dereferencing symlinks or requiring a repository to exist.
fn normalize_absolute(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            normalized.pop();
        } else {
            normalized.push(component);
        }
    }
    normalized
}

fn sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn name(manifest: &Value) -> Result<&str> {
    manifest["ground"]
        .as_str()
        .filter(|s| segment(s))
        .context("Expected a valid meta.name")
}

#[derive(Debug)]
pub struct DeclaredLeaf<'a> {
    pub tree: &'a str,
    pub id: &'a str,
    pub path: &'a str,
    pub branch: &'a str,
}

pub(crate) fn leaf_key(tree: &str, leaf: &str) -> String {
    format!("{tree}#{leaf}")
}

impl DeclaredLeaf<'_> {
    pub fn key(&self) -> String {
        leaf_key(self.tree, self.id)
    }
}

fn check_repository(spec: &Value) -> Result<()> {
    // Also validate managed snapshots, which may not come from the Nix module.
    static REMOTE: LazyLock<Regex> = LazyLock::new(|| {
        let user = "[a-zA-Z0-9._-]+@";
        let host = "[a-zA-Z0-9][a-zA-Z0-9.-]*";
        let prefix = format!("((https://|ssh://({user})?){host}(:[0-9]+)?/|{user}{host}:)");
        Regex::new(&format!("^{prefix}[a-zA-Z0-9._~%+-][a-zA-Z0-9._~%+/-]*$")).unwrap()
    });
    match spec.get("location") {
        Some(location) if location == "remote" => ensure!(
            spec["remoteUrl"]
                .as_str()
                .is_some_and(|url| REMOTE.is_match(url)),
            "Remote repository requires a credential-free HTTPS or SSH remoteUrl"
        ),
        location => {
            ensure!(
                location.is_none_or(|v| v == "local"),
                "Invalid location: expected local or remote"
            );
            ensure!(
                spec.get("remoteUrl").is_none(),
                "remoteUrl requires location = remote"
            );
        }
    }
    if let Some(value) = spec.get("visibility") {
        ensure!(
            matches!(value.as_str(), Some("public" | "private")),
            "Invalid visibility: expected public or private"
        );
    }
    Ok(())
}

pub fn declared_leaves(manifest: &Value) -> Result<Vec<DeclaredLeaf<'_>>> {
    let trees = manifest["trees"]
        .as_object()
        .context("Expected a trees mapping")?;
    let mut leaves = Vec::new();
    for (tree, node) in trees {
        let Some(items) = node.get("leaves") else {
            continue;
        };
        for (id, leaf) in items.as_object().context("Expected a leaves mapping")? {
            check_id(id)?;
            ensure!(
                leaf.as_object()
                    .is_some_and(|fields| fields.keys().all(|key| matches!(
                        key.as_str(),
                        "path"
                            | "branch"
                            | "worktrees"
                            | "location"
                            | "remoteUrl"
                            | "visibility"
                            | "version"
                            | "versionFile"
                            | "versionField"
                    ))),
                "Invalid Leaf declaration: {id}"
            );
            check_repository(leaf).with_context(|| format!("Leaf {tree}#{id}"))?;
            crate::version::validate(leaf)
                .with_context(|| format!("Invalid version for Leaf {tree}#{id}"))?;
            let path = tree_path(id, leaf)?;
            let branch = match leaf.get("branch") {
                Some(value) => value.as_str().context("Expected a Leaf branch name")?,
                None => id,
            };
            lock::validate_ref(branch)?;
            ensure!(
                branch != "HEAD" && !branch.starts_with("refs/"),
                "Invalid Leaf branch: {branch}"
            );
            leaves.push(DeclaredLeaf {
                tree,
                id,
                path,
                branch,
            });
        }
    }
    Ok(leaves)
}

#[derive(Debug)]
pub struct DeclaredWorktree<'a> {
    pub tree: &'a str,
    pub leaf: &'a str,
    pub id: &'a str,
    pub path: &'a str,
    pub branch: &'a str,
}

pub(crate) fn worktree_key(tree: &str, leaf: &str, name: &str) -> String {
    format!("{tree}#{leaf}*{name}")
}

impl DeclaredWorktree<'_> {
    pub fn key(&self) -> String {
        worktree_key(self.tree, self.leaf, self.id)
    }
}

pub fn declared_worktrees(manifest: &Value) -> Result<Vec<DeclaredWorktree<'_>>> {
    let mut worktrees = Vec::new();
    for leaf in declared_leaves(manifest)? {
        let node = &manifest["trees"][leaf.tree]["leaves"][leaf.id];
        let Some(items) = node.get("worktrees") else {
            continue;
        };
        let mut branches = vec![Path::new(leaf.branch)];
        for (id, item) in items.as_object().context("Expected a worktrees mapping")? {
            check_id(id)?;
            ensure!(
                item.as_object().is_some_and(|fields| fields
                    .keys()
                    .all(|key| matches!(key.as_str(), "path" | "branch"))),
                "Invalid Worktree declaration: {}*{id}",
                leaf.id
            );
            let path = tree_path(id, item)?;
            let branch = match item.get("branch") {
                Some(value) => value.as_str().context("Expected a Worktree branch name")?,
                None => id,
            };
            lock::validate_ref(branch)?;
            ensure!(
                branch != "HEAD" && !branch.starts_with("refs/"),
                "Invalid Worktree branch: {branch}"
            );
            let reference = Path::new(branch);
            ensure!(
                !branches
                    .iter()
                    .any(|other| reference.starts_with(other) || other.starts_with(reference)),
                "Conflicting worktree branch {branch} in Leaf {}",
                leaf.id
            );
            branches.push(reference);
            worktrees.push(DeclaredWorktree {
                tree: leaf.tree,
                leaf: leaf.id,
                id,
                path,
                branch,
            });
        }
    }
    Ok(worktrees)
}

pub fn trees(manifest: &Value) -> Result<IndexMap<String, Value>> {
    static SHELL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u)^\w[\w-]*$").unwrap());
    ensure!(
        manifest["version"].as_f64() == Some(1.0) && manifest["trees"].is_object(),
        "Expected version: 1 and trees: {{...}}"
    );
    ensure!(
        manifest.get("repositories").is_none(),
        "Expected trees, not repositories"
    );
    name(manifest)?;
    let items = manifest["trees"].as_object().unwrap();
    let mut paths = IndexSet::new();
    for (id, tree) in items {
        check_id(id)?;
        let fields = tree
            .as_object()
            .with_context(|| format!("Invalid tree: {id}"))?;
        for field in fields.keys() {
            ensure!(
                matches!(
                    field.as_str(),
                    "type"
                        | "ref"
                        | "path"
                        | "environment"
                        | "commit"
                        | "rev"
                        | "defaultRepo"
                        | "defaultBranch"
                        | "location"
                        | "remoteUrl"
                        | "visibility"
                        | "version"
                        | "versionFile"
                        | "versionField"
                        | "leaves"
                ),
                "Unexpected tree field for {id}: {field}"
            );
        }
        check_repository(tree).with_context(|| format!("Tree {id}"))?;
        crate::version::validate(tree).with_context(|| format!("Invalid version for Tree {id}"))?;
        if let Some(kind) = tree.get("type") {
            ensure!(
                matches!(kind.as_str(), Some("standalone" | "submodule")),
                "Invalid Tree type for {id}"
            );
            if submodule::declared(tree) {
                ensure!(
                    tree.get("rev").is_none()
                        && tree.get("ref").is_none_or(|r| r == "HEAD")
                        && tree.get("defaultRepo").is_none_or(|r| r == &tree["path"]),
                    "Submodule {id} uses its Gitlink, HEAD and its own checkout"
                );
            }
        }
        if let Some(reference) = tree.get("ref") {
            lock::validate_ref(
                reference
                    .as_str()
                    .with_context(|| format!("Invalid ref for {id}"))?,
            )?;
        }
        if let Some(repo) = tree.get("defaultRepo") {
            check_path(repo.as_str().context("Expected a defaultRepo path")?)
                .with_context(|| format!("Invalid local defaultRepo for {id}"))?;
        }
        if let Some(branch) = tree.get("defaultBranch") {
            let branch = branch.as_str().context("Expected a defaultBranch name")?;
            ensure!(
                !branch.starts_with("refs/"),
                "Expected a short local branch name for {id}"
            );
            lock::validate_ref(branch)?;
        }
        if let Some(rev) = tree.get("rev") {
            ensure!(
                rev.as_str().is_some_and(lock::valid_rev),
                "Invalid Tree rev for {id}"
            );
        }
        if let Some(commit) = tree.get("commit") {
            ensure!(
                commit.as_str().is_some_and(sha),
                "Expected full commit for {id}"
            );
        }
        if let Some(shell) = tree.get("environment") {
            ensure!(
                shell.as_str().is_some_and(|s| SHELL.is_match(s)),
                "Invalid devShell name: {id}"
            );
        }
        let path = tree_path(id, tree)?;
        ensure!(paths.insert(path), "Duplicate tree path: {path}");
    }
    for leaf in declared_leaves(manifest)? {
        ensure!(
            paths.insert(leaf.path),
            "Duplicate Leaf path: {}",
            leaf.path
        );
    }
    for wt in declared_worktrees(manifest)? {
        ensure!(
            paths.insert(wt.path),
            "Duplicate Worktree path: {}",
            wt.path
        );
    }
    for &path in &paths {
        for (i, _) in path.match_indices('/') {
            ensure!(!paths.contains(&path[..i]), "Nested tree path: {path}");
        }
    }
    Ok(items
        .iter()
        .map(|(id, tree)| {
            let mut tree = tree.clone();
            if tree.get("ref").is_none() {
                tree["ref"] = Value::String("HEAD".into());
            }
            (id.clone(), tree)
        })
        .collect())
}

pub fn tree_mut<'a>(manifest: &'a mut Value, id: &str) -> Result<&'a mut Value> {
    check_id(id)?;
    manifest
        .get_mut("trees")
        .and_then(|items| items.get_mut(id))
        .with_context(|| format!("Unknown tree: {id}"))
}

pub fn register(manifest: &mut Value, id: &str, tree: Value) -> Result<()> {
    check_id(id)?;
    let items = manifest
        .get_mut("trees")
        .and_then(Value::as_object_mut)
        .context("Expected a trees mapping")?;
    ensure!(!items.contains_key(id), "Tree already exists: {id}");
    items.insert(id.to_owned(), tree);
    if let Err(error) = trees(manifest) {
        manifest["trees"].as_object_mut().unwrap().remove(id);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tree_ids_are_opaque_safe_paths() -> Result<()> {
        for id in [
            "",
            "/abs",
            "a/",
            "a//b",
            "../a",
            "a/./b",
            "a\\b",
            "a/.git",
            "a/ground.lock/b",
            "a/outPath",
            "__toString/b",
            "x/constructor/y",
        ] {
            assert!(check_id(id).is_err(), "{id:?}");
        }
        let mut manifest = json!({"version": 1, "ground": "demo", "trees": {}});
        for id in [
            "one",
            "ui/button",
            "工具/api/main",
            "four/or/more/v1.0/src-2",
        ] {
            let path = format!("/work/{id}");
            let tree = json!({"path":path});
            register(&mut manifest, id, tree.clone())?;
            assert_eq!(manifest["trees"][id], tree);
            assert_eq!(tree_path(id, tree_mut(&mut manifest, id)?)?, path);
            assert!(register(&mut manifest, id, tree).is_err());
        }
        let nested = json!({"path":"/work/one/more"});
        assert!(register(&mut manifest, "one/more", nested).is_err());
        assert!(tree_mut(&mut manifest, "one/more").is_err());
        register(&mut manifest, "one/more", json!({"path": "/elsewhere"}))?;
        assert_eq!(trees(&manifest)?.len(), 5);
        assert_eq!(trees(&manifest)?["one"]["ref"], "HEAD");
        assert!(manifest.get("repositories").is_none());
        Ok(())
    }

    #[test]
    fn repository_paths_are_absolute_and_canonical() {
        for invalid in [
            "",
            "/",
            "src/app",
            "//app",
            "/app/",
            "/a/./b",
            "/a/../b",
            "/a/.Git/index",
            "/a/forest.nix",
            "/a\nb",
        ] {
            assert!(check_path(invalid).is_err(), "{invalid}");
        }
        for path in ["/srv/app", "/tmp/.hidden/my project", "/home/工具/项目"] {
            assert!(check_path(path).is_ok(), "{path}");
        }
    }

    #[test]
    fn tree_fields_and_paths_are_validated() -> Result<()> {
        let mut manifest = json!({"version": 1, "ground": "demo", "trees": {}});
        let tree = json!({"path":"/work/lib", "ref": "HEAD", "commit": "a".repeat(40)});
        register(&mut manifest, "lib", tree)?;
        let id = "工具/api/main";
        register(
            &mut manifest,
            id,
            json!({"path":"/work/工具/api/main", "ref": "main", "commit": "b".repeat(64)}),
        )?;
        for (field, value, message) in [
            ("repo", "/source", "Unexpected tree field"),
            ("ref", "--invalid", "Invalid Git ref"),
            ("path", "/work/lib", "Duplicate tree path"),
            ("path", "/work/lib/extra", "Nested tree path"),
            ("path", "../escape", "Unsafe tree path"),
            ("path", "ground.yaml", "Unsafe tree path"),
            ("environment", "bad.name", "Invalid devShell"),
        ] {
            let mut invalid = manifest.clone();
            tree_mut(&mut invalid, id)?[field] = json!(value);
            assert!(trees(&invalid).unwrap_err().to_string().contains(message));
        }
        manifest["directories"] = json!(["工具/api"]);
        assert!(validate_locations(Path::new("/work"), &manifest)
            .unwrap_err()
            .to_string()
            .contains("overlaps directory"));
        Ok(())
    }
}
