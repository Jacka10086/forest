use crate::{ground, registry, workspace, Plan, Result};
use anyhow::{ensure, Context};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// A declared workspace, identified by its canonical root and Ground name.
///
/// Each operation reads the current declaration and lock again. User-only
/// registrations and legacy discovery layouts are not part of this API.
#[derive(Clone, Debug)]
pub struct Ground {
    root: PathBuf,
    name: String,
}

impl Ground {
    /// Open an existing Ground directory without modifying it. Relative paths
    /// resolve against the process working directory, not the alias registry.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let root = workspace::root(Some(path.to_str().context("Non-UTF8 Ground path")?))?;
        if !registry::is_managed(&root)? {
            ground::check_root(&root)?;
        }
        // Do not bind Gitlinks at their destination before planning a move.
        let manifest = workspace::load_layout(&root, None)?;
        let name = ground::name(&manifest)
            .context("Expected a Forest Ground")?
            .to_owned();
        Ok(Self { root, name })
    }

    /// Open a registered alias such as `work`, equivalent to `forest -G work`.
    pub fn from_alias(alias: &str) -> Result<Self> {
        ensure!(
            registry::valid_alias(alias),
            "Invalid Ground alias: {alias}"
        );
        Self::open(workspace::root(Some(&format!("@{alias}")))?)
    }

    /// Canonical directory containing the workspace.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Name from the declaration, which can differ from the registry alias.
    pub fn name(&self) -> &str {
        &self.name
    }

    fn check_name(&self, manifest: &serde_json::Value) -> Result<()> {
        ensure!(
            ground::name(manifest)? == self.name,
            "Ground identity changed; reopen {}",
            self.root.display()
        );
        Ok(())
    }

    /// Read the declared Trees with their independent Leaves, linked Worktrees
    /// and current pins. Submodule pins come from the containing Git index.
    pub fn trees(&self) -> Result<Vec<Tree>> {
        let manifest = workspace::load(&self.root, None)?;
        self.check_name(&manifest)?;
        declared_projects(&manifest)
    }

    /// Preview declared changes, including version differences, without writing.
    pub fn plan(&self) -> Result<Plan> {
        self.reconcile(false)
    }

    /// Revalidate and apply the current layout and pins. This may stage Gitlink
    /// moves, create checkouts or withdraw managed checkouts per `onRemove`.
    /// It does not commit, push, or edit project version files.
    pub fn apply(&self) -> Result<Plan> {
        self.reconcile(true)
    }

    fn reconcile(&self, write: bool) -> Result<Plan> {
        let (manifest, repos) =
            workspace::select(&self.root, None, &[], workspace::Scope::Reconcile)?;
        self.check_name(&manifest)?;
        ground::apply(
            &self.root,
            &manifest,
            Some(&repos),
            ground::ApplyOptions {
                write,
                plan: !write,
                ..Default::default()
            },
        )
    }
}

fn declared_projects(manifest: &serde_json::Value) -> Result<Vec<Tree>> {
    let mut trees = Vec::new();
    for (id, spec) in ground::trees(manifest)? {
        let mut tree = Tree {
            path: spec["path"].as_str().context("Missing Tree path")?.into(),
            backend: if ground::submodule::declared(&spec) {
                Backend::Submodule
            } else {
                Backend::Standalone
            },
            commit: spec["commit"].as_str().map(str::to_owned),
            metadata: RepositoryMetadata::deserialize(&spec)?,
            leaves: Vec::new(),
            id,
        };
        for (id, leaf) in spec["leaves"].as_object().into_iter().flatten() {
            let mut worktrees = Vec::new();
            for (id, wt) in leaf["worktrees"].as_object().into_iter().flatten() {
                worktrees.push(Worktree {
                    id: id.clone(),
                    path: wt["path"].as_str().context("Missing Worktree path")?.into(),
                    branch: wt["branch"].as_str().unwrap_or(id).into(),
                });
            }
            tree.leaves.push(Leaf {
                id: id.clone(),
                path: leaf["path"].as_str().context("Missing Leaf path")?.into(),
                branch: leaf["branch"].as_str().unwrap_or(id).into(),
                metadata: RepositoryMetadata::deserialize(leaf)?,
                worktrees,
            });
        }
        trees.push(tree);
    }
    Ok(trees)
}

/// How Forest obtains a Tree's revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// A standalone Git repository with an optional Nix or lock file pin.
    Standalone,
    /// A Git submodule pinned by the superproject's index.
    Submodule,
}

/// Labels from the declaration, not a live query of a remote host.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct RepositoryMetadata {
    /// Desired project version, independent from Git pins.
    pub version: Option<String>,
    /// Declared `public` or `private` visibility.
    pub visibility: Option<String>,
    /// Declared `local` or `remote` location.
    pub location: Option<String>,
    /// Declared Git URL, only present for `remote` repositories.
    pub remote_url: Option<String>,
}

/// A project in a Ground. Paths are absolute and do not imply filesystem nesting.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Tree {
    /// Tree ID within the Ground.
    pub id: String,
    /// Declared root checkout.
    pub path: PathBuf,
    /// Source of the pin.
    pub backend: Backend,
    /// Pinned commit, not necessarily the checkout's current HEAD.
    pub commit: Option<String>,
    /// Project labels.
    pub metadata: RepositoryMetadata,
    /// Independent repositories declared for this project.
    pub leaves: Vec<Leaf>,
}

/// An independent Git repository initialized from a Tree.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Leaf {
    /// Leaf ID within its Tree.
    pub id: String,
    /// Absolute checkout path.
    pub path: PathBuf,
    /// Initial branch, not a live HEAD query.
    pub branch: String,
    /// Leaf-specific labels, never inherited from the Tree.
    pub metadata: RepositoryMetadata,
    /// Linked checkouts sharing this repository's Git data.
    pub worktrees: Vec<Worktree>,
}

/// A linked checkout of a Leaf's branch.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Worktree {
    /// Worktree ID within its Leaf.
    pub id: String,
    /// Absolute checkout path.
    pub path: PathBuf,
    /// Declared branch.
    pub branch: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn declared_tree_preserves_scoped_ids_and_repository_metadata() -> Result<()> {
        let manifest = json!({"version":1,"ground":"example","trees":{"app":{
            "path":"/repo/main","type":"submodule","commit":"f".repeat(40),
            "location":"remote","remoteUrl":"git@example.org:org/repo.git","visibility":"private",
            "leaves":{"dev":{"path":"/repo/dev","version":"2.0.0-dev.1",
                "worktrees":{"login":{"path":"/repo/login","branch":"feat/login"}}}}
        }}});
        let projects = declared_projects(&manifest)?;
        let tree = &projects[0];
        assert_eq!(tree.id, "app");
        assert_eq!(tree.backend, Backend::Submodule);
        assert_eq!(tree.commit, Some("f".repeat(40)));
        assert_eq!(
            tree.metadata.remote_url.as_deref(),
            Some("git@example.org:org/repo.git")
        );
        let dev = &tree.leaves[0];
        assert_eq!(dev.branch, "dev");
        assert_eq!(dev.metadata.version.as_deref(), Some("2.0.0-dev.1"));
        assert_eq!(dev.metadata.remote_url, None);
        assert_eq!(dev.worktrees[0].branch, "feat/login");
        Ok(())
    }

    #[test]
    fn refuses_to_apply_if_the_ground_name_changes() {
        let ground = Ground {
            root: "/work".into(),
            name: "original".into(),
        };
        assert!(ground.check_name(&json!({"ground":"other"})).is_err());
        assert!(ground.check_name(&json!({})).is_err());
    }
}
