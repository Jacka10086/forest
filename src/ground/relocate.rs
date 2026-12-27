//! Move a checkout as one directory entry. Never stage, copy or clean its contents.

use super::{check_path, leaf::worktree};
use crate::{git::git_isolated as git, util::stat};
use anyhow::{ensure, Context, Result};
use rustix::fs::{
    fstat, mkdirat, open, openat, renameat_with, statat, AtFlags, Dir, Mode, OFlags, RenameFlags,
};
use rustix::{fd::OwnedFd, io::Errno};
use std::{
    fs,
    io::Write,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::Path,
};

const DIR: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::RDONLY);

struct Slot<'a> {
    parent: OwnedFd,
    // A slash means the first component is a missing parent, not the basename.
    remaining: &'a str,
}

fn absent(parent: &OwnedFd, name: &str) -> Result<bool> {
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(true),
        Ok(_) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// Apply the destination policy to both ends so the reverse move is safe too.
fn locate<'a>(root: &Path, path: &'a str) -> Result<Slot<'a>> {
    check_path(path)?;
    let target = Path::new(path);
    ensure!(
        !root.starts_with(target),
        "Checkout overlaps Ground: {path}"
    );
    ensure!(
        !target.starts_with(root.join("trees")) && !target.starts_with(root.join("modules")),
        "Reserved Ground module directory: {path}"
    );
    let inside = target.starts_with(root);
    let mut parent = open("/", DIR, Mode::empty())?;
    let mut remaining = &path[1..];
    loop {
        let dir = Path::new(&path[..path.len() - remaining.len()]);
        ensure!(
            (inside && root.starts_with(dir)) || absent(&parent, ".git")?,
            "Nested Git parent: {path}"
        );
        let Some((name, rest)) = remaining.split_once('/') else {
            break;
        };
        parent = match openat(&parent, name, DIR, Mode::empty()) {
            Err(Errno::NOENT) => break,
            result => result.with_context(|| format!("Unsafe checkout parent: {path}"))?,
        };
        remaining = rest;
    }
    Ok(Slot { parent, remaining })
}

fn checkout(slot: &Slot<'_>, path: &str, moving: bool) -> Result<Option<(u64, u64)>> {
    if slot.remaining.contains('/') {
        return Ok(None);
    }
    let dir = match openat(&slot.parent, slot.remaining, DIR, Mode::empty()) {
        Err(Errno::NOENT) => return Ok(None),
        result => result.with_context(|| format!("Unsafe checkout: {path}"))?,
    };
    let metadata = openat(&dir, ".git", DIR, Mode::empty())
        .with_context(|| format!("Checkout needs its own .git directory: {path}"))?;
    ensure!(
        absent(&metadata, "commondir")?,
        "Shared Git directory: {path}"
    );
    openat(&metadata, "objects", DIR, Mode::empty())?;
    // Rebinding a stationary Leaf only updates its source marker. Git links
    // break only when the repository holding their admin directory moves.
    if moving && !absent(&metadata, "worktrees")? {
        let entries = Dir::new(openat(&metadata, "worktrees", DIR, Mode::empty())?)?;
        for entry in entries {
            ensure!(
                matches!(entry?.file_name().to_bytes(), b"." | b".."),
                "Checkout has registered worktrees: {path}"
            );
        }
    }
    // Start Git in the pinned directory, not through a second path traversal.
    let cwd = format!("/proc/self/fd/{}", dir.as_raw_fd());
    let cwd = Path::new(&cwd);
    ensure!(
        git(cwd, &["rev-parse", "--show-toplevel", "--absolute-git-dir"])?
            == format!("{path}\n{path}/.git\n"),
        "Invalid checkout: {path}"
    );
    ensure!(
        !git(cwd, &["config", "--list", "--name-only", "--null"])?
            .split('\0')
            .any(|key| key.eq_ignore_ascii_case("core.worktree")),
        "Checkout has core.worktree set: {path}"
    );
    let info = fstat(dir)?;
    Ok(Some((info.st_dev, info.st_ino)))
}

pub(super) fn inspect(root: &Path, path: &str) -> Result<Option<(u64, u64)>> {
    checkout(&locate(root, path)?, path, false)
}

pub(super) fn exists(root: &Path, path: &str) -> Result<bool> {
    let slot = locate(root, path)?;
    Ok(!slot.remaining.contains('/') && !absent(&slot.parent, slot.remaining)?)
}

