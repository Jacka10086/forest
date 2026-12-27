use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};

use crate::{
    git::{git, Repository},
    ground,
    util::{stat, valid_path},
};

struct Revision {
    files: HashSet<PathBuf>,
    trees: Vec<Repository>,
}

// Parse `ls-tree -rtzl`. Reject unsafe components before joining any Git path
// to the snapshot directory. In particular, never materialize links or gitlinks.
fn blob(entry: &str) -> Result<Option<(&str, &str, usize)>> {
    let (meta, path) = entry.split_once('\t').context("Invalid Git tree entry")?;
    ensure!(valid_path(path), "Unexpected Ground entry: {path}");
    let modules = matches!(path.split('/').next(), Some("modules" | "trees"));
    let allowed = matches!(
        path,
        ".gitignore" | ground::MANIFEST | "ground.lock" | "flake.nix" | "flake.lock"
    ) || (modules && path.ends_with(".nix"));
    let fields: Vec<_> = meta.split_ascii_whitespace().collect();
    match fields.as_slice() {
        ["040000", "tree", _, "-"] if modules => Ok(None),
        ["100644", "blob", oid, size] if allowed => Ok(Some((path, oid, size.parse()?))),
        _ => bail!("Unexpected Ground entry: {path}"),
    }
}

// A checkout can outlive the declaration that created it. Protect both the
// paths declared by either revision and any nested Git roots still on disk.
fn check_trees(root: &Path, files: &HashSet<PathBuf>, trees: &[Repository]) -> Result<()> {
    for checkout in trees {
        let path = Path::new(&checkout.path);
        for file in files {
            let file = root.join(file);
            ensure!(
                !file.starts_with(path) && !path.starts_with(&file),
                "Ground file {} overlaps tree {}",
                file.display(),
                path.display()
            );
        }
    }
    Ok(())
}

fn check_destination(root: &Path, file: &Path, tracked: bool) -> Result<()> {
    let mut dir = root.to_owned();
    let mut parts = file.iter().peekable();
    while let Some(part) = parts.next() {
        dir.push(part);
        let Some(meta) = stat(&dir)? else { break };
        if parts.peek().is_none() {
            ensure!(
                tracked && meta.is_file(),
                "Occupied Ground path: {}",
                dir.display()
            );
        } else {
            ensure!(
                meta.is_dir() && stat(&dir.join(".git"))?.is_none(),
                "Unsafe Ground path: {}",
                dir.display()
            );
        }
    }
    Ok(())
}

fn verify_revision(root: &Path, revision: &str, current: Option<&Revision>) -> Result<Revision> {
    // Evaluate only the permitted blobs of this exact revision, never files
    // from the live worktree, ignored checkouts, or an unchecked Git checkout.
    let snapshot = tempfile::tempdir()?;
    let mut files = HashSet::new();
    let mut remaining = 16 * 1024 * 1024usize;
    let tree = git(root, &["ls-tree", "-rtzl", "--full-tree", revision])?;
    for entry in tree.split_terminator('\0') {
        let Some((path, oid, size)) = blob(entry)? else {
            continue;
        };
        ensure!(files.len() < 1024, "Too many Ground files");
        remaining = remaining
            .checked_sub(size)
            .context("Ground exceeds 16 MiB")?;
        let file = PathBuf::from(path);
        check_destination(
            root,
            &file,
            current.is_none_or(|old| old.files.contains(&file)),
        )?;
        let target = snapshot.path().join(&file);
        fs::create_dir_all(target.parent().unwrap())?;
        let contents = git(root, &["cat-file", "blob", oid])?;
        ensure!(
            contents.len() == size,
            "Unexpected Ground blob size: {path}"
        );
        fs::File::create_new(target)?.write_all(contents.as_bytes())?;
        files.insert(file);
    }
    ensure!(
        files.contains(Path::new(ground::MANIFEST)) || files.contains(Path::new("flake.nix")),
        "Expected forest.nix or flake.nix with forestGround"
    );
    let mut manifest = ground::eval::declaration_at(snapshot.path(), root)?;
    ground::lock::merge(snapshot.path(), &mut manifest)?;
    let trees = ground::entries(root, &manifest)?;
    for checkout in &trees {
        ensure!(
            checkout.pinned.is_some(),
            "Missing or stale ground.lock pin for {}",
            checkout.id
        );
    }
    check_trees(root, &files, &trees)?;
    if let Some(old) = current {
        check_trees(root, &files, &old.trees)?;
        check_trees(root, &old.files, &trees)?;
    }
    Ok(Revision { files, trees })
}

