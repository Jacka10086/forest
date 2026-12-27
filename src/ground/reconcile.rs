//! Reconcile stable IDs against the last successfully applied local layout.
use super::{checkout, declared_leaves, declared_worktrees, leaf, name, relocate, tree_path};
use crate::{git::Repository, layout, util::stat, Action, Change, Plan};
use anyhow::{bail, ensure, Context, Result};
use rustix::fs::{flock, FlockOperation};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

type Identity = (u64, u64);

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
struct Location {
    path: String,
    dir: Identity,
    git: Identity,
    // Parent ID: Tree for an independent Leaf, Leaf for a linked Worktree.
    parent: Option<String>,
    source: Option<String>,
    // Section names survive git mv, even when they differ from the Tree ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    module: Option<String>,
    // Worktrees are keyed by tree#leaf*worktree and tracked by Git admin identity.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    worktree: bool,
}

impl Location {
    fn move_worktree(&self, root: &Path, from: &str, to: &str, write: bool) -> Result<()> {
        let source = self
            .source
            .as_deref()
            .context("Missing Leaf ownership record")?;
        relocate::move_worktree(root, source, from, to, self.dir, self.git, write)
    }

    fn remove_worktree(&self, root: &Path, write: bool) -> Result<()> {
        let source = self.source.as_deref().context("Missing worktree source")?;
        let admin = leaf::worktree::removable(root, source, &self.path)
            .with_context(|| format!("Refusing to remove worktree {}", self.path))?;
        ensure!(
            identity(Path::new(&self.path))? == self.dir && identity(&admin)? == self.git,
            "Refusing to remove replaced worktree: {}",
            self.path
        );
        if write {
            leaf::worktree::remove(source, &self.path)?;
        }
        Ok(())
    }
}

type Layout = BTreeMap<String, Location>;
type State = BTreeMap<PathBuf, Layout>;

// Upgrade old ground-wide keys using the recorded parent, never by matching
// paths or new declarations. Otherwise a same-named Leaf can be misidentified
// as removed, or rebound to a different project during the first deployment.
fn scoped_layout(last: Layout) -> Result<(Layout, bool)> {
    let mut migrated = false;
    let mut layout = Layout::new();
    for (id, entry) in &last {
        let mut entry = entry.clone();
        let key = match entry.parent.as_deref() {
            None => id.clone(),
            Some(parent) if !entry.worktree => {
                super::check_id(parent)?;
                let name = id.split_once('#').map_or(id.as_str(), |(_, leaf)| leaf);
                super::check_id(name)?;
                let key = super::leaf_key(parent, name);
                ensure!(id == &key || id == name, "Invalid saved Leaf ID: {id}");
                key
            }
            Some(parent) => {
                let tree = last
                    .get(parent)
                    .filter(|leaf| !leaf.worktree)
                    .and_then(|leaf| leaf.parent.as_deref())
                    .with_context(|| format!("Missing parent Leaf {parent} for Worktree {id}"))?;
                let leaf = parent.split_once('#').map_or(parent, |(_, leaf)| leaf);
                let name = id
                    .strip_prefix(parent)
                    .and_then(|rest| rest.strip_prefix('*').or_else(|| rest.strip_prefix('#')))
                    .with_context(|| format!("Invalid saved Worktree ID: {id}"))?;
                super::check_id(name)?;
                let key = super::worktree_key(tree, leaf, name);
                entry.parent = Some(super::leaf_key(tree, leaf));
                key
            }
        };
        migrated |= &key != id;
        ensure!(
            layout.insert(key, entry).is_none(),
            "Conflicting saved checkout ID: {id}"
        );
    }
    Ok((layout, migrated))
}

fn identity(path: &Path) -> Result<Identity> {
    let m = fs::symlink_metadata(path)?;
    ensure!(m.is_dir(), "Not a directory: {}", path.display());
    Ok((m.dev(), m.ino()))
}