fn prepare<'a>(
    root: &Path,
    from: &'a str,
    to: &'a str,
    expected: (u64, u64),
    linked: bool,
) -> Result<(Slot<'a>, Slot<'a>)> {
    ensure!(
        !Path::new(from).starts_with(to) && !Path::new(to).starts_with(from),
        "Overlapping checkout paths: {from} and {to}"
    );
    let src = locate(root, from)?;
    if linked {
        // Only the worktree move path can accept a gitfile. Its caller verifies
        // the Forest binding and Git's per-worktree administration directory.
        check_slot(&src, expected).with_context(|| format!("Worktree changed: {from}"))?;
    } else {
        ensure!(
            checkout(&src, from, true)? == Some(expected),
            "Checkout changed: {from}"
        );
    }
    let dst = locate(root, to)?;
    ensure!(
        dst.remaining.contains('/') || absent(&dst.parent, dst.remaining)?,
        "Destination already exists: {to}"
    );
    ensure!(
        fstat(&src.parent)?.st_dev == expected.0 && fstat(&dst.parent)?.st_dev == expected.0,
        "Cannot relocate across filesystems: {from} -> {to}"
    );
    Ok((src, dst))
}

pub(super) fn preflight(root: &Path, from: &str, to: &str, expected: (u64, u64)) -> Result<()> {
    prepare(root, from, to, expected, false).map(|_| ())
}

fn prepare_destination<'a>(
    root: &Path,
    from: &'a str,
    to: &'a str,
    expected: (u64, u64),
    linked: bool,
) -> Result<(Slot<'a>, Slot<'a>)> {
    let (src, mut dst) = prepare(root, from, to, expected, linked)?;
    while let Some((name, rest)) = dst.remaining.split_once('/') {
        let mode = if name == ".forest-trash" {
            0o700
        } else {
            0o777
        };
        mkdirat(&dst.parent, name, Mode::from_raw_mode(mode))?;
        dst.parent = openat(&dst.parent, name, DIR, Mode::empty())?;
        ensure!(
            fstat(&dst.parent)?.st_dev == expected.0 && absent(&dst.parent, ".git")?,
            "Unsafe destination parent: {to}"
        );
        dst.remaining = rest;
    }
    Ok((src, dst))
}

fn check_slot(src: &Slot<'_>, expected: (u64, u64)) -> Result<()> {
    ensure!(!src.remaining.contains('/'), "Missing checkout parent");
    let info = statat(&src.parent, src.remaining, AtFlags::SYMLINK_NOFOLLOW)?;
    ensure!(
        (info.st_dev, info.st_ino) == expected,
        "Checkout changed during move"
    );
    Ok(())
}

fn transfer(src: &Slot<'_>, dst: &Slot<'_>, expected: (u64, u64)) -> Result<()> {
    check_slot(src, expected)?;
    renameat_with(
        &src.parent,
        src.remaining,
        &dst.parent,
        dst.remaining,
        RenameFlags::NOREPLACE,
    )?;
    Ok(())
}

fn backlink(admin: &Path, dest: &str) -> Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new_in(admin)?;
    writeln!(file, "{dest}/.git")?;
    file.as_file().sync_all()?;
    Ok(file)
}

pub(super) fn move_worktree(
    root: &Path,
    source: &str,
    from: &str,
    to: &str,
    expected: (u64, u64),
    git_id: (u64, u64),
    write: bool,
) -> Result<()> {
    let admin = worktree::deployed_dir(root, source, from)?;
    let check_admin = || -> Result<()> {
        ensure!(
            stat(&admin)?.is_some_and(|m| m.is_dir() && (m.dev(), m.ino()) == git_id),
            "Git directory changed: {from}"
        );
        Ok(())
    };
    check_admin()?;
    ensure!(
        stat(&admin.join("locked"))?.is_none()
            && stat(&admin.join("forest-leaf.json.lock"))?.is_none(),
        "Cannot move locked worktree: {from}"
    );
    let repo = Path::new(source);
    let registration = format!("worktree {to}");
    ensure!(
        !git(repo, &["worktree", "list", "--porcelain", "-z"])?
            .split('\0')
            .any(|field| field == registration),
        "Destination already registered as a worktree: {to}"
    );
    if !write {
        prepare(root, from, to, expected, true)?;
        return Ok(());
    }

    // Git can nest into an occupied directory and lacks RENAME_NOREPLACE.
    // Move to a private sibling first, then publish like worktree creation.
    // Never recursively clean this stage: it may contain the user's work.
    let (src, dst) = prepare_destination(root, from, to, expected, true)?;
    let original = backlink(&admin, from)?;
    let updated = backlink(&admin, to)?;
    let stage = tempfile::Builder::new()
        .prefix(".forest-move-")
        .tempdir_in(Path::new(to).parent().unwrap())?;
    let tmp = Slot {
        parent: openat(
            &dst.parent,
            stage.path().file_name().unwrap(),
            DIR,
            Mode::empty(),
        )?,
        remaining: "tree",
    };
    let staged = stage.path().join(tmp.remaining);
    let staged = staged.to_str().context("Non-UTF8 worktree path")?;
    let stage = stage.keep();
    let gitdir = admin.join("gitdir");
    let mut current = &tmp;
    let result = (|| -> Result<()> {
        check_slot(&src, expected)?;
        git(
            repo,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "worktree.useRelativePaths=false",
                "worktree",
                "move",
                "--",
                from,
                staged,
            ],
        )?;
        check_admin()?;
        ensure!(
            fs::read_to_string(&gitdir)?.trim_end_matches('\n') == format!("{staged}/.git"),
            "Worktree changed: {from}"
        );
        transfer(&tmp, &dst, expected)?;
        current = &dst;
        updated.persist(&gitdir)?;
        worktree::rebind(root, source, from, to)
    })();
    if let Err(err) = &result {
        // Git may fail before moving anything. Otherwise restore only the
        // original directory, without replacing a concurrent occupant.
        if !absent(&current.parent, current.remaining)? {
            transfer(current, &src, expected)
                .with_context(|| format!("{err:#}; cannot restore {from} from {staged} or {to}"))?;
            check_admin()
                .with_context(|| format!("{err:#}; cannot restore Git registration for {from}"))?;
            original
                .persist(&gitdir)
                .with_context(|| format!("{err:#}; cannot restore Git registration for {from}"))?;
        }
    }
    let _ = fs::remove_dir(stage);
    result
}

