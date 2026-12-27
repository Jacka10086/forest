use crate::{error::ForestError, util::stat};
use anyhow::{bail, ensure, Context, Result};
use indexmap::IndexMap;
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, Default, Serialize)]
pub struct Repository {
    pub id: String,
    pub path: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<String>,
    pub initialized: bool,
}

impl Repository {
    // Only discovery, submodule layout and plain directories use workspace-relative paths.
    pub fn checkout_path(&self, root: &Path) -> PathBuf {
        root.join(&self.path)
    }
}

pub fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    for name in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_SHALLOW_FILE",
    ] {
        command.env_remove(name);
    }
    run_git(command, cwd, args)
}

// A new checkout must not inherit the caller's Git hooks, filters or object store.
pub fn git_isolated(cwd: &Path, args: &[&str]) -> Result<String> {
    run_git(isolated_command(), cwd, args)
}

fn isolated_command() -> Command {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    command
}

// Take Git's own index.lock before the final checks. Updating a private copy
// preserves unrelated staged paths and prevents a competing add from being lost.
pub fn stage_gitlinks(
    parent: &Path,
    specs: &[String],
    verify: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let dir = git_isolated(parent, &["rev-parse", "--absolute-git-dir"])?;
    let dir = Path::new(dir.trim_end());
    let index = dir.join("index");
    ensure!(
        stat(&index)?.is_some_and(|m| m.is_file()),
        "Missing superproject index"
    );
    let lock = dir.join("index.lock");
    let mut file = fs::File::create_new(&lock).context("Cannot lock superproject index; retry")?;
    let lock = tempfile::TempPath::try_from_path(lock)?;
    let mut original = fs::File::open(&index)?;
    std::io::copy(&mut original, &mut file)?;
    file.set_permissions(original.metadata()?.permissions())?;
    drop(file);
    let mut args = vec!["update-index"];
    for spec in specs {
        args.extend(["--cacheinfo", spec]);
    }
    let mut cmd = isolated_command();
    cmd.env("GIT_INDEX_FILE", &lock);
    run_git(cmd, parent, &args)?;
    verify()?;
    lock.persist(index)?;
    Ok(())
}

fn run_git(mut command: Command, cwd: &Path, args: &[&str]) -> Result<String> {
    let out = command
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .output()
        .with_context(|| format!("Cannot run git in {}", cwd.display()))?;
    if !out.status.success() {
        bail!(ForestError::Git {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        });
    }
    Ok(String::from_utf8(out.stdout)?)
}

pub struct SubmoduleConfig {
    pub parent: PathBuf,
    pub config: IndexMap<String, Vec<String>>,
}

// A git mv changes the configured path but not the submodule section name.
pub fn submodule_config(root: &Path) -> Result<SubmoduleConfig> {
    let parent = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?.trim_end());
    let prefix = git(root, &["rev-parse", "--show-prefix"])?
        .trim_end()
        .to_owned();
    let mut config: IndexMap<String, Vec<String>> = IndexMap::new();
    let file = parent.join(".gitmodules");
    if let Some(m) = stat(&file)? {
        ensure!(m.is_file(), "Not a regular file: {}", file.display());
        let raw = git(&parent, &["config", "-z", "-f", ".gitmodules", "--list"])?;
        let fields = raw
            .split_terminator('\0')
            .filter_map(|line| line.strip_prefix("submodule.")?.split_once('\n'));
        for (key, value) in fields {
            let Some(name) = key.strip_suffix(".path") else {
                continue;
            };
            if let Some(path) = value.strip_prefix(&prefix) {
                config
                    .entry(path.to_owned())
                    .or_default()
                    .push(name.to_owned());
            }
        }
    }
    Ok(SubmoduleConfig { parent, config })
}

