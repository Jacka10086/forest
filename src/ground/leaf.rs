//! Create a Leaf from local history, without inheriting a checkout's working state or Git settings.

pub mod worktree;

use super::{check_path, checkout::initialized, lock::validate_ref, saved_path, sha};
use crate::git::git_isolated as git;
use anyhow::{bail, ensure, Context, Result};
use rustix::fs::{
    fstat, open, openat, renameat, renameat_with, statat, unlinkat, AtFlags, Mode, OFlags,
    RenameFlags,
};
use rustix::{fd::OwnedFd, io::Errno};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

const MARKER: &str = "forest-leaf.json";
const MARKER_LOCK: &str = "forest-leaf.json.lock";
const DIR_FLAGS: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::RDONLY);

#[derive(Deserialize, Serialize, PartialEq)]
struct Identity {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    interactive: bool,
    source: String,
    dest: String,
    branch: String,
    pin: String,
}

fn check_branch(branch: &str) -> Result<()> {
    ensure!(
        branch != "HEAD" && !branch.starts_with("refs/"),
        "Expected a short local branch name: {branch}"
    );
    validate_ref(branch)
}

fn source_ref(from: &str) -> String {
    if from == "HEAD" {
        from.to_owned()
    } else {
        format!("refs/heads/{from}")
    }
}

fn check_checkout(root: &Path, path: &str) -> Result<()> {
    let dir = Path::new(path);
    ensure!(
        initialized(root, path)?
            && Path::new(git(dir, &["rev-parse", "--show-toplevel"])?.trim_end()) == dir,
        "Invalid local checkout: {path}"
    );
    Ok(())
}

// Only sources can be submodules. Destinations must still own their .git directory.
pub(super) fn source_git_dir(root: &Path, source: &str) -> Result<std::path::PathBuf> {
    if super::checkout::checkout_marker(root, source)?.is_some_and(|m| m.is_file()) {
        return super::submodule::checkout(root, source, None)?.context("Missing submodule source");
    }
    check_checkout(root, source)?;
    Ok(Path::new(source).join(".git"))
}

pub fn source_commit(root: &Path, source: &str, from: &str) -> Result<String> {
    if from != "HEAD" {
        check_branch(from)?;
    }
    source_git_dir(root, source)?;
    let dir = Path::new(source);
    // Do not give rev-parse a user-supplied revision expression or let it guess a tag.
    let oid = git(
        dir,
        &["show-ref", "--verify", "--hash", "--", &source_ref(from)],
    )
    .with_context(|| format!("Missing local ref {from} in {source}"))?;
    let oid = oid.trim_end();
    ensure!(
        sha(oid) && git(dir, &["cat-file", "-t", oid])?.trim_end() == "commit",
        "Not a local commit: {source} {from}"
    );
    Ok(oid.to_owned())
}

enum Destination<'a> {
    Existing(OwnedFd),
    Missing(OwnedFd, &'a str),
}

// Pin the last existing parent without following links. The Ground and its Git
// ancestors are allowed only when creating a Leaf strictly inside the Ground.
fn inspect<'a>(root: &Path, dest: &'a str) -> Result<Destination<'a>> {
    check_path(dest)?;
    let path = Path::new(dest);
    let inside = path.starts_with(root);
    if let Ok(relative) = path.strip_prefix(root) {
        ensure!(
            !relative.as_os_str().is_empty()
                && !relative.starts_with("trees")
                && !relative.starts_with("modules"),
            "Reserved Ground module directory: {dest}"
        );
    }
    let mut parent = open("/", DIR_FLAGS, Mode::empty())?;
    let mut remaining = &dest[1..];
    loop {
        let dir = Path::new(&dest[..dest.len() - remaining.len()]);
        if !inside || !root.starts_with(dir) {
            ensure!(
                matches!(
                    statat(&parent, ".git", AtFlags::SYMLINK_NOFOLLOW),
                    Err(Errno::NOENT)
                ),
                "Nested Git parent: {dest}"
            );
        }
        let (name, suffix) = remaining.split_once('/').unwrap_or((remaining, ""));
        parent = match openat(&parent, name, DIR_FLAGS, Mode::empty()) {
            Err(Errno::NOENT) => return Ok(Destination::Missing(parent, remaining)),
            Ok(dir) if suffix.is_empty() => return Ok(Destination::Existing(dir)),
            Ok(dir) => dir,
            _ => bail!("Destination already exists or is unsafe: {dest}"),
        };
        remaining = suffix;
    }
}

