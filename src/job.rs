use crate::error::ForestError;
use crate::git::{git, status, submodule_config, Repository};
use crate::progress::Report;
use anyhow::{bail, ensure, Result};
use std::{path::Path, process::Stdio};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    task::JoinSet,
};

fn git_targets(selected: &[Repository]) -> Result<Vec<&Repository>> {
    let repos: Vec<_> = selected
        .iter()
        .filter(|repo| repo.kind != "directory")
        .collect();
    ensure!(
        !repos.is_empty() || selected.is_empty(),
        ForestError::NoGitTargets
    );
    Ok(repos)
}

async fn read_stream(stream: impl AsyncRead + Unpin, name: &'static str) -> Result<String> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    stream.take(LIMIT + 1).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() as u64 <= LIMIT, ForestError::OutputLimit(name));
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn run(cwd: &Path, argv: &[&str], env: Option<(&str, &str)>) -> Result<(String, String)> {
    let mut command = Command::new(argv[0]);
    if let Some((key, value)) = env {
        command.env(key, value);
    }
    let mut child = command
        .args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| ForestError::Spawn {
            program: argv[0].into(),
            source,
        })?;
    // Drain both pipes together and stop the child if either exceeds its own limit.
    let (stdout, stderr) = tokio::try_join!(
        read_stream(child.stdout.take().unwrap(), "stdout"),
        read_stream(child.stderr.take().unwrap(), "stderr"),
    )?;
    if !child.wait().await?.success() {
        bail!(ForestError::CommandFailed {
            command: argv.join(" "),
            stdout,
            stderr,
        });
    }
    Ok((stdout, stderr))
}

async fn run_one(cwd: &Path, initialized: bool, command: &[String]) -> Result<String> {
    ensure!(initialized, ForestError::Uninitialized);
    let (top, _) = run(
        cwd,
        &["git", "--no-optional-locks", "rev-parse", "--show-toplevel"],
        Some(("LC_ALL", "C")),
    )
    .await?;
    ensure!(
        Path::new(top.trim_end()) == cwd,
        ForestError::NotCheckoutRoot
    );
    let argv: Vec<_> = command.iter().map(String::as_str).collect();
    let (stdout, stderr) = run(cwd, &argv, None).await?;
    Ok((stdout + &stderr).trim_end().to_owned())
}

pub async fn batch(
    root: &Path,
    selected: &[Repository],
    jobs: usize,
    command: &[String],
    progress: impl Fn(usize, usize),
) -> Result<Report> {
    let repos = git_targets(selected)?;
    ensure!((1..=32).contains(&jobs), "Expected --jobs between 1 and 32");
    ensure!(
        !command.is_empty(),
        "Usage: forest exec [selectors] -- program [args...]"
    );
    let mut tasks = JoinSet::new();
    let total = repos.len();
    let mut completed = Vec::with_capacity(total);
    progress(0, total);
    for (index, repo) in repos.into_iter().enumerate() {
        let cwd = repo.checkout_path(root);
        let initialized = repo.initialized;
        let id = repo.id.clone();
        let argv = command.to_vec();
        tasks.spawn(async move {
            let result = run_one(&cwd, initialized, &argv).await;
            (index, id, result)
        });
        if tasks.len() == jobs {
            completed.push(tasks.join_next().await.unwrap()?);
            progress(completed.len(), total);
        }
    }
    while let Some(result) = tasks.join_next().await {
        completed.push(result?);
        progress(completed.len(), total);
    }
    Ok(Report::batch(completed))
}

fn inspect(root: &Path, repo: &Repository, issues: &mut Vec<String>) -> Result<()> {
    let state = status(root, repo)?.state;
    if state != "clean" {
        issues.push(state);
    }
    if repo.initialized {
        let cwd = repo.checkout_path(root);
        let top = git(&cwd, &["rev-parse", "--show-toplevel"])?;
        if Path::new(top.trim_end()) != cwd {
            issues.push("incorrect checkout root".into());
        }
    }
    Ok(())
}

pub fn doctor(root: &Path, repositories: &[Repository], all: bool, ground: bool) -> Result<Report> {
    // A managed root can live inside an unrelated Git superproject.
    let mut config = if ground {
        Default::default()
    } else {
        match submodule_config(root) {
            Ok(project) => project.config,
            Err(error) if ForestError::is_not_repository(&error) => Default::default(),
            Err(error) => return Err(error),
        }
    };
    let mut report = Report::default();
    for repo in repositories {
        if repo.kind == "directory" {
            let message = if repo.initialized {
                "directory"
            } else {
                "missing directory"
            };
            report.record(&repo.id, repo.initialized, message);
            continue;
        }
        let mut issues = Vec::new();
        if repo.kind == "submodule" {
            match config.shift_remove(&repo.path) {
                None => issues.push("missing .gitmodules entry".into()),
                Some(names) if names.len() > 1 => issues.push("duplicate .gitmodules path".into()),
                _ => (),
            }
        }
        let result = inspect(root, repo, &mut issues);
        report.check(&repo.id, issues, result);
    }
    if all {
        for id in config.keys() {
            report.record(id, false, "missing Git index link");
        }
    }
    Ok(report)
}
