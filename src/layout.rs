use crate::git::{discover, git, gitlinks, status, submodule_config, Repository, SubmoduleConfig};
use crate::util::{stat, valid_path};
use anyhow::{bail, ensure, Result};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Serialize)]
pub struct Move {
    pub from: String,
    pub to: String,
}

fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(move |(index, _)| &path[..index])
}

pub fn plan(repositories: &[Repository]) -> Vec<Move> {
    let mut moves: Vec<_> = repositories
        .iter()
        .filter(|repo| repo.kind != "tree" && repo.path != repo.id)
        .map(|repo| Move {
            from: repo.path.clone(),
            to: repo.id.clone(),
        })
        .collect();
    // Vacate names such as cordis/ before placing siblings inside the new group.
    let groups: HashSet<_> = moves
        .iter()
        .flat_map(|m| parents(&m.to))
        .map(str::to_owned)
        .collect();
    moves.sort_by_key(|m| !groups.contains(&m.from));
    moves
}

fn writable_project(root: &Path) -> Result<SubmoduleConfig> {
    let project = submodule_config(root)?;
    let parent = &project.parent;
    ensure!(
        git(parent, &["diff", "--name-only", "--", ".gitmodules"])?.is_empty(),
        "Unstaged changes in .gitmodules"
    );
    ensure!(
        git(parent, &["ls-files", "-u", "--", ".gitmodules"])?.is_empty(),
        "Unmerged .gitmodules"
    );
    if stat(&parent.join(".gitmodules"))?.is_some() {
        ensure!(
            !git(parent, &["ls-files", "--", ".gitmodules"])?.is_empty(),
            "Untracked .gitmodules"
        );
    }
    Ok(project)
}

fn check_destination(
    root: &Path,
    to: &str,
    occupied: &HashSet<&str>,
    moving: &HashSet<&str>,
) -> Result<()> {
    ensure!(valid_path(to), "Invalid relative path: {to}");
    for relative in parents(to).chain(std::iter::once(to)) {
        if relative != to && moving.contains(relative) {
            return Ok(());
        }
        ensure!(
            !occupied.contains(relative),
            "Submodule in destination: {relative}"
        );
        let path = root.join(relative);
        if let Some(entry) = stat(&path)? {
            ensure!(
                relative != to && entry.is_dir() && stat(&path.join(".git"))?.is_none(),
                "Destination occupied: {relative}"
            );
        }
    }
    ensure!(
        git(root, &["--literal-pathspecs", "ls-files", "--", to])?.is_empty(),
        "Destination tracked: {to}"
    );
    Ok(())
}

enum Undo {
    Rename { from: String, to: String },
    RemoveDir(PathBuf),
}

impl Undo {
    fn revert(self, root: &Path) -> Result<()> {
        match self {
            Self::Rename { from, to } => {
                ensure!(
                    stat(&root.join(&to))?.is_none(),
                    "Rollback destination occupied: {to}"
                );
                git(root, &["mv", "--", &from, &to])?;
            }
            Self::RemoveDir(path) => {
                // A later operation may have populated a shared parent. Never
                // delete its contents or let it block unrelated inverse moves.
                if let Err(err) = fs::remove_dir(path) {
                    if err.kind() != std::io::ErrorKind::DirectoryNotEmpty {
                        return Err(err.into());
                    }
                }
            }
        }
        Ok(())
    }
}

fn rename(root: &Path, from: &str, to: &str, undo: &mut Vec<Undo>) -> Result<()> {
    ensure!(
        stat(&root.join(to))?.is_none(),
        "Destination occupied: {to}"
    );
    git(root, &["mv", "--", from, to])?;
    undo.push(Undo::Rename {
        from: to.into(),
        to: from.into(),
    });
    Ok(())
}

fn stage_moves(root: &Path, moves: &[Move], undo: &mut Vec<Undo>) -> Result<()> {
    let groups: HashSet<_> = moves.iter().flat_map(|m| parents(&m.to)).collect();
    let mut staged = HashMap::new();
    for movement in moves {
        let from = movement.from.as_str();
        if groups.contains(from) {
            // Reserve a fresh name in the same worktree, then let git mv create it.
            let slot = tempfile::Builder::new()
                .prefix(".forest-")
                .tempdir_in(root)?;
            let temporary = slot
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            slot.close()?;
            rename(root, from, &temporary, undo)?;
            staged.insert(from, temporary);
        }
    }
    for Move { from, to } in moves {
        for relative in parents(to) {
            let path = root.join(relative);
            if let Some(entry) = stat(&path)? {
                ensure!(
                    entry.is_dir() && stat(&path.join(".git"))?.is_none(),
                    "Destination occupied: {}",
                    path.display()
                );
            } else {
                fs::create_dir(&path)?;
                undo.push(Undo::RemoveDir(path));
            }
        }
        rename(root, staged.get(from.as_str()).unwrap_or(from), to, undo)?;
    }
    Ok(())
}

pub fn move_all(root: &Path, moves: &[Move], apply: bool) -> Result<()> {
    with_moves(root, moves, apply, true, || Ok(()))
}

// Keep the inverse Git operations alive until the caller has published the
// dependent Leaf bindings and the new layout, not just until git mv succeeds.
pub(crate) fn with_moves(
    root: &Path,
    moves: &[Move],
    apply: bool,
    require_clean: bool,
    finish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if moves.is_empty() {
        return if apply { finish() } else { Ok(()) };
    }
    let sources: HashMap<_, _> = discover(root, true)?
        .into_iter()
        .map(|repo| (repo.path.clone(), repo))
        .collect();
    for Move { from, to } in moves {
        ensure!(
            valid_path(from) && valid_path(to) && from != to,
            "Expected two different relative checkout paths"
        );
        let Some(source) = sources.get(from).filter(|source| source.initialized) else {
            bail!("Not an initialized submodule: {from}");
        };
        let current = status(root, source)?;
        ensure!(
            current.commit == source.pinned && (!require_clean || current.state == "clean"),
            "Refusing to move dirty or unpinned checkout: {from}"
        );
    }
    let config = writable_project(root)?.config;
    let occupied = sources
        .keys()
        .chain(config.keys())
        .map(String::as_str)
        .collect();
    let moving = moves.iter().map(|m| m.from.as_str()).collect();
    for Move { from, to } in moves {
        ensure!(
            config.get(from).is_some_and(|names| names.len() == 1),
            "Missing or ambiguous .gitmodules entry: {from}"
        );
        check_destination(root, to, &occupied, &moving)?;
    }
    if !apply {
        return Ok(());
    }

    // Keep every inverse operation until gitlinks, section names and checkout commits agree.
    let mut undo = Vec::new();
    let result = (|| -> Result<()> {
        stage_moves(root, moves, &mut undo)?;
        let pins = gitlinks(root, true)?;
        let after = submodule_config(root)?;
        for Move { from, to } in moves {
            let pin = sources[from].pinned.as_ref();
            ensure!(
                pins.get(to) == pin
                    && after.config.get(to) == config.get(from)
                    && Some(git(&root.join(to), &["rev-parse", "HEAD"])?.trim())
                        == pin.map(String::as_str),
                "Verification failed: {to}"
            );
        }
        finish()
    })();
    if let Err(error) = result {
        for step in undo.into_iter().rev() {
            if let Err(rollback) = step.revert(root) {
                bail!("{error}\nRollback interrupted: {rollback}. Inspect git status before retrying.");
            }
        }
        return Err(error);
    }
    Ok(())
}
