//! Per-user checkout registrations, separate from the deployed declaration and pins.
use crate::{registry, util::stat};
use anyhow::{ensure, Context, Result};
use rustix::fs::{flock, FlockOperation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Settings {
    // Only user registrations have a path. Overrides cannot move a declared Tree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_tree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_leaf: Option<String>,
    // Fixed at creation; a changed declaration must not reparent a live worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
}

type Trees = BTreeMap<String, Settings>;

pub struct Checkout {
    pub tree: String,
    pub leaf: Option<String>,
    pub path: String,
    pub branch: String,
}

impl Checkout {
    pub fn kind(&self) -> &'static str {
        if self.leaf.is_some() {
            "worktree"
        } else {
            "leaf"
        }
    }
}

// Never flatten children into manifest.trees: Worktree IDs are scoped to a Leaf,
// and neither kind of child is a Ground pin.
#[derive(Default)]
pub struct Registrations {
    pub(super) trees: BTreeSet<String>,
    pub children: BTreeMap<String, Checkout>,
    // None marks an ambiguous short name. The canonical keys always resolve exactly.
    names: BTreeMap<String, Option<String>>,
}

impl Registrations {
    pub fn resolve<'a>(&'a self, address: &'a str) -> Result<&'a str> {
        if let Some(key) = self.names.get(address) {
            return key
                .as_deref()
                .with_context(|| format!("Ambiguous checkout {address}; use TREE#{address}"));
        }
        if let Some((tree, id)) = address.split_once('#') {
            ensure!(
                !id.contains('#'),
                "Use tree#leaf*worktree, not a second '#': {address}"
            );
            let kind = if id.contains('*') { "Worktree" } else { "Leaf" };
            anyhow::bail!("No {kind} {id} registered under Tree {tree}");
        }
        // A misspelled short Worktree address must never broaden into an exec glob.
        if let Some((leaf, name)) = address.split_once('*') {
            if self.names.contains_key(leaf) && super::check_id(name).is_ok() {
                anyhow::bail!("No Worktree {name} registered under Leaf {leaf}");
            }
        }
        Ok(address)
    }

