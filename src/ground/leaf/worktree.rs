//! Git owns refs, checkout registration and object storage. Forest owns only
//! the Leaf binding, stored in the per-worktree admin directory, not the Tree.
use super::*;
use crate::util::stat;
use std::path::PathBuf;

fn run(dir: &Path, args: &[&str]) -> Result<String> {
    let mut argv = vec![
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "submodule.recurse=false",
        "-c",
        "worktree.useRelativePaths=false",
    ];
    argv.extend_from_slice(args);
    git(dir, &argv)
}

fn common(dir: &Path) -> Result<PathBuf> {
    let path = PathBuf::from(
        git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?
        .trim_end_matches('\n'),
    );
    ensure!(
        path.is_absolute() && path.canonicalize()? == path,
        "Unsafe common Git directory"
    );
    Ok(path)
}

// Check both directions of the Git link. Merely finding a .git file would
// also accept a submodule, or a copied pointer into someone else's checkout.
fn admin(dest: &str, common: &Path) -> Result<PathBuf> {
    let dir = Path::new(dest);
    let file = dir.join(".git");
    ensure!(
        stat(&file)?.is_some_and(|m| m.is_file()),
        "Expected a worktree gitfile: {dest}"
    );
    let admin =
        PathBuf::from(git(dir, &["rev-parse", "--absolute-git-dir"])?.trim_end_matches('\n'));
    let backlink = admin.join("gitdir");
    ensure!(
        admin
            .parent()
            .is_some_and(|parent| parent == common.join("worktrees"))
            && admin.canonicalize()? == admin
            && stat(&backlink)?.is_some_and(|m| m.is_file())
            && fs::read_to_string(&backlink)?.trim_end_matches('\n') == file.to_str().unwrap()
            && git(dir, &["rev-parse", "--show-toplevel"])?.trim_end_matches('\n') == dest,
        "Invalid worktree binding: {dest}"
    );
    Ok(admin)
}

fn binding(root: &Path, path: &str, expected: &str) -> Result<(PathBuf, PathBuf, Identity)> {
    existing(root, path)?;
    let shared = common(Path::new(path))?;
    let metadata = admin(path, &shared)?;
    let dir = open(&metadata, DIR_FLAGS, Mode::empty())?;
    let marker = read_identity(&dir, MARKER).context("Not a managed Forest worktree")?;
    ensure!(
        marker.dest == expected && valid_pin(&marker.pin),
        "Leaf identity mismatch: {path}"
    );
    check_path(&marker.source)?;
    check_branch(&marker.branch)?;
    Ok((metadata, shared, marker))
}

fn owned(root: &Path, source: &str, dest: &str) -> Result<(PathBuf, Identity)> {
    let (metadata, shared, marker) = binding(root, dest, dest)?;
    ensure!(
        marker.source == source && source_git_dir(root, source)? == shared,
        "Worktree source mismatch: {dest}"
    );
    Ok((metadata, marker))
}

pub(crate) fn verify(root: &Path, source: &str, dest: &str) -> Result<PathBuf> {
    Ok(owned(root, source, dest)?.0)
}

// Deployment must not adopt a CLI checkout simply because its path matches.
fn deployed(root: &Path, source: &str, dest: &str) -> Result<(PathBuf, Identity)> {
    let (metadata, marker) = owned(root, source, dest)?;
    ensure!(
        !marker.interactive,
        "CLI worktree is not owned by deployment: {dest}"
    );
    Ok((metadata, marker))
}

pub(crate) fn deployed_dir(root: &Path, source: &str, dest: &str) -> Result<PathBuf> {
    Ok(deployed(root, source, dest)?.0)
}