fn state_path(ground: &str) -> Result<PathBuf> {
    let dir = env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|v| PathBuf::from(v).join(".local/state")))
        .context("Set XDG_STATE_HOME or HOME")?;
    ensure!(dir.is_absolute(), "Expected an absolute state directory");
    Ok(dir.join("forest").join(format!("{ground}.json")))
}

struct Move<'a> {
    id: &'a str,
    previous: &'a Location,
    dest: &'a str,
    source: Option<&'a str>,
}

impl Move<'_> {
    fn execute(&self, root: &Path, reverse: bool) -> Result<()> {
        let old = self.previous;
        let (from, to) = if reverse {
            (self.dest, old.path.as_str())
        } else {
            (old.path.as_str(), self.dest)
        };
        if old.worktree {
            return old.move_worktree(root, from, to, true);
        }
        ensure!(
            identity(&Path::new(from).join(".git"))? == old.git,
            "Git directory changed: {from}"
        );
        if from != to {
            relocate::relocate(root, from, to, old.dir)?;
        }
        if let (Some(before), Some(after)) = (old.source.as_deref(), self.source) {
            let (before, after) = if reverse {
                (after, before)
            } else {
                (before, after)
            };
            if let Err(err) = leaf::rebind(root, before, from, after, to) {
                if from != to {
                    relocate::relocate(root, to, from, old.dir)
                        .with_context(|| format!("{err}; cannot restore {from}"))?;
                }
                return Err(err);
            }
        }
        Ok(())
    }
}

struct Target<'a> {
    id: &'a str,
    path: &'a str,
    parent: Option<&'a str>,
    source: Option<&'a str>,
    worktree: bool,
}

