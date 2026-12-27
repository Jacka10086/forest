//! Route parsed resource arguments, never flags, file paths or the program after `--`.
use super::{opt, values};
use crate::{
    git::Repository,
    registry,
    workspace::{self, Scope},
};
use anyhow::{ensure, Context, Result};
use clap::ArgMatches;
use indexmap::IndexMap;
use serde_json::Value;
use std::path::PathBuf;

pub(super) struct Target {
    pub root: PathBuf,
    pub selectors: Vec<String>,
}

fn named(name: &str) -> Result<PathBuf> {
    ensure!(registry::valid_alias(name), "Invalid Ground name: {name}");
    workspace::root(Some(&format!("@{name}")))
}

pub(super) fn targets(
    args: &ArgMatches,
    m: &ArgMatches,
    cmd: &str,
) -> Result<IndexMap<String, Target>> {
    let root = opt(args, "root");
    let ground = opt(args, "ground-name");
    ensure!(root.is_none() || ground.is_none(), "Choose either -C or -G");
    let mut selectors = values(m, "selectors");
    let single = opt(m, "id")
        .or_else(|| opt(m, "tree"))
        .or_else(|| opt(m, "source"));
    if let Some(id) = single {
        selectors.push(id.to_owned());
    }
    let mut groups: IndexMap<String, Vec<String>> = IndexMap::new();
    let qualified = selectors.iter().any(|s| s.contains(':'));
    if qualified {
        ensure!(
            root.is_none() && ground.is_none(),
            "Choose -C, -G or a qualified address, not both"
        );
        for selector in selectors {
            let (name, id) = selector
                .split_once(':')
                .context("Qualify every selector when using Ground addresses")?;
            ensure!(!id.contains(':'), "Invalid address: {selector}");
            let group = groups.entry(name.to_owned()).or_default();
            ensure!(
                (!id.is_empty() || group.is_empty()) && group.first().is_none_or(|s| !s.is_empty()),
                "Do not mix a whole Ground and individual selectors for {name}"
            );
            group.push(id.to_owned());
        }
    } else {
        groups.insert(ground.unwrap_or_default().to_owned(), selectors);
    }
    ensure!(
        groups.len() == 1 || matches!(cmd, "status" | "list" | "trees" | "tree" | "exec"),
        "This command requires a single Ground"
    );
    groups
        .into_iter()
        .map(|(name, mut ids)| {
            let root = if !qualified && ground.is_none() {
                workspace::root(root.or_else(|| matches!(cmd, "init" | "import").then_some(".")))?
            } else {
                named(&name)?
            };
            if qualified && ids.first().is_some_and(String::is_empty) {
                ensure!(
                    opt(m, "id").is_none() && opt(m, "name").is_none(),
                    "Expected a checkout ID after ':'"
                );
                ids.clear();
            }
            Ok((
                name,
                Target {
                    root,
                    selectors: ids,
                },
            ))
        })
        .collect()
}

// Resolve every selection before starting jobs and use a single concurrency budget.
pub(super) fn combined(
    groups: &IndexMap<String, Target>,
    config: Option<&str>,
) -> Result<Vec<(Value, Vec<Repository>)>> {
    ensure!(config.is_none(), "--config requires a single Ground");
    let mut result = Vec::new();
    let mut paths = std::collections::HashSet::new();
    for (name, target) in groups {
        let (manifest, mut repos) =
            workspace::select(&target.root, None, &target.selectors, Scope::Interactive)?;
        for repo in &mut repos {
            let path = repo.checkout_path(&target.root);
            ensure!(
                paths.insert(path.clone()),
                "Duplicate checkout across Grounds: {}",
                path.display()
            );
            repo.path = path.to_str().context("Non-UTF8 checkout path")?.to_owned();
            repo.id = format!("{name}:{}", repo.id);
        }
        result.push((manifest, repos));
    }
    Ok(result)
}