fn valid_pin(pin: &str) -> bool {
    sha(pin) && pin.bytes().any(|b| b != b'0')
}

pub(super) fn preflight_new(root: &Path, dest: &str, branch: &str) -> Result<()> {
    check_branch(branch)?;
    ensure!(
        matches!(inspect(root, dest)?, Destination::Missing(..)),
        "Destination already exists or is unsafe: {dest}"
    );
    Ok(())
}

fn existing(root: &Path, path: &str) -> Result<OwnedFd> {
    match inspect(root, path)? {
        Destination::Existing(dir) => Ok(dir),
        Destination::Missing(..) => bail!("Missing Leaf: {path}"),
    }
}

fn read_identity(git_dir: &OwnedFd, name: &str) -> Result<Identity> {
    let file = fs::File::from(openat(
        git_dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    ensure!(file.metadata()?.is_file(), "Invalid Leaf marker: {name}");
    Ok(serde_json::from_reader(file)?)
}

fn verify_identity(
    root: &Path,
    dir: OwnedFd,
    source: &str,
    dest: &str,
) -> Result<(OwnedFd, Identity)> {
    let git_dir = openat(dir, ".git", DIR_FLAGS, Mode::empty())?;
    openat(&git_dir, "objects", DIR_FLAGS, Mode::empty())?;
    let identity = read_identity(&git_dir, MARKER)?;
    // The branch and pin record creation, not desired state for future runs.
    check_branch(&identity.branch)?;
    // Legacy markers stored both paths relative to the Ground. Only an explicit
    // move rewrites these bindings; normal provisioning just compares them.
    ensure!(
        !identity.interactive
            && identity.source.starts_with('/') == identity.dest.starts_with('/')
            && saved_path(root, &identity.source)? == source
            && saved_path(root, &identity.dest)? == dest
            && valid_pin(&identity.pin),
        "Leaf identity mismatch: {dest}"
    );
    Ok((git_dir, identity))
}

pub(crate) fn verify_move(root: &Path, old_source: &str, old_dest: &str) -> Result<()> {
    verify_identity(root, existing(root, old_dest)?, old_source, old_dest)
        .with_context(|| format!("Not a managed Forest Leaf: {old_dest}"))?;
    check_checkout(root, old_dest)
}

fn same_entry(dir: &OwnedFd, name: &str, fd: impl rustix::fd::AsFd) -> Result<bool> {
    let before = fstat(fd)?;
    let after = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    Ok((before.st_dev, before.st_ino) == (after.st_dev, after.st_ino))
}

/// The checkout is already at new_dest, but its marker must still describe the
/// previous binding. A source-only move uses the same directory for both paths.
pub(super) fn rebind(
    root: &Path,
    old_source: &str,
    old_dest: &str,
    new_source: &str,
    new_dest: &str,
) -> Result<()> {
    check_path(new_source)?;
    let (git_dir, old) = verify_identity(root, existing(root, new_dest)?, old_source, old_dest)
        .with_context(|| format!("Not a managed Forest Leaf: {new_dest}"))?;
    check_checkout(root, new_dest)?;
    let new = Identity {
        interactive: false,
        source: new_source.to_owned(),
        dest: new_dest.to_owned(),
        branch: old.branch.clone(),
        pin: old.pin.clone(),
    };

    // Serialize writers and publish relative to the pinned .git, never through
    // a path that may have been replaced since the checkout was verified.
    let stage = fs::File::from(openat(
        &git_dir,
        MARKER_LOCK,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = (|| -> Result<()> {
        serde_json::to_writer(&stage, &new)?;
        stage.sync_all()?;
        ensure!(
            same_entry(&existing(root, new_dest)?, ".git", &git_dir)?
                && same_entry(&git_dir, MARKER_LOCK, &stage)?
                && read_identity(&git_dir, MARKER_LOCK)? == new
                && read_identity(&git_dir, MARKER)? == old,
            "Leaf changed; retry: {new_dest}"
        );
        renameat(&git_dir, MARKER_LOCK, &git_dir, MARKER)?;
        Ok(())
    })();
    if result.is_err() && same_entry(&git_dir, MARKER_LOCK, &stage).unwrap_or(false) {
        let _ = unlinkat(&git_dir, MARKER_LOCK, AtFlags::empty());
    }
    result
}

pub(super) fn check_pin(root: &Path, source: &str, pin: &str) -> Result<()> {
    ensure!(valid_pin(pin), "Invalid Leaf pin: {pin}");
    let metadata = source_git_dir(root, source)?;
    let dir = Path::new(source);
    open(metadata.join("objects"), DIR_FLAGS, Mode::empty())?;
    // Compare the resolved commit too: a 40-digit prefix in a SHA-256 repository
    // or an annotated tag object must not count as a full commit ID.
    let commit = git(
        dir,
        &["rev-parse", "--verify", &format!("{pin}^{{commit}}")],
    )?;
    ensure!(
        commit.trim_end() == pin,
        "Not an exact local commit: {source} {pin}"
    );
    Ok(())
}

// Only the private staging repository sees the alternate. With just one ref,
// repack -a copies the pin's reachable history, including non-local objects.
fn copy_pin(metadata: &Path, repo: &Path, pin: &str) -> Result<()> {
    let objects = metadata.join("objects");
    let path = objects.to_str().context("Non-UTF8 object path")?;
    ensure!(!path.contains(['\r', '\n']), "Invalid object path");
    let info = repo.join(".git/objects/info");
    fs::create_dir_all(&info)?;
    let alternate = info.join("alternates");
    fs::write(&alternate, format!("{path}\n"))?;
    git(repo, &["update-ref", "HEAD", pin])?;
    git(repo, &["repack", "-a"])?;
    fs::remove_file(alternate)?;
    Ok(())
}

pub fn create(
    root: &Path,
    source: &str,
    from: &str,
    dest: &str,
    branch: &str,
    expected: &str,
    apply: bool,
) -> Result<()> {
    materialize(root, source, Some(from), dest, branch, expected, apply)?;
    Ok(())
}

/// Return true for a planned or newly published Leaf, false for an owned checkout.
pub fn provision(
    root: &Path,
    source: &str,
    dest: &str,
    branch: &str,
    pin: &str,
    apply: bool,
) -> Result<bool> {
    check_path(source)?;
    ensure!(valid_pin(pin), "Invalid Leaf pin: {pin}");
    materialize(root, source, None, dest, branch, pin, apply)
}

fn materialize(
    root: &Path,
    source: &str,
    from: Option<&str>,
    dest: &str,
    branch: &str,
    expected: &str,
    apply: bool,
) -> Result<bool> {
    check_branch(branch)?;
    let (parent, missing) = match inspect(root, dest)? {
        Destination::Missing(parent, missing) => (parent, missing),
        Destination::Existing(dir) => {
            ensure!(
                from.is_none(),
                "Destination already exists or is unsafe: {dest}"
            );
            verify_identity(root, dir, source, dest)
                .with_context(|| format!("Not a managed Forest Leaf: {dest}"))?;
            check_checkout(root, dest)?;
            return Ok(false);
        }
    };
    let recheck = || -> Result<()> {
        if let Some(from) = from {
            ensure!(
                source_commit(root, source, from)? == expected,
                "Source changed; retry: {source} {from}"
            );
        } else {
            check_pin(root, source, expected)?;
        }
        Ok(())
    };
    recheck()?;
    if !apply {
        return Ok(true);
    }

    // Stage the entire missing suffix on the destination filesystem, not the
    // Ground's. Publish from the pinned stage only if its parent is unchanged.
    let (name, suffix) = missing.split_once('/').unwrap_or((missing, ""));
    let stage = tempfile::Builder::new()
        .prefix(".forest-leaf-")
        .tempdir_in(dest.strip_suffix(missing).unwrap())?;
    let stage_dir = openat(
        &parent,
        stage.path().file_name().unwrap(),
        DIR_FLAGS,
        Mode::empty(),
    )?;
    // No transport, origin, imported refs or hooks from templates.
    let staged = stage.path().join("tree");
    let repo = staged.join(suffix);
    fs::create_dir_all(&repo)?;
    let format = if expected.len() == 64 {
        "sha256"
    } else {
        "sha1"
    };
    git(
        &repo,
        &[
            "init",
            "--template=",
            &format!("--object-format={format}"),
            "-b",
            branch,
        ],
    )?;
    if let Some(from) = from {
        let bundle = stage.path().join("history.bundle");
        let bundle = bundle.to_str().context("Non-UTF8 bundle path")?;
        let reference = source_ref(from);
        git(
            Path::new(source),
            &["bundle", "create", bundle, &reference, "--"],
        )?;
        ensure!(
            git(&repo, &["bundle", "unbundle", bundle])?.trim_end()
                == format!("{expected} {reference}"),
            "Source changed while copying: {source} {from}"
        );
    } else {
        copy_pin(&source_git_dir(root, source)?, &repo, expected)?;
    }
    let identity = Identity {
        interactive: from.is_some(),
        source: source.to_owned(),
        dest: dest.to_owned(),
        branch: branch.to_owned(),
        pin: expected.to_owned(),
    };
    fs::write(
        repo.join(".git").join(MARKER),
        serde_json::to_vec(&identity)?,
    )?;
    git(
        &repo,
        &[
            "reset",
            "--quiet",
            "--hard",
            "--no-recurse-submodules",
            expected,
            "--",
        ],
    )?;
    git(&repo, &["fsck", "--connectivity-only", "--no-dangling"])?;

    recheck()?;
    let Destination::Missing(current, rest) = inspect(root, dest)? else {
        bail!("Destination already exists or is unsafe: {dest}");
    };
    let before = fstat(&parent)?;
    let after = fstat(current)?;
    ensure!(
        rest == missing && (before.st_dev, before.st_ino) == (after.st_dev, after.st_ino),
        "Destination changed; retry: {dest}"
    );
    renameat_with(stage_dir, "tree", parent, name, RenameFlags::NOREPLACE)
        .with_context(|| format!("Cannot publish Leaf: {dest}"))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_source(root: &Path, format: &str) -> Result<String> {
        let src = root.join("src");
        git(
            root,
            &[
                "init",
                &format!("--object-format={format}"),
                "-b",
                "main",
                "src",
            ],
        )?;
        git(&src, &["config", "user.name", "test"])?;
        git(&src, &["config", "user.email", "test@example.org"])?;
        fs::write(src.join("file"), "committed")?;
        git(&src, &["add", "file"])?;
        git(&src, &["commit", "-m", "base"])?;
        source_commit(root, src.to_str().unwrap(), "HEAD")
    }

    #[test]
    fn only_exact_local_branch_history_survives_in_a_leaf() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let src = root.join("src");
        let source = src.to_str().unwrap();
        let repo = root.join("new/repo");
        let dest = repo.to_str().unwrap();
        let base = init_source(root, "sha256")?;
        git(&src, &["branch", "feature/base"])?;
        git(&src, &["commit", "--allow-empty", "-m", "tip"])?;
        let tip = source_commit(root, source, "HEAD")?;
        fs::write(src.join("file"), "dirty")?;
        git(&src, &["tag", "feature/base"])?;
        git(&src, &["tag", "only-tag"])?;
        assert_eq!(source_commit(root, source, "feature/base")?, base);
        for bad in ["only-tag", "refs/heads/main", "HEAD~1", "@{-1}", &tip] {
            assert!(source_commit(root, source, bad).is_err(), "{bad}");
        }
        let create_leaf = |expected, apply| {
            create(
                root,
                source,
                "feature/base",
                dest,
                "dev/work",
                expected,
                apply,
            )
        };
        create_leaf(&base, false)?;
        assert!(create_leaf(&tip, true).is_err());
        assert!(!root.join("new").exists());
        create_leaf(&base, true)?;
        assert_eq!(fs::read_to_string(src.join("file"))?, "dirty");
        fs::remove_dir_all(src)?;
        assert_eq!(fs::read_to_string(repo.join("file"))?, "committed");
        assert_eq!(
            git(&repo, &["show-ref"])?,
            format!("{base} refs/heads/dev/work\n")
        );
        assert!(git(&repo, &["cat-file", "-e", &tip]).is_err());
        git(&repo, &["fsck"])?;
        Ok(())
    }

    #[test]
    fn provision_copies_only_the_pin_once_and_preserves_independent_work() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let src = root.join("src");
        let source = src.to_str().unwrap();
        let repo = root.join("work/repo");
        let dest = repo.to_str().unwrap();
        let pin = init_source(root, "sha256")?;
        fs::write(src.join("file"), "advanced")?;
        git(&src, &["commit", "-am", "tip"])?;
        let tip = source_commit(root, source, "HEAD")?;
        fs::write(src.join("file"), "uncommitted")?;
        let run = |pin: &str, apply| provision(root, source, dest, "dev/start", pin, apply);
        let tree = git(&src, &["rev-parse", "HEAD^{tree}"])?;
        for bad in ["HEAD", &pin[..40], tree.trim(), &"f".repeat(64)] {
            assert!(run(bad, false).is_err(), "{bad}");
            assert!(run(bad, true).is_err(), "{bad}");
        }
        assert!(run(&pin, false)?);
        assert!(!root.join("work").exists());
        assert!(run(&pin, true)?);
        assert_eq!(
            git(&src, &["show-ref"])?,
            format!("{tip} refs/heads/main\n")
        );
        assert_eq!(fs::read_to_string(src.join("file"))?, "uncommitted");
        assert_eq!(
            git(&repo, &["show-ref"])?,
            format!("{pin} refs/heads/dev/start\n")
        );
        assert_eq!(fs::read_to_string(repo.join("file"))?, "committed");
        assert!(git(&repo, &["cat-file", "-e", &tip]).is_err());
        assert!(!repo.join(".git/objects/info/alternates").exists());
        assert!(git(&repo, &["remote"])?.is_empty());
        assert!(!run(&pin, true)?);

        git(&repo, &["switch", "-c", "my-work"])?;
        git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-m",
                "local",
            ],
        )?;
        let local = source_commit(root, dest, "HEAD")?;
        fs::write(repo.join("file"), "dirty")?;
        assert!(!run(&tip, false)?);
        assert!(!run(&tip, true)?);
        fs::remove_dir_all(&src)?;
        assert!(!provision(root, source, dest, "other", &tip, true)?);
        assert_eq!(source_commit(root, dest, "HEAD")?, local);
        assert_eq!(git(&repo, &["branch", "--show-current"])?.trim(), "my-work");
        assert_eq!(fs::read_to_string(repo.join("file"))?, "dirty");
        let marker: Identity = serde_json::from_slice(&fs::read(repo.join(".git").join(MARKER))?)?;
        assert_eq!(marker.source, source);
        assert_eq!(marker.dest, dest);
        assert_eq!(marker.pin, pin);
        assert_eq!(marker.branch, "dev/start");
        git(&repo, &["fsck"])?;
        Ok(())
    }

    #[test]
    fn provision_rejects_foreign_checkouts_and_symlinks() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let pin = init_source(root, "sha1")?;
        let run = |source: &str, dest: &str| {
            provision(
                root,
                root.join(source).to_str().unwrap(),
                root.join(dest).to_str().unwrap(),
                "dev",
                &pin,
                true,
            )
        };
        let src = root.join("src");
        let source = src.to_str().unwrap();
        symlink("src", root.join("alias"))?;
        assert!(run("alias", "new").is_err());
        assert!(run("src", "alias").is_err());
        assert!(run("src", "src/nested").is_err());
        assert!(provision(
            root,
            source,
            root.join("new").to_str().unwrap(),
            "HEAD",
            &pin,
            true
        )
        .is_err());
        assert!(!root.join("new").exists());
        create(
            root,
            source,
            "HEAD",
            root.join("manual").to_str().unwrap(),
            "dev",
            &pin,
            true,
        )?;
        assert!(run("src", "manual").is_err());
        assert!(run("src", "owned")?);
        assert!(run("manual", "owned").is_err());
        assert!(create(
            root,
            source,
            "HEAD",
            root.join("owned").to_str().unwrap(),
            "dev",
            &pin,
            true
        )
        .is_err());
        let marker = root.join("owned/.git").join(MARKER);
        fs::copy(&marker, root.join("manual/.git").join(MARKER))?;
        assert!(run("src", "manual").is_err());
        fs::rename(&marker, root.join("saved"))?;
        symlink(root.join("saved"), &marker)?;
        assert!(run("src", "owned").is_err());
        fs::remove_file(&marker)?;
        fs::write(&marker, "{}")?;
        assert!(run("src", "owned").is_err());
        fs::rename(root.join("saved"), &marker)?;
        fs::rename(root.join("owned/.git"), root.join("metadata"))?;
        symlink("../metadata", root.join("owned/.git"))?;
        assert!(run("src", "owned").is_err());
        Ok(())
    }

    #[test]
    fn nested_ground_and_external_source_do_not_authorize_external_git_parent_writes() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let outer = temp.path();
        git(outer, &["init"])?;
        git(outer, &["init", "ground"])?;
        let ground = outer.join("ground");
        let pin = init_source(outer, "sha1")?;
        let src = outer.join("src");
        let source = src.to_str().unwrap();
        let run =
            |dest: &Path| provision(&ground, source, dest.to_str().unwrap(), "dev", &pin, true);
        let local = ground.join("work/leaf");
        assert!(run(&local)?);
        assert_eq!(
            source_commit(&ground, local.to_str().unwrap(), "HEAD")?,
            pin
        );
        assert!(run(&outer.join("sibling/repo")).is_err());
        assert!(!outer.join("sibling").exists());
        assert!(run(&src.join("nested")).is_err());
        assert!(run(&ground.join("trees/wrong")).is_err());
        assert!(source_commit(&ground, "src", "HEAD").is_err());
        assert!(run(Path::new("relative")).is_err());
        Ok(())
    }

    #[test]
    fn external_destination_stages_on_its_own_filesystem_and_rejects_links() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let pin = init_source(root, "sha1")?;
        let src = root.join("src");
        let source = src.to_str().unwrap();
        // Exercise cross-device publication when /dev/shm is available.
        let outside = tempfile::tempdir_in("/dev/shm").or_else(|_| tempfile::tempdir())?;
        let repo = outside.path().join("modules/work/repo");
        let dest = repo.to_str().unwrap();
        let run = |dest: &str| provision(root, source, dest, "dev", &pin, true);
        std::os::unix::fs::symlink(outside.path(), root.join("link"))?;
        assert!(run(root.join("link/work/repo").to_str().unwrap()).is_err());
        assert!(run(dest)?);
        assert!(!run(dest)?);
        assert_eq!(source_commit(root, dest, "HEAD")?, pin);
        assert!(source_commit(
            root,
            root.join("link/modules/work/repo").to_str().unwrap(),
            "HEAD"
        )
        .is_err());
        assert!(run(repo.join("nested").to_str().unwrap()).is_err());
        assert!(!repo.join("nested").exists());
        Ok(())
    }

    #[test]
    fn legacy_identity_matches_only_exact_ground_relative_paths_without_rewriting() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let pin = init_source(root, "sha1")?;
        let src = root.join("src");
        let repo = root.join("work/repo");
        let source = src.to_str().unwrap();
        let dest = repo.to_str().unwrap();
        let run = |source: &str| provision(root, source, dest, "dev", &pin, true);
        assert!(run(source)?);
        let marker = repo.join(".git").join(MARKER);
        let mut identity: Identity = serde_json::from_slice(&fs::read(&marker)?)?;
        identity.source = "src".into();
        identity.dest = "work/repo".into();
        let original = serde_json::to_vec_pretty(&identity)?;
        fs::write(&marker, &original)?;
        assert!(!run(source)?);
        assert!(run("src").is_err());
        assert!(run(root.join("other/src").to_str().unwrap()).is_err());
        assert_eq!(fs::read(&marker)?, original);
        for wrong in ["other/repo", "work/./repo", "work//repo", "../work/repo"] {
            identity.dest = wrong.into();
            fs::write(&marker, serde_json::to_vec(&identity)?)?;
            assert!(run(source).is_err(), "{wrong}");
        }
        Ok(())
    }

    #[test]
    fn preflight_requires_a_vacant_safe_path_and_short_branch() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let run =
            |path: &str, branch| preflight_new(root, root.join(path).to_str().unwrap(), branch);
        run("new/leaf", "dev/start")?;
        for branch in ["HEAD", "refs/heads/dev", "bad..name"] {
            assert!(run("new/leaf", branch).is_err());
        }
        assert!(!root.join("new").exists());
        fs::create_dir(root.join("empty"))?;
        std::os::unix::fs::symlink("empty", root.join("link"))?;
        for dest in ["empty", "link/leaf", "trees/leaf"] {
            assert!(run(dest, "dev").is_err());
        }
        Ok(())
    }

    #[test]
    fn moves_upgrade_legacy_bindings_and_reverse_without_changing_creation_or_work() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let source = root.join("src");
        let moved_source = root.join("moved-source");
        let old = root.join("leaf");
        let new = root.join("moved-leaf");
        let old_source = source.to_str().unwrap();
        let new_source = moved_source.to_str().unwrap();
        let old_dest = old.to_str().unwrap();
        let new_dest = new.to_str().unwrap();
        let pin = init_source(root, "sha1")?;
        provision(root, old_source, old_dest, "dev/start", &pin, true)?;
        git(&old, &["switch", "-c", "local-work"])?;
        fs::write(old.join("file"), "dirty")?;
        let marker = old.join(".git").join(MARKER);
        let legacy = serde_json::to_vec(&Identity {
            interactive: false,
            source: "src".into(),
            dest: "leaf".into(),
            branch: "dev/start".into(),
            pin: pin.clone(),
        })?;
        fs::write(&marker, &legacy)?;
        verify_move(root, old_source, old_dest)?;
        assert_eq!(fs::read(&marker)?, legacy);
        fs::rename(&source, &moved_source)?;
        fs::rename(&old, &new)?;
        assert!(verify_move(root, new_source, new_dest).is_err());
        rebind(root, old_source, old_dest, new_source, new_dest)?;
        verify_move(root, new_source, new_dest)?;
        let bound: Identity = serde_json::from_slice(&fs::read(new.join(".git").join(MARKER))?)?;
        assert_eq!(bound.source, new_source);
        assert_eq!(bound.dest, new_dest);
        assert_eq!(bound.branch, "dev/start");
        assert_eq!(bound.pin, pin);

        fs::rename(&new, &old)?;
        fs::rename(&moved_source, &source)?;
        rebind(root, new_source, new_dest, old_source, old_dest)?;
        verify_move(root, old_source, old_dest)?;
        fs::rename(&source, &moved_source)?;
        rebind(root, old_source, old_dest, new_source, old_dest)?;
        verify_move(root, new_source, old_dest)?;
        assert!(verify_move(root, old_source, old_dest).is_err());
        assert_eq!(
            git(&old, &["branch", "--show-current"])?.trim(),
            "local-work"
        );
        assert_eq!(fs::read_to_string(old.join("file"))?, "dirty");
        assert!(!old.join(".git").join(MARKER_LOCK).exists());
        Ok(())
    }

    #[test]
    fn move_rejects_foreign_or_unsafe_markers_and_concurrent_writers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let src = root.join("src");
        let repo = root.join("leaf");
        let source = src.to_str().unwrap();
        let dest = repo.to_str().unwrap();
        let pin = init_source(root, "sha1")?;
        assert!(verify_move(root, source, source).is_err());
        assert!(rebind(root, source, dest, source, source).is_err());
        assert!(!src.join(".git").join(MARKER).exists());
        provision(root, source, dest, "dev", &pin, true)?;
        let marker = repo.join(".git").join(MARKER);
        let lock = repo.join(".git").join(MARKER_LOCK);
        let before = fs::read(&marker)?;
        assert!(rebind(root, dest, dest, source, dest).is_err());
        assert!(rebind(root, source, source, source, dest).is_err());
        assert!(rebind(root, source, dest, "relative", dest).is_err());
        fs::write(&lock, "busy")?;
        let retry = || rebind(root, source, dest, source, dest);
        assert!(retry().is_err());
        assert_eq!(fs::read_to_string(&lock)?, "busy");
        fs::remove_file(&lock)?;
        let saved = root.join("saved");
        fs::rename(&marker, &saved)?;
        std::os::unix::fs::symlink(&saved, &marker)?;
        assert!(verify_move(root, source, dest).is_err());
        assert!(retry().is_err());
        assert!(marker.is_symlink());
        fs::rename(&saved, &marker)?;
        fs::remove_file(repo.join(".git/HEAD"))?;
        assert!(verify_move(root, source, dest).is_err());
        assert!(retry().is_err());
        assert_eq!(fs::read(&marker)?, before);
        Ok(())
    }

    #[test]
    fn incomplete_pin_history_never_publishes_the_stage() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let pin = init_source(root, "sha1")?;
        let src = root.join("src");
        let source = src.to_str().unwrap();
        let repo = root.join("work/repo");
        let dest = repo.to_str().unwrap();
        let blob = git(&src, &["rev-parse", "HEAD:file"])?;
        let (prefix, name) = blob.trim().split_at(2);
        fs::remove_file(src.join(".git/objects").join(prefix).join(name))?;
        assert!(provision(root, source, dest, "dev", &pin, true).is_err());
        assert_eq!(fs::read_dir(root)?.count(), 1);
        assert!(src.is_dir());
        Ok(())
    }

    #[test]
    fn destination_rejects_links_existing_directories_and_git_parents() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let pin = init_source(root, "sha1")?;
        let src = root.join("src");
        let source = src.to_str().unwrap();
        fs::create_dir(root.join("empty"))?;
        std::os::unix::fs::symlink("empty", root.join("link"))?;
        fs::create_dir_all(root.join("parent/.git"))?;
        for bad in [
            "empty",
            "link",
            "link/repo",
            "parent/sub",
            "../outside",
            "a//b",
            ".git/repo",
            "new/.git/repo",
            "trees/app",
            "modules/repo",
        ] {
            let bad = root.join(bad);
            let bad = bad.to_str().unwrap();
            assert!(
                create(root, source, "HEAD", bad, "dev", &pin, false).is_err(),
                "{bad}"
            );
            assert!(
                provision(root, source, bad, "dev", &pin, false).is_err(),
                "{bad}"
            );
        }
        Ok(())
    }
}