pub(super) fn relocate(root: &Path, from: &str, to: &str, expected: (u64, u64)) -> Result<()> {
    let (src, dst) = prepare_destination(root, from, to, expected, false)?;
    transfer(&src, &dst, expected).with_context(|| format!("Cannot relocate {from} -> {to}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn dirty_checkout_and_index_round_trip_without_overwriting() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("ground");
        git(temp.path(), &["init", "ground"])?;
        git(&root, &["init", "src"])?;
        let src = root.join("src");
        let dst = temp.path().join("outside/new/app");
        let (from, to) = (src.to_str().unwrap(), dst.to_str().unwrap());
        fs::write(src.join("tracked"), "staged")?;
        git(&src, &["add", "tracked"])?;
        fs::write(src.join("tracked"), "dirty")?;
        fs::write(src.join("core"), "untracked")?;
        fs::create_dir(src.join("node_modules"))?;
        fs::write(src.join("node_modules/cache"), "cache")?;
        let id = inspect(&root, from)?.unwrap();
        assert!(inspect(&root, to)?.is_none());
        assert!(relocate(&root, from, to, (id.0, id.1 + 1)).is_err());
        preflight(&root, from, to, id)?;
        assert!(!temp.path().join("outside").exists());
        relocate(&root, from, to, id)?;
        assert_eq!(inspect(&root, to)?, Some(id));
        assert_eq!(git(&dst, &["show", ":tracked"])?, "staged");
        assert_eq!(fs::read_to_string(dst.join("tracked"))?, "dirty");
        assert_eq!(fs::read_to_string(dst.join("core"))?, "untracked");
        assert_eq!(fs::read_to_string(dst.join("node_modules/cache"))?, "cache");
        fs::create_dir(&src)?;
        assert!(relocate(&root, to, from, id).is_err());
        fs::remove_dir(&src)?;
        relocate(&root, to, from, id)?;
        assert_eq!(inspect(&root, from)?, Some(id));
        assert!(!dst.exists());
        Ok(())
    }

    #[test]
    fn only_ground_and_its_ancestors_may_be_git_parents() -> Result<()> {
        let temp = tempfile::tempdir()?;
        git(temp.path(), &["init"])?;
        git(temp.path(), &["init", "ground"])?;
        let root = temp.path().join("ground");
        git(&root, &["init", "src"])?;
        git(&root, &["init", "other"])?;
        symlink("other", root.join("link"))?;
        symlink("missing", root.join("dangling"))?;
        let src = root.join("src");
        let from = src.to_str().unwrap();
        let id = inspect(&root, from)?.unwrap();
        preflight(&root, from, root.join("ok").to_str().unwrap(), id)?;
        for path in [
            "",
            "trees/app",
            "modules/app",
            "../escape",
            "missing/.git/app",
            "src/app",
            "other/app",
            "link/app",
            "dangling",
        ] {
            let to = root.join(path);
            assert!(
                preflight(&root, from, to.to_str().unwrap(), id).is_err(),
                "{path}"
            );
        }
        let external = temp.path().join("external/app");
        assert!(preflight(&root, from, external.to_str().unwrap(), id).is_err());
        assert!(inspect(&root, root.join("link").to_str().unwrap()).is_err());
        assert!(!root.join("other/app").exists());
        Ok(())
    }

    #[test]
    fn rejects_gitfiles_registered_worktrees_and_explicit_worktree_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "src"])?;
        let src = root.join("src");
        let from = src.to_str().unwrap();
        git(&src, &["config", "core.worktree", ".."])?;
        assert!(inspect(root, from).is_err());
        git(&src, &["config", "--unset", "core.worktree"])?;
        git(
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
        git(&src, &["worktree", "add", "--detach", "../linked", "HEAD"])?;
        let id = inspect(root, from)?.unwrap();
        assert!(preflight(root, from, root.join("moved").to_str().unwrap(), id).is_err());
        assert!(inspect(root, root.join("linked").to_str().unwrap()).is_err());
        Ok(())
    }
}