/// Keep the branch itself, even when its tip has advanced beyond the Tree pin.
pub(crate) fn removable(root: &Path, source: &str, dest: &str) -> Result<PathBuf> {
    let (metadata, marker) = deployed(root, source, dest)?;
    for name in [
        "locked",
        MARKER_LOCK,
        "index.lock",
        "HEAD.lock",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "BISECT_START",
    ] {
        ensure!(
            stat(&metadata.join(name))?.is_none(),
            "Locked or busy worktree ({name}): {dest}"
        );
    }
    let dir = Path::new(dest);
    let branch = format!("refs/heads/{}", marker.branch);
    ensure!(
        git(dir, &["symbolic-ref", "-q", "HEAD"]).is_ok_and(|head| head.trim_end() == branch),
        "Refusing to remove detached or switched worktree (expected {branch}): {dest}"
    );
    git(dir, &["rev-parse", "--verify", "HEAD^{commit}"]).context("Missing worktree branch tip")?;
    // Git status alone can miss assume-unchanged and skip-worktree entries.
    ensure!(
        git(dir, &["ls-files", "-v", "-z"])?
            .split_terminator('\0')
            .all(|entry| entry.starts_with("H ")),
        "Hidden index entries in worktree: {dest}"
    );
    let status = run(
        dir,
        &[
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "status",
            "--porcelain=v1",
            "--ignored",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    ensure!(
        status.is_empty(),
        "Dirty worktree (including untracked or ignored files): {dest}: {}",
        status.lines().next().unwrap_or_default()
    );
    Ok(metadata)
}

pub(crate) fn check_unregistered(root: &Path, source: &str, dest: &str) -> Result<()> {
    source_git_dir(root, source)?;
    let target = format!("worktree {dest}");
    let listed = git(
        Path::new(source),
        &["worktree", "list", "--porcelain", "-z"],
    )?;
    ensure!(!listed.split('\0').any(|field| field == target),
        "Missing worktree is still registered in Git: {dest}; check git worktree list before retrying");
    Ok(())
}

pub(crate) fn remove(source: &str, dest: &str) -> Result<()> {
    // Deliberately no --force, worktree prune or branch deletion.
    run(Path::new(source), &["worktree", "remove", "--", dest])
        .with_context(|| format!("Cannot remove worktree: {dest}"))?;
    Ok(())
}

pub(crate) fn rebind(root: &Path, source: &str, old_dest: &str, new_dest: &str) -> Result<()> {
    let (metadata, shared, mut marker) = binding(root, new_dest, old_dest)?;
    ensure!(
        marker.source == source && source_git_dir(root, source)? == shared,
        "Worktree source mismatch: {new_dest}"
    );
    ensure!(
        stat(&metadata.join(MARKER_LOCK))?.is_none(),
        "Worktree marker is locked: {new_dest}"
    );
    let mut stage = tempfile::NamedTempFile::new_in(&metadata)?;
    marker.dest = new_dest.to_owned();
    serde_json::to_writer(&stage, &marker)?;
    stage.as_file_mut().sync_all()?;
    stage.persist(metadata.join(MARKER))?;
    Ok(())
}

pub(crate) fn branch_tip(source: &str, branch: &str) -> Result<Option<String>> {
    check_branch(branch)?;
    let reference = format!("refs/heads/{branch}");
    let refs = git(
        Path::new(source),
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads/",
        ],
    )?;
    for (name, oid) in refs.lines().filter_map(|s| s.split_once(' ')) {
        if name == reference {
            return Ok(Some(oid.to_owned()));
        }
        ensure!(
            !name.starts_with(&format!("{reference}/"))
                && !reference.starts_with(&format!("{name}/")),
            "Worktree branch conflicts with {name}: {branch}"
        );
    }
    Ok(None)
}

fn preflight(
    root: &Path,
    source: &str,
    from: Option<&str>,
    dest: &str,
    branch: &str,
    pin: &str,
) -> Result<bool> {
    check_pin(root, source, pin)?;
    check_branch(branch)?;
    if let Some(from) = from {
        ensure!(
            source_commit(root, source, from)? == pin,
            "Source changed; retry: {source} {from}"
        );
    }
    let taken = format!("branch refs/heads/{branch}");
    let listed = git(
        Path::new(source),
        &["worktree", "list", "--porcelain", "-z"],
    )?;
    let target = format!("worktree {dest}");
    ensure!(
        !listed.split('\0').any(|field| field == target),
        "Destination already registered as a worktree: {dest}"
    );
    ensure!(
        !listed.split('\0').any(|field| field == taken),
        "Worktree branch already checked out: {branch}"
    );
    let tip = branch_tip(source, branch)?;
    ensure!(
        tip.as_deref().is_none_or(|oid| oid == pin),
        "Existing branch {branch} does not match the requested commit"
    );
    Ok(tip.is_some())
}

pub(crate) fn create(
    root: &Path,
    source: &str,
    from: Option<&str>,
    dest: &str,
    branch: &str,
    pin: &str,
    apply: bool,
) -> Result<()> {
    let Destination::Missing(parent, missing) = inspect(root, dest)? else {
        bail!("Destination already exists or is unsafe: {dest}");
    };
    let attach = preflight(root, source, from, dest, branch, pin)?;
    if !apply {
        return Ok(());
    }
    let src = Path::new(source);
    let shared = source_git_dir(root, source)?;
    // Git accepts pre-existing empty directories. Create privately instead and
    // publish the entire missing suffix without replacing a concurrent occupant.
    let (name, suffix) = missing.split_once('/').unwrap_or((missing, ""));
    let stage = tempfile::Builder::new()
        .prefix(".forest-worktree-")
        .tempdir_in(dest.strip_suffix(missing).unwrap())?;
    let stage_dir = openat(
        &parent,
        stage.path().file_name().unwrap(),
        DIR_FLAGS,
        Mode::empty(),
    )?;
    let repo = stage.path().join(name).join(suffix);
    let staged = repo
        .to_str()
        .context("Non-UTF8 worktree path")?
        .trim_end_matches('/');
    run(
        src,
        &["worktree", "add", "--quiet", "--detach", "--", staged, pin],
    )?;
    let result = (|| -> Result<()> {
        let metadata = admin(staged, &shared)?;
        let marker = Identity {
            interactive: from.is_some(),
            source: source.into(),
            dest: dest.into(),
            branch: branch.into(),
            pin: pin.into(),
        };
        serde_json::to_writer(fs::File::create_new(metadata.join(MARKER))?, &marker)?;
        let mut backlink = tempfile::NamedTempFile::new_in(&metadata)?;
        use std::io::Write;
        writeln!(backlink, "{dest}/.git")?;
        backlink.as_file().sync_all()?;
        ensure!(
            preflight(root, source, from, dest, branch, pin)? == attach,
            "Worktree branch changed; retry: {branch}"
        );
        if attach {
            run(&repo, &["switch", "--quiet", "--no-guess", branch])?;
        } else {
            run(
                &repo,
                &["switch", "--quiet", "--no-track", "-c", branch, pin],
            )?;
        }
        ensure!(
            git(&repo, &["rev-parse", "HEAD"])?.trim_end() == pin
                && git(&repo, &["symbolic-ref", "HEAD"])?.trim_end()
                    == format!("refs/heads/{branch}"),
            "Worktree branch changed; retry: {branch}"
        );
        let Destination::Missing(current, rest) = inspect(root, dest)? else {
            bail!("Destination changed; retry: {dest}")
        };
        let before = fstat(&parent)?;
        let after = fstat(current)?;
        ensure!(
            rest == missing && (before.st_dev, before.st_ino) == (after.st_dev, after.st_ino),
            "Destination changed; retry: {dest}"
        );
        renameat_with(&stage_dir, name, &parent, name, RenameFlags::NOREPLACE)?;
        if let Err(err) = backlink.persist(metadata.join("gitdir")) {
            renameat_with(&parent, name, &stage_dir, name, RenameFlags::NOREPLACE).with_context(
                || format!("Cannot link worktree at {dest}: {err}; run git worktree repair"),
            )?;
            return Err(err.into());
        }
        Ok(())
    })();
    if result.is_err() && repo.exists() {
        // Only discard the private checkout created here. Never delete a ref:
        // another Git client may have started using it since creation.
        run(src, &["worktree", "remove", "--force", "--", staged])
            .with_context(|| format!("Failed to clean up temporary worktree: {staged}"))?;
    }
    result
}