    pub fn display<'a>(&self, key: &'a str) -> &'a str {
        if let Some((_, short)) = key.split_once('#') {
            if self.names.get(short).and_then(Option::as_deref) == Some(key) {
                return short;
            }
        }
        key
    }

    pub fn leaf(&self, id: &str) -> Result<&Checkout> {
        self.children
            .get(id)
            .filter(|c| c.leaf.is_none())
            .with_context(|| format!("Expected a Leaf: {id}"))
    }

    fn check_paths(&self, manifest: &Value) -> Result<()> {
        let mut paths = HashSet::new();
        for path in manifest["trees"]
            .as_object()
            .unwrap()
            .values()
            .map(|t| t["path"].as_str().unwrap())
            .chain(self.children.values().map(|c| c.path.as_str()))
        {
            ensure!(paths.insert(path), "Duplicate tree path: {path}");
        }
        for &path in &paths {
            for (pos, _) in path.match_indices('/') {
                ensure!(!paths.contains(&path[..pos]), "Nested tree path: {path}");
            }
        }
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Store(BTreeMap<PathBuf, Trees>);

// Old user settings used a Ground-wide Leaf name, and either '#' or '*'
// between a Leaf and Worktree. Only the recorded parents authorize a migration.
fn scoped_key(id: &str, entry: &Settings) -> Result<String> {
    let Some(tree) = &entry.source_tree else {
        ensure!(entry.source_leaf.is_none(), "Missing source Tree: {id}");
        super::check_id(id)?;
        return Ok(id.into());
    };
    super::check_id(tree)?;
    if let Some(leaf) = &entry.source_leaf {
        super::check_id(leaf)?;
        let parent = super::leaf_key(tree, leaf);
        let name = [&parent, leaf]
            .into_iter()
            .find_map(|prefix| {
                let rest = id.strip_prefix(prefix)?;
                rest.strip_prefix('*').or_else(|| rest.strip_prefix('#'))
            })
            .with_context(|| format!("Invalid saved Worktree ID: {id}"))?;
        super::check_id(name)?;
        Ok(super::worktree_key(tree, leaf, name))
    } else {
        let name = id.split_once('#').map_or(id, |(_, leaf)| leaf);
        super::check_id(name)?;
        let key = super::leaf_key(tree, name);
        ensure!(id == name || id == key, "Invalid saved Leaf ID: {id}");
        Ok(key)
    }
}

fn read(path: &Path) -> Result<Store> {
    let Some(meta) = stat(path)? else {
        return Ok(Store::default());
    };
    ensure!(meta.is_file(), "Not a regular file: {}", path.display());
    let mut store: Store = serde_json::from_reader(fs::File::open(path)?)
        .with_context(|| format!("Invalid Forest user settings: {}", path.display()))?;
    for (root, trees) in &mut store.0 {
        for (id, mut entry) in std::mem::take(trees) {
            let key = scoped_key(&id, &entry)?;
            for saved in [
                &mut entry.path,
                &mut entry.default_repo,
                &mut entry.worktree_source,
            ]
            .into_iter()
            .flatten()
            {
                *saved = super::saved_path(root, saved)?;
            }
            ensure!(
                trees.insert(key.clone(), entry).is_none(),
                "Conflicting saved checkout IDs: {key}"
            );
        }
    }
    Ok(store)
}

impl Store {
    pub fn load() -> Result<Self> {
        if registry::pinned_file().is_some() {
            return Ok(Self::default());
        }
        match registry::config_home() {
            Some(home) => read(&home.join("forest/trees.json")),
            None => Ok(Self::default()),
        }
    }

    pub fn settings(&mut self, root: &Path) -> &mut Trees {
        self.0.entry(root.to_owned()).or_default()
    }

    // Include declarations in ambiguity checks, but remove only user settings.
    // Do not require a valid merge: a stale registration must still be forgettable.
    pub fn forget(
        &mut self,
        root: &Path,
        manifest: &Value,
        address: &str,
        kind: &str,
    ) -> Result<String> {
        let view = self.view(root, manifest)?;
        let id = view.resolve(address)?;
        let settings = self.settings(root);
        let entry = settings
            .get(id)
            .with_context(|| format!("No user registration or override for {id}"))?;
        let expected = if entry.source_leaf.is_some() {
            "worktree"
        } else if entry.source_tree.is_some() {
            "leaf"
        } else {
            "tree"
        };
        ensure!(expected == kind, "Not a {kind}: {id}");
        ensure!(
            !settings.values().any(|child| {
                child.source_tree.as_deref().is_some_and(|tree| {
                    (entry.path.is_some() && tree == id)
                        || child
                            .source_leaf
                            .as_deref()
                            .is_some_and(|leaf| super::leaf_key(tree, leaf) == id)
                })
            }),
            "Forget child registrations before forgetting {id}"
        );
        settings.remove(id);
        Ok(view.display(id).into())
    }

    fn view(&self, root: &Path, manifest: &Value) -> Result<Registrations> {
        let mut local = Registrations::default();
        for leaf in super::declared_leaves(manifest)? {
            local.children.insert(
                leaf.key(),
                Checkout {
                    tree: leaf.tree.into(),
                    leaf: None,
                    path: leaf.path.into(),
                    branch: leaf.branch.into(),
                },
            );
        }
        for wt in super::declared_worktrees(manifest)? {
            local.children.insert(
                wt.key(),
                Checkout {
                    tree: wt.tree.into(),
                    leaf: Some(wt.leaf.into()),
                    path: wt.path.into(),
                    branch: wt.branch.into(),
                },
            );
        }
        let settings = self.0.get(root);
        for key in local
            .children
            .keys()
            .chain(settings.into_iter().flat_map(|s| s.keys()))
        {
            if let Some((_, short)) = key.split_once('#') {
                local.names.insert(key.clone(), Some(key.clone()));
                local
                    .names
                    .entry(short.into())
                    .and_modify(|old| {
                        if old.as_ref() != Some(key) {
                            *old = None;
                        }
                    })
                    .or_insert_with(|| Some(key.clone()));
            }
        }
        // Bare Trees take precedence even if a Leaf has the same name.
        for tree in manifest["trees"].as_object().unwrap().keys().chain(
            settings
                .into_iter()
                .flatten()
                .filter(|(_, s)| s.path.is_some() && s.source_tree.is_none())
                .map(|(id, _)| id),
        ) {
            if let Some(alias) = local.names.get_mut(tree) {
                *alias = Some(tree.clone());
            }
        }
        Ok(local)
    }

    pub fn merge(&self, root: &Path, manifest: &mut Value) -> Result<Registrations> {
        let mut local = self.view(root, manifest)?;
        let Some(settings) = self.0.get(root) else {
            return Ok(local);
        };
        for (id, entry) in settings {
            if let Some(path) = &entry.path {
                super::check_path(path)?;
                super::check_location(root, manifest, id, path, true)?;
                ensure!(
                    manifest["trees"].get(id).is_none() && !local.children.contains_key(id),
                    "Tree already exists: {id}"
                );
            }
            if let Some(tree) = &entry.source_tree {
                if let Some(leaf) = &entry.source_leaf {
                    // A canonical parent key sorts before its Worktree keys.
                    let parent = local.leaf(&super::leaf_key(tree, leaf))?;
                    ensure!(
                        entry.worktree_source.as_ref() == Some(&parent.path),
                        "Worktree source mismatch: {id}"
                    );
                } else {
                    ensure!(entry.worktree_source.is_none(), "Unsupported direct Tree worktree {id}; use forest leaf forget {id} --apply to forget it without deleting files");
                }
                let path = entry.path.as_ref().context("Missing checkout path")?;
                let branch = entry
                    .default_branch
                    .as_ref()
                    .context("Missing checkout branch")?;
                super::lock::validate_ref(branch)?;
                local.children.insert(
                    id.clone(),
                    Checkout {
                        tree: tree.clone(),
                        leaf: entry.source_leaf.clone(),
                        path: path.clone(),
                        branch: branch.clone(),
                    },
                );
                continue;
            }
            ensure!(entry.worktree_source.is_none(), "Missing source Leaf: {id}");
            if let Some(path) = &entry.path {
                manifest["trees"][id] = json!({"path":path, "ref":"HEAD"});
                local.trees.insert(id.clone());
            }
            // A removed declaration must not be revived by an old override.
            let Some(tree) = manifest["trees"].get_mut(id) else {
                continue;
            };
            if let Some(repo) = &entry.default_repo {
                tree["defaultRepo"] = json!(repo);
            }
            if let Some(branch) = &entry.default_branch {
                tree["defaultBranch"] = json!(branch);
            }
        }
        super::trees(manifest)?;
        local.check_paths(manifest)?;
        Ok(local)
    }
}

// Serialize updates across Grounds. Stage settings before creating a checkout so
// a failed creation never publishes a registration and unwritable settings fail up front.
pub fn edit<T>(
    apply: bool,
    change: impl FnOnce(&mut Store) -> Result<T>,
    create: impl FnOnce(&T) -> Result<()>,
) -> Result<T> {
    ensure!(
        registry::pinned_file().is_none(),
        "User Tree configuration is disabled for pinned services"
    );
    if !apply {
        let result = change(&mut Store::load()?)?;
        create(&result)?;
        return Ok(result);
    }
    let dir = registry::config_home()
        .context("Set XDG_CONFIG_HOME or HOME")?
        .join("forest");
    ensure!(
        dir.is_absolute(),
        "Expected an absolute user config directory"
    );
    fs::create_dir_all(&dir)?;
    // Wait on the directory, not trees.json: each writer replaces that file.
    // Read only after the previous writer has published its checkout and settings.
    let guard = fs::File::open(&dir)?;
    rustix::io::retry_on_intr(|| flock(&guard, FlockOperation::LockExclusive))
        .context("Cannot lock Forest user settings")?;
    let path = dir.join("trees.json");
    let mut store = read(&path)?;
    let result = change(&mut store)?;
    store.0.retain(|_, entries| !entries.is_empty());
    let mut stage = tempfile::NamedTempFile::new_in(&dir)?;
    serde_json::to_writer_pretty(&mut stage, &store)?;
    stage.write_all(b"\n")?;
    stage.as_file().sync_all()?;
    create(&result)?;
    stage.persist(&path).with_context(|| {
        format!(
            "Could not publish {}. Any created checkout was kept.",
            path.display()
        )
    })?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_checkout_aliases_cannot_overwrite_canonical_settings() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let entry = json!({"sourceTree":"app", "sourceLeaf":"dev", "path":"/work/topic"});
        for old in ["dev#topic", "dev*topic"] {
            let settings = json!({"/work":{old:entry, "app#dev*topic":entry}});
            fs::write(file.path(), settings.to_string())?;
            assert!(read(file.path()).is_err());
        }
        Ok(())
    }

    #[test]
    fn bare_tree_wins_while_duplicate_leaves_require_qualification() -> Result<()> {
        let root = Path::new("/work");
        let mut manifest = json!({"version":1, "ground":"work", "trees":{
            "app":{"path":"/src/app", "leaves":{"app":{"path":"/work/app"}, "dev":{"path":"/work/dev"}}},
            "web":{"path":"/src/web"}
        }});
        let mut store: Store = serde_json::from_value(json!({"/work":{"web#dev":{
            "path":"/work/web-dev", "sourceTree":"web", "defaultBranch":"dev"
        }}}))?;
        let view = store.merge(root, &mut manifest)?;
        assert_eq!(view.resolve("app")?, "app");
        assert_eq!(view.display("app#app"), "app#app");
        assert!(view.resolve("dev").is_err());
        assert_eq!(view.display("web#dev"), "web#dev");
        assert!(store.forget(root, &manifest, "dev", "leaf").is_err());
        store.forget(root, &manifest, "web#dev", "leaf")?;
        assert_eq!(store.merge(root, &mut manifest)?.resolve("dev")?, "app#dev");
        Ok(())
    }

    #[test]
    fn direct_tree_worktrees_can_only_be_forgotten() -> Result<()> {
        let root = Path::new("/work");
        let mut manifest =
            json!({"version":1, "ground":"work", "trees":{"app":{"path":"/work/app"}}});
        let mut store: Store = serde_json::from_value(json!({"/work":{"app#dev":{
            "path":"/work/dev", "sourceTree":"app", "worktreeSource":"/work/app", "defaultBranch":"dev"
        }}}))?;
        assert!(store.merge(root, &mut manifest).is_err());
        assert!(store.forget(root, &manifest, "other#dev", "leaf").is_err());
        store.forget(root, &manifest, "app#dev", "leaf")?;
        assert!(store.merge(root, &mut manifest)?.children.is_empty());
        Ok(())
    }

    #[test]
    fn local_worktree_keeps_its_declared_leaf_and_stays_out_of_tree_pins() -> Result<()> {
        let root = Path::new("/work");
        let mut manifest = json!({"version":1, "ground":"work", "trees":{"app":{
            "path":"/work/app", "leaves":{"dev":{"path":"/work/dev"}}
        }}});
        let store: Store = serde_json::from_value(json!({"/work":{"app#dev*topic":{
            "path":"/work/review", "sourceTree":"app", "sourceLeaf":"dev",
            "worktreeSource":"/work/dev", "defaultBranch":"topic"
        }}}))?;
        let view = store.merge(root, &mut manifest)?;
        assert_eq!(view.resolve("dev*topic")?, "app#dev*topic");
        assert_eq!(super::super::trees(&manifest)?.len(), 1);
        manifest["trees"]["app"]["leaves"]["dev"]["path"] = json!("/work/moved");
        assert!(store.merge(root, &mut manifest).is_err());
        Ok(())
    }
}