pub fn gitlinks(root: &Path, required: bool) -> Result<IndexMap<String, String>> {
    let mut links = IndexMap::new();
    let raw = match git(root, &["ls-files", "--stage", "-z", "--", "."]) {
        Ok(raw) => raw,
        Err(e) if !required && ForestError::is_not_repository(&e) => return Ok(links),
        Err(e) => return Err(e),
    };
    for line in raw
        .split_terminator('\0')
        .filter_map(|s| s.strip_prefix("160000 "))
    {
        let (info, path) = line.split_once('\t').context("Invalid gitlink")?;
        let (commit, stage) = info.split_once(' ').context("Missing gitlink stage")?;
        ensure!(stage == "0", "Unmerged submodule: {path}");
        links.insert(path.into(), commit.into());
    }
    Ok(links)
}

pub fn discover(root: &Path, only_submodules: bool) -> Result<Vec<Repository>> {
    let links = gitlinks(root, only_submodules)?;
    let mut repos = Vec::new();
    for (path, pinned) in &links {
        let mut dir = root.to_owned();
        let mut initialized = true;
        for part in path.split('/').chain([".git"]) {
            dir.push(part);
            if !stat(&dir)?.is_some_and(|m| m.is_dir() || (part == ".git" && m.is_file())) {
                initialized = false;
                break;
            }
        }
        repos.push(Repository {
            id: path.clone(),
            path: path.clone(),
            pinned: Some(pinned.clone()),
            initialized,
            kind: "submodule".into(),
        });
    }
    if only_submodules {
        return Ok(repos);
    }
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for child in fs::read_dir(dir)? {
            let child = child?;
            if !child.file_type()?.is_dir() {
                continue;
            }
            let name = child.file_name();
            let name = name.to_str().context("Non-UTF8 directory name")?;
            if name.starts_with('.')
                || matches!(
                    name,
                    "node_modules" | "vendor" | "build" | "dist" | "target"
                )
            {
                continue;
            }
            let dir = child.path();
            let path = dir
                .strip_prefix(root)?
                .to_str()
                .context("Non-UTF8 repository path")?;
            if links.contains_key(path) {
                continue;
            }
            let marker = dir.join(".git");
            let Some(m) = stat(&marker)? else {
                pending.push(dir);
                continue;
            };
            if !(m.is_file() || m.is_dir()) {
                continue;
            }
            let linked = m.is_file()
                && fs::read_to_string(marker)?
                    .replace('\\', "/")
                    .contains("/worktrees/");
            repos.push(Repository {
                id: path.into(),
                path: path.into(),
                kind: if linked { "worktree" } else { "git" }.into(),
                initialized: true,
                ..Default::default()
            });
        }
    }
    Ok(repos)
}

#[derive(Serialize)]
pub struct Status {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

pub fn status(root: &Path, repo: &Repository) -> Result<Status> {
    if !repo.initialized || repo.kind == "directory" {
        let state = if repo.initialized {
            "directory"
        } else if repo.kind == "directory" {
            "missing"
        } else {
            "uninitialized"
        };
        return Ok(Status {
            state: state.into(),
            commit: None,
            branch: None,
        });
    }
    let raw = git(
        &repo.checkout_path(root),
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "--no-ahead-behind",
            "-z",
            "--untracked-files=normal",
        ],
    )?;
    let mut branch = None;
    let mut commit = None;
    let mut flags = Vec::new();
    for line in raw.split_terminator('\0') {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            branch = Some(head.into());
        } else if let Some(oid) = line.strip_prefix("# branch.oid ") {
            if oid != "(initial)" {
                commit = Some(oid.into());
            }
        } else if !line.starts_with("# ") {
            flags.push("dirty");
            break;
        }
    }
    if repo.kind == "tree" && repo.pinned.is_none() {
        flags.push("unlocked");
    } else if repo.pinned.is_some() && repo.pinned != commit {
        flags.push("unpinned");
    }
    if flags.is_empty() {
        flags.push("clean");
    }
    Ok(Status {
        state: flags.join(","),
        branch,
        commit,
    })
}