fn checkout(
    root: &Path,
    current: &Revision,
    reference: Option<&str>,
    apply: bool,
) -> Result<String> {
    let reference = reference
        .filter(|r| !r.is_empty() && !r.starts_with('-'))
        .context("Expected a Git revision")?;
    // A tag and a local branch can have the same name. Validate the commit
    // `switch` would actually use, not a tag selected by short-name DWIM.
    let branches = git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:strip=2) %(objectname)",
            "refs/heads",
        ],
    )?;
    let local = branches
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(name, _)| *name == reference);
    let resolved = match local {
        Some((_, oid)) => oid.to_owned(),
        None => git(
            root,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
        )?,
    };
    let target = resolved.trim();
    verify_revision(root, target, Some(current))?;
    if !apply {
        return Ok(format!(
            "Preview: checkout Ground {target} (trees stay in place)"
        ));
    }
    if local.is_some() {
        git(
            root,
            &["switch", "--no-guess", "--no-overwrite-ignore", reference],
        )?;
    } else {
        git(
            root,
            &["switch", "--detach", "--no-overwrite-ignore", target],
        )?;
    }
    Ok(format!(
        "Ground at {target}. Trees unchanged; inspect forest status --changed."
    ))
}

pub fn history(root: &Path, op: &str, apply: bool, reference: Option<&str>) -> Result<String> {
    ensure!(
        ground::manifest_file(root).is_some_and(
            |file| file == root.join(ground::MANIFEST) || file == root.join("flake.nix")
        ),
        "Expected a Ground with forest.nix or flake.nix"
    );
    let head = git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let current = verify_revision(root, head.trim(), None)?;
    if op == "log" {
        return Ok(git(
            root,
            &[
                "log",
                "--oneline",
                "--decorate",
                "--",
                ground::MANIFEST,
                "ground.lock",
                "flake.nix",
                "flake.lock",
                "trees",
                "modules",
            ],
        )?
        .trim_end()
        .to_owned());
    }
    ensure!(
        git(root, &["status", "--porcelain", "--untracked-files=normal"])?.is_empty(),
        "Commit or save Ground changes first"
    );
    checkout(root, &current, reference, apply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_regular_ground_blobs_and_module_trees_are_allowed() -> Result<()> {
        assert_eq!(blob("040000 tree abc       -\tmodules/sub")?, None);
        for path in [
            "forest.nix",
            "ground.lock",
            "flake.nix",
            "trees/a/x.nix",
            "modules/lib.nix",
        ] {
            let entry = format!("100644 blob abc      10\t{path}");
            assert_eq!(blob(&entry)?, Some((path, "abc", 10)));
        }
        for entry in [
            "120000 blob abc 10\tforest.nix",
            "100755 blob abc 10\tmodules/x.nix",
            "160000 commit abc -\ttrees/project.nix",
            "100644 blob abc 10\tmodules/../escape.nix",
            "100644 blob abc 10\ttrees/.Git/config.nix",
            "100644 blob abc 10\tmodules/data.json",
            "100644 blob abc 10\tother/x.nix",
            "040000 tree abc -\tproject",
        ] {
            assert!(blob(entry).is_err(), "{entry}");
        }
        Ok(())
    }

    #[test]
    fn revision_files_must_not_replace_or_enter_trees() {
        let files = HashSet::from([PathBuf::from("modules/app/main.nix")]);
        let check = |path: &str| {
            check_trees(
                Path::new("/work"),
                &files,
                &[Repository {
                    path: format!("/work/{path}"),
                    ..Repository::default()
                }],
            )
        };
        assert!(check("modules/app").is_err());
        assert!(check("modules/app/main.nix").is_err());
        assert!(check("modules/app/main.nix/src").is_err());
        assert!(check("modules/application").is_ok());
    }

    #[test]
    fn protect_ignored_files_and_orphaned_checkouts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let path = Path::new("trees/lib/module.nix");
        check_destination(root, path, false)?;
        fs::create_dir_all(root.join("trees/lib"))?;
        fs::write(root.join(path), "local")?;
        check_destination(root, path, true)?;
        assert!(check_destination(root, path, false).is_err());
        fs::create_dir(root.join("trees/lib/.git"))?;
        assert!(check_destination(root, Path::new("trees/lib/new.nix"), false).is_err());
        Ok(())
    }
}