impl<'a> Target<'a> {
    fn movement(&self, root: &Path, previous: &'a Layout) -> Result<Option<Move<'a>>> {
        let Some(old) = previous.get(self.id) else {
            return Ok(None);
        };
        ensure!(
            old.module.is_none()
                && old.parent.as_deref() == self.parent
                && old.source.is_some() == self.source.is_some(),
            "Checkout ownership changed for {}",
            self.id
        );
        ensure!(
            old.worktree == self.worktree,
            "Checkout kind changed; migrate {} explicitly",
            self.id
        );
        if old.path == self.path && old.source.as_deref() == self.source {
            return Ok(None);
        }
        if old.worktree {
            ensure!(
                old.source.as_deref() == self.source,
                "Cannot change worktree source for {}",
                self.id
            );
            old.move_worktree(root, &old.path, self.path, false)?;
        } else {
            if old.path != self.path {
                relocate::preflight(root, &old.path, self.path, old.dir)?;
            } else {
                ensure!(
                    relocate::inspect(root, &old.path)? == Some(old.dir),
                    "Checkout changed: {}",
                    old.path
                );
            }
            if let Some(source) = &old.source {
                leaf::verify_move(root, source, &old.path)?;
            }
            ensure!(
                identity(&Path::new(&old.path).join(".git"))? == old.git,
                "Git directory changed: {}",
                old.path
            );
        }
        Ok(Some(Move {
            id: self.id,
            previous: old,
            dest: self.path,
            source: self.source,
        }))
    }

    fn record(&self, root: &Path) -> Result<Location> {
        let path = Path::new(self.path);
        let metadata = match (self.worktree, self.source) {
            (true, Some(source)) => leaf::worktree::deployed_dir(root, source, self.path)?,
            (true, None) => bail!("Missing worktree source: {}", self.id),
            (false, source) => {
                if let Some(source) = source {
                    leaf::verify_move(root, source, self.path)?;
                }
                path.join(".git")
            }
        };
        Ok(Location {
            path: self.path.into(),
            dir: identity(path)?,
            git: identity(&metadata)?,
            parent: self.parent.map(str::to_owned),
            source: self.source.map(str::to_owned),
            module: None,
            worktree: self.worktree,
        })
    }
}

#[derive(Default)]
pub struct ApplyOptions {
    pub write: bool,
    pub plan: bool,
    pub require_clean: bool,
    pub filtered: bool,
}

fn overlaps(a: &str, b: &str) -> bool {
    Path::new(a).starts_with(b) || Path::new(b).starts_with(a)
}

fn trash_path(root: &Path, old: &Location) -> Result<String> {
    let path = Path::new(&old.path);
    let parent = path.parent().context("Missing Leaf parent")?;
    let base = if path.starts_with(root) && fs::metadata(root)?.dev() == old.dir.0 {
        root
    } else {
        parent
    };
    let basename = path
        .file_name()
        .context("Missing Leaf name")?
        .to_string_lossy();
    let basename = if basename.len() > 200 {
        "leaf"
    } else {
        &basename
    };
    Ok(base
        .join(".forest-trash")
        .join(format!("{basename}-{}-{}", old.dir.1, old.git.1))
        .display()
        .to_string())
}

// `leaf apply` handles source and Leaf paths only, never changing a source HEAD.
// A regular plan/apply also checks the selected Trees' revision pins.
pub fn apply(
    root: &Path,
    manifest: &Value,
    selected: Option<&[Repository]>,
    options: ApplyOptions,
) -> Result<Plan> {
    let ApplyOptions {
        write,
        plan,
        require_clean,
        filtered,
    } = options;
    let file = state_path(name(manifest)?)?;
    let dir = file.parent().unwrap();
    let _guard = if write {
        fs::create_dir_all(dir)?;
        let guard = fs::File::open(dir)?;
        // NixOS can start several Ground units for one user at the same time.
        // Wait for the previous writer and only then read the published layout.
        rustix::io::retry_on_intr(|| flock(&guard, FlockOperation::LockExclusive))
            .context("Cannot lock Forest layout state")?;
        Some(guard)
    } else {
        None
    };
    let mut state: State = if let Some(m) = stat(&file)? {
        ensure!(m.is_file(), "Invalid Forest state: {}", file.display());
        serde_json::from_reader(fs::File::open(&file)?)
            .with_context(|| format!("Invalid Forest state: {}", file.display()))?
    } else {
        State::new()
    };
    let (last, migrated) = scoped_layout(state.remove(root).unwrap_or_default())?;
    let mut next = last.clone();
    let mut moves = Vec::new();
    let mut targets = Vec::new();
    let mut creates = Vec::new();
    let mut repos = selected.unwrap_or_default().to_vec();
    let leaves: BTreeMap<_, _> = declared_leaves(manifest)?
        .into_iter()
        .map(|spec| (spec.key(), spec))
        .collect();
    let mut worktrees = BTreeMap::new();
    for spec in declared_worktrees(manifest)? {
        worktrees.insert(spec.key(), spec);
    }
    let trees = manifest["trees"].as_object().context("Missing trees")?;
    let wanted: HashSet<_> = match selected {
        Some(entries) => entries
            .iter()
            .filter(|r| r.kind == "tree")
            .map(|r| r.id.as_str())
            .collect(),
        None => leaves
            .values()
            .map(|l| l.tree)
            .chain(
                trees
                    .iter()
                    .filter(|(_, tree)| super::submodule::declared(tree))
                    .map(|(id, _)| id.as_str()),
            )
            .collect(),
    };
    let project = super::submodule::Project::for_manifest(root, manifest)?;
    let mut module_moves = Vec::new();
    let mut module_sources = BTreeMap::new();
    let policy = manifest["deployment"]["onRemove"]
        .as_str()
        .unwrap_or("remove");
    ensure!(
        matches!(policy, "remove" | "trash" | "retain"),
        "Invalid Leaf removal policy: {policy}"
    );
    let mut removals = Vec::new();
    let mut trash = Vec::new();
    let mut changes = Vec::new();
    for (id, old) in &last {
        let Some(parent) = old.parent.as_deref() else {
            // Trees are user-owned. Removing a declaration never moves its source.
            if !filtered && !trees.contains_key(id) {
                next.remove(id);
            }
            continue;
        };
        let tree = if old.worktree {
            ensure!(
                id.split_once('*').is_some_and(|(leaf, _)| leaf == parent),
                "Old directly linked Leaf {id} needs an explicit migration"
            );
            last.get(parent)
                .and_then(|entry| entry.parent.as_deref())
                .with_context(|| format!("Missing parent Leaf {parent} for Worktree {id}"))?
        } else {
            parent
        };
        if filtered && !wanted.contains(tree) {
            continue;
        }
        if old.worktree {
            if worktrees.contains_key(id) {
                continue;
            }
        } else if leaves.contains_key(id) {
            continue;
        }
        next.remove(id);
        if policy == "retain" {
            changes.push(Change::new(id, &old.path, Action::Retain));
            continue;
        }
        if !relocate::exists(root, &old.path)? {
            // A manually moved checkout is no longer ours. A missing checkout
            // with a live Git registration still holds the branch, however.
            if old.worktree {
                let source = old.source.as_deref().context("Missing Worktree source")?;
                leaf::worktree::check_unregistered(root, source, &old.path)?;
            }
            continue;
        }
        // An independent Leaf owns its Git history. Never treat it as disposable.
        let dest = if !old.worktree || policy == "trash" {
            Some(trash_path(root, old)?)
        } else {
            None
        };
        for path in trees
            .values()
            .flat_map(|tree| [tree["path"].as_str(), tree["defaultRepo"].as_str()])
            .flatten()
            .chain(leaves.values().map(|l| l.path))
            .chain(worktrees.values().map(|wt| wt.path))
        {
            ensure!(
                !overlaps(path, &old.path) && dest.as_ref().is_none_or(|to| !overlaps(path, to)),
                "Removed Leaf conflicts with an active checkout: {path}"
            );
        }
        if let Some(dest) = dest {
            ensure!(
                !Path::new(&old.path).starts_with(root.join(".forest-trash")),
                "Leaf is already in the recovery area: {}",
                old.path
            );
            if old.worktree {
                old.move_worktree(root, &old.path, &dest, false)?;
            } else {
                let source = old.source.as_deref().context("Missing Leaf source")?;
                leaf::verify_move(root, source, &old.path)?;
                ensure!(
                    identity(&Path::new(&old.path).join(".git"))? == old.git,
                    "Replaced Leaf: {}",
                    old.path
                );
                relocate::preflight(root, &old.path, &dest, old.dir).with_context(|| {
                    format!("Cannot withdraw Leaf {id}; undeclare and release its Worktrees first")
                })?;
            }
            changes.push(Change::new(
                id,
                &old.path,
                Action::Trash {
                    tree: tree.into(),
                    from: old.path.as_str().into(),
                    to: dest.as_str().into(),
                },
            ));
            trash.push((id, old, dest));
        } else {
            old.remove_worktree(root, false)?;
            let (_, leaf) = parent.split_once('#').context("Missing parent Leaf ID")?;
            changes.push(Change::new(
                id,
                &old.path,
                Action::Remove {
                    tree: tree.into(),
                    leaf: leaf.into(),
                },
            ));
            removals.push(old);
        }
    }
    for (id, tree) in trees.iter().filter(|(id, _)| wanted.contains(id.as_str())) {
        let path = tree_path(id, tree)?;
        if super::submodule::declared(tree) {
            let project = project.as_ref().context("Missing superproject")?;
            let old = last.get(id);
            ensure!(
                old.is_none_or(|o| o.module.is_some() && o.parent.is_none()),
                "Checkout ownership changed for {id}"
            );
            let from = project.current(root, id, path, old.and_then(|o| o.module.as_deref()))?;
            let (section, pin) = project.lookup(root, &from)?;
            let Some(admin) = project.checkout(root, &from, Some(pin))? else {
                ensure!(from == path && selected.is_none() && !leaves.values().any(|l| l.tree == id),
                    "Uninitialized submodule: {from}; run git submodule update --init in its superproject");
                continue;
            };
            let location = Location {
                path: path.into(),
                dir: identity(Path::new(&from))?,
                git: identity(&admin)?,
                module: Some(section.into()),
                parent: None,
                source: None,
                worktree: false,
            };
            if from != path {
                ensure!(
                    old.is_none_or(|o| o.path == from
                        && o.dir == location.dir
                        && o.git == location.git),
                    "Replaced or moved submodule: {from}"
                );
                ensure!(
                    !trees
                        .iter()
                        .any(|(other, tree)| other != id && tree["path"] == from),
                    "Submodule source already declared: {from}"
                );
                module_moves.push(layout::Move {
                    from: super::submodule::relative(root, &from)?.into(),
                    to: super::submodule::relative(root, path)?.into(),
                });
                changes.push(Change::new(
                    id,
                    path,
                    Action::Move {
                        from: from.as_str().into(),
                        to: path.into(),
                        kind: Some("submodule".into()),
                        commit: Some(pin.into()),
                    },
                ));
            }
            if let Some(repo) = repos.iter_mut().find(|r| r.id == *id) {
                repo.initialized = true;
                repo.pinned = Some(pin.into());
                repo.path.clone_from(&from);
            }
            next.insert(id.clone(), location);
            module_sources.insert(id.as_str(), (from, pin));
            continue;
        }
        let target = Target {
            id,
            path,
            parent: None,
            source: None,
            worktree: false,
        };
        if let Some(movement) = target.movement(root, &last)? {
            if let Some(repo) = repos.iter_mut().find(|repo| repo.id == *id) {
                repo.path.clone_from(&movement.previous.path);
                repo.initialized = true;
            }
            moves.push(movement);
        }
        targets.push(target);
    }
    let mut versions = crate::version::Plan::default();
    if plan {
        for repo in repos
            .iter()
            .filter(|repo| repo.kind == "tree" && repo.initialized)
        {
            versions.inspect(&repo.id, &repo.path, &trees[&repo.id])?;
        }
    }
    let mut linked = Vec::new();
    for (key, spec) in leaves.iter().filter(|(_, l)| wanted.contains(l.tree)) {
        let tree = &trees[spec.tree];
        let source = tree["defaultRepo"]
            .as_str()
            .unwrap_or(tree_path(spec.tree, tree)?);
        let module = module_sources.get(spec.tree);
        let pin = module
            .map(|(_, pin)| *pin)
            .or_else(|| tree["commit"].as_str())
            .with_context(|| format!("Missing or stale pin for {}", spec.tree))?;
        let target = Target {
            id: key,
            path: spec.path,
            parent: Some(spec.tree),
            source: Some(source),
            worktree: false,
        };
        let current = if let Some(movement) = target.movement(root, &last)? {
            let path = movement.previous.path.as_str();
            moves.push(movement);
            Some(path)
        } else if stat(Path::new(spec.path))?.is_some() {
            let record = target.record(root)?;
            ensure!(
                last.get(key).is_none_or(|old| *old == record),
                "Leaf changed: {}",
                spec.path
            );
            Some(spec.path)
        } else {
            leaf::preflight_new(root, spec.path, spec.branch)?;
            let current = moves
                .iter()
                .find(|m| m.previous.parent.is_none() && m.dest == source)
                .map_or(source, |m| m.previous.path.as_str());
            leaf::check_pin(root, module.map_or(current, |(from, _)| from.as_str()), pin)?;
            creates.push((key, spec, source, pin));
            None
        };
        if let (true, Some(path)) = (plan, current) {
            versions.inspect(key, path, &tree["leaves"][spec.id])?;
        }
        targets.push(target);
        for (id, wt) in worktrees
            .iter()
            .filter(|(_, wt)| wt.tree == spec.tree && wt.leaf == spec.id)
        {
            let target = Target {
                id,
                path: wt.path,
                parent: Some(key),
                source: Some(spec.path),
                worktree: true,
            };
            if let Some(movement) = target.movement(root, &last)? {
                moves.push(movement);
            } else if stat(Path::new(wt.path))?.is_some() {
                let record = target.record(root)?;
                ensure!(
                    last.get(id).is_none_or(|old| *old == record),
                    "Worktree changed: {}",
                    wt.path
                );
            } else {
                // An existing branch keeps its tip. Seed a new branch from the Leaf's
                // HEAD, or from the same pin as the Leaf when both are new.
                let start = if let Some(current) = current {
                    let start = match leaf::worktree::branch_tip(current, wt.branch)? {
                        Some(tip) => tip,
                        None => leaf::source_commit(root, current, "HEAD")?,
                    };
                    leaf::worktree::create(root, current, None, wt.path, wt.branch, &start, false)?;
                    start
                } else {
                    leaf::preflight_new(root, wt.path, wt.branch)?;
                    pin.to_owned()
                };
                linked.push((id, wt, spec.path, start));
            }
            targets.push(target);
        }
    }
    changes.extend(moves.iter().map(|m| {
        let from = PathBuf::from(&m.previous.path);
        let to = PathBuf::from(m.dest);
        let action = if m.previous.path == m.dest {
            Action::Rebind { from, to }
        } else {
            Action::Move {
                from,
                to,
                kind: None,
                commit: None,
            }
        };
        Change::new(m.id, m.dest, action)
    }));
    if selected.is_some() {
        changes.extend(checkout::apply(
            root,
            manifest,
            &repos,
            false,
            require_clean,
        )?);
    }
    for (key, spec, _, pin) in &creates {
        changes.push(Change::new(
            key,
            spec.path,
            Action::Create {
                kind: "independent".into(),
                tree: spec.tree.into(),
                leaf: None,
                branch: spec.branch.into(),
                commit: (*pin).into(),
            },
        ));
    }
    for (id, wt, _, pin) in &linked {
        changes.push(Change::new(
            id,
            wt.path,
            Action::Create {
                kind: "worktree".into(),
                tree: wt.tree.into(),
                leaf: Some(wt.leaf.into()),
                branch: wt.branch.into(),
                commit: pin.clone(),
            },
        ));
    }
    changes.extend(versions.changes);
    layout::with_moves(root, &module_moves, write, require_clean, || {
        for (id, (from, pin)) in &module_sources {
            let dest = &next[*id];
            if from != &dest.path {
                let admin = super::submodule::checkout(root, &dest.path, Some(pin))?
                    .context("Missing moved submodule")?;
                ensure!(
                    identity(&admin)? == dest.git && identity(Path::new(&dest.path))? == dest.dir,
                    "Moved submodule changed: {}",
                    dest.path
                );
            }
        }
        let mut stage = tempfile::NamedTempFile::new_in(dir)?;
        let mut operations: Vec<_> = trash
            .iter()
            .map(|(id, old, dest)| Move {
                id,
                previous: old,
                dest,
                source: None,
            })
            .collect();
        operations.extend(moves);
        let mut completed = 0;
        let result = (|| -> Result<()> {
            for movement in &operations {
                movement.execute(root, false)?;
                completed += 1;
            }
            for (_, spec, source, pin) in creates {
                leaf::provision(root, source, spec.path, spec.branch, pin, true)?;
            }
            for (_, wt, source, pin) in linked {
                leaf::worktree::create(root, source, None, wt.path, wt.branch, &pin, true)?;
            }
            if let Some(entries) = selected {
                for (repo, target) in repos.iter_mut().zip(entries) {
                    repo.path.clone_from(&target.path);
                }
                checkout::apply(root, manifest, &repos, true, require_clean)?;
            }
            for target in targets {
                next.insert(target.id.into(), target.record(root)?);
            }
            if migrated || next != last {
                state.insert(root.to_owned(), next);
                serde_json::to_writer_pretty(&mut stage, &state)?;
                stage.write_all(b"\n")?;
                stage.as_file().sync_all()?;
                // Do not forget a checkout until Git has released it. A failed
                // batch can retry: already removed paths are absent on the next run.
                for old in removals {
                    old.remove_worktree(root, true)?;
                }
                stage.persist(&file)?;
            }
            Ok(())
        })();
        if let Err(err) = result {
            for movement in operations[..completed].iter().rev() {
                if let Err(rollback) = movement.execute(root, true) {
                    bail!("{err:#}; rollback failed for {}: {rollback:#}", movement.id);
                }
            }
            return Err(err);
        }
        Ok(())
    })?;
    Ok(Plan { changes })
}
