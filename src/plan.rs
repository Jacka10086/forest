use serde::Serialize;
use std::path::PathBuf;

/// An ordered preview or the changes reported by a successful apply.
///
/// This is a report, not an executable transaction. [`Ground::apply`](crate::Ground::apply)
/// reads the current declaration and checks the Git state again.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Plan {
    /// In the same order as `forest plan --json`.
    pub changes: Vec<Change>,
}

impl Plan {
    /// Whether there are no changes to report.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// An operation on a checkout. IDs are local to the Ground, e.g. `app#dev*login`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Change {
    /// Tree, Leaf or Worktree ID.
    pub id: String,
    /// Absolute checkout path (the destination for moves).
    pub path: PathBuf,
    /// Operation and its action-specific details.
    #[serde(flatten)]
    pub action: Action,
}

impl Change {
    pub(crate) fn new(id: &str, path: &str, action: Action) -> Self {
        Self {
            id: id.into(),
            path: path.into(),
            action,
        }
    }
}

/// What Forest would do, or has done, to a checkout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "lowercase")]
#[non_exhaustive]
pub enum Action {
    /// Provision an independent Leaf or a linked Worktree.
    Create {
        /// `independent` for a Leaf or `worktree` for a linked checkout.
        #[serde(rename = "type")]
        kind: String,
        /// Owning Tree.
        tree: String,
        /// Owning Leaf, only for a Worktree.
        #[serde(skip_serializing_if = "Option::is_none")]
        leaf: Option<String>,
        /// Branch to create or attach.
        branch: String,
        /// Starting Git commit.
        commit: String,
    },
    /// Relocate a checkout without resetting its contents.
    Move {
        /// Previous checkout path.
        from: PathBuf,
        /// New checkout path.
        to: PathBuf,
        /// `submodule` for moves staged by Git.
        #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        /// Gitlink pin for a submodule move.
        #[serde(skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
    },
    /// Refresh the source binding of a stationary checkout.
    Rebind {
        /// Original checkout path.
        from: PathBuf,
        /// Same path, with a new source binding.
        to: PathBuf,
    },
    /// Fast-forward a detached checkout to its declared pin.
    Update {
        /// Old commit.
        from: String,
        /// New commit.
        to: String,
    },
    /// Move a withdrawn checkout into the recovery area.
    Trash {
        /// Owning Tree.
        tree: String,
        /// Previous path.
        from: PathBuf,
        /// Recovery path.
        to: PathBuf,
    },
    /// Release a clean linked Worktree, keeping the branch.
    Remove {
        /// Owning Tree.
        tree: String,
        /// Owning Leaf.
        leaf: String,
    },
    /// Stop managing a checkout while leaving it in place.
    Retain,
    /// A version mismatch. Ordinary apply never edits project versions.
    Version {
        /// Current version.
        from: String,
        /// Declared version.
        to: String,
        /// Files relative to the checkout that need updating.
        files: Vec<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plan_serializes_as_the_cli_change_array() {
        let plan = Plan {
            changes: vec![
                Change::new(
                    "app#dev",
                    "/work/repo",
                    Action::Create {
                        kind: "independent".into(),
                        tree: "app".into(),
                        leaf: None,
                        branch: "main".into(),
                        commit: "a".repeat(40),
                    },
                ),
                Change::new(
                    "app",
                    "/work/root",
                    Action::Version {
                        from: "1.0.0".into(),
                        to: "1.1.0".into(),
                        files: vec!["Cargo.toml".into()],
                    },
                ),
            ],
        };
        assert_eq!(
            serde_json::to_value(&plan).unwrap(),
            json!([
                {"id":"app#dev","path":"/work/repo","action":"create","type":"independent","tree":"app","branch":"main","commit":"a".repeat(40)},
                {"id":"app","path":"/work/root","action":"version","from":"1.0.0","to":"1.1.0","files":["Cargo.toml"]}
            ])
        );
        assert!(!plan.is_empty());
    }
}
