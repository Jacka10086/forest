use super::{flag, opt, required, view};
use crate::{
    ground::{
        self, leaf,
        local::{self, Checkout, Settings, Store},
    },
    workspace,
};
use anyhow::{ensure, Context, Result};
use clap::ArgMatches;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

fn tree<'a>(manifest: &'a Value, id: &str) -> Result<&'a Value> {
    manifest["trees"]
        .get(id)
        .with_context(|| format!("Unknown tree: {id}"))
}

fn defaults(node: &Value) -> (&str, &str) {
    let repo = node["defaultRepo"]
        .as_str()
        .unwrap_or_else(|| node["path"].as_str().unwrap());
    (repo, node["defaultBranch"].as_str().unwrap_or("HEAD"))
}

fn checkout_path(root: &Path, id: &str, m: &ArgMatches) -> Result<String> {
    let path = match opt(m, "path") {
        Some(path) => path.to_owned(),
        None => root
            .join(id)
            .to_str()
            .context("Non-UTF8 Ground path")?
            .to_owned(),
    };
    ground::check_path(&path)?;
    Ok(path)
}

fn metadata(id: &str, child: &Checkout, spec: &Value) -> Value {
    let mut node = json!({"id":id, "tree":child.tree, "path":child.path, "type":"independent"});
    if let Some(leaf) = &child.leaf {
        node["leaf"] = json!(leaf);
        node["type"] = json!("worktree");
    } else {
        for (field, _) in view::LABELS {
            if let Some(value) = spec.get(field) {
                node[field] = value.clone();
            }
        }
    }
    node
}

fn info(root: &Path, mut manifest: Value, address: &str, kind: &str, json: bool) -> Result<String> {
    let registrations = Store::load()?.merge(root, &mut manifest)?;
    let id = registrations.resolve(address)?;
    let node = if let Some(child) = registrations.children.get(id) {
        ensure!(kind == "tree" || kind == child.kind(), "Not a {kind}: {id}");
        registrations.initialized(root, child)?;
        let mut node = metadata(
            registrations.display(id),
            child,
            view::repositories(&manifest)
                .get(child.path.as_str())
                .copied()
                .unwrap_or(&Value::Null),
        );
        node["ref"] = json!("HEAD");
        node["defaultBranch"] = json!(child.branch);
        node
    } else {
        ensure!(kind == "tree", "Not a {kind}: {id}");
        let mut node = tree(&manifest, id)?.clone();
        node["id"] = json!(id);
        node
    };
    if json {
        return Ok(serde_json::to_string_pretty(&node)?);
    }
    let id = registrations.display(id);
    let backend = node["type"].as_str().unwrap_or("standalone");
    let reference = node["ref"].as_str().unwrap_or("HEAD");
    let commit = node["commit"].as_str().unwrap_or("(unlocked)");
    let path = node["path"].as_str().context("Missing absolute path")?;
    let (repo, branch) = defaults(&node);
    let labels: String = view::LABELS
        .into_iter()
        .filter_map(|(key, label)| node[key].as_str().map(|v| format!("\n{label}: {v}")))
        .collect();
    Ok(format!("{id}{labels}\nPath: {path}\nType: {backend}\nRef: {reference}\nCommit: {commit}\nDefault repo: {repo}\nDefault branch: {branch}"))
}

#[derive(Serialize)]
struct CheckoutPlan {
    tree: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    leaf: Option<String>,
    #[serde(rename = "type")]
    kind: &'static str,
    id: String,
    path: String,
    branch: String,
    source: String,
    from: String,
    commit: String,
    applied: bool,
}

fn new_checkout(
    root: &Path,
    mut manifest: Value,
    parent: &str,
    worktree: bool,
    m: &ArgMatches,
    apply: bool,
    json: bool,
) -> Result<String> {
    let name = required(m, "name");
    ground::check_id(name)?;
    let branch = opt(m, "branch").unwrap_or(name);
    let plan = local::edit(
        apply,
        |store| {
            let mut view = manifest.clone();
            let registrations = store.merge(root, &mut view)?;
            let parent = registrations.resolve(parent)?;
            let (tree_id, source, base) = if worktree {
                let owner = registrations.leaf(parent)?;
                ensure!(
                    registrations.initialized(root, owner)?,
                    "Missing Leaf: {parent}"
                );
                (owner.tree.as_str(), owner.path.as_str(), "HEAD")
            } else {
                ensure!(
                    !registrations.children.contains_key(parent),
                    "Expected a source Tree: {parent}"
                );
                let node = tree(&view, parent)?;
                let (source, base) = defaults(node);
                if ground::submodule::declared(node) {
                    ground::submodule::checkout(root, source, node["commit"].as_str())?
                        .context("Uninitialized submodule source")?;
                }
                (parent, source, base)
            };
            let container = root.join(tree_id).join("leaves");
            let (id, path, source_leaf) = if worktree {
                let (_, leaf) = parent.split_once('#').context("Expected a scoped Leaf")?;
                let dir = container.join(leaf).join("worktrees");
                (
                    ground::worktree_key(tree_id, leaf, name),
                    checkout_path(&dir, name, m)?,
                    Some(leaf.to_owned()),
                )
            } else {
                (
                    ground::leaf_key(tree_id, name),
                    checkout_path(&container.join(name), "repo", m)?,
                    None,
                )
            };
            let settings = store.settings(root);
            ensure!(!settings.contains_key(&id), "Checkout already exists: {id}");
            settings.insert(
                id.clone(),
                Settings {
                    path: Some(path.clone()),
                    source_tree: Some(tree_id.into()),
                    source_leaf: source_leaf.clone(),
                    worktree_source: worktree.then(|| source.into()),
                    default_branch: Some(branch.into()),
                    ..Settings::default()
                },
            );
            // Validate the prospective registration against every declared and local path.
            let prospective = store.merge(root, &mut manifest).context(
                "Cannot register checkout; use --path for a non-overlapping destination",
            )?;
            let from = match opt(m, "from") {
                Some(from) => from,
                None if worktree && leaf::worktree::branch_tip(source, branch)?.is_some() => branch,
                None => base,
            };
            let commit = leaf::source_commit(root, source, from)?;
            Ok(CheckoutPlan {
                kind: if worktree { "worktree" } else { "independent" },
                tree: tree_id.into(),
                leaf: source_leaf,
                id: prospective.display(&id).into(),
                path,
                branch: branch.into(),
                source: source.into(),
                from: from.into(),
                commit,
                applied: apply,
            })
        },
        |plan| {
            if worktree {
                leaf::worktree::create(
                    root,
                    &plan.source,
                    Some(&plan.from),
                    &plan.path,
                    branch,
                    &plan.commit,
                    apply,
                )
            } else {
                leaf::create(
                    root,
                    &plan.source,
                    &plan.from,
                    &plan.path,
                    branch,
                    &plan.commit,
                    apply,
                )
            }
        },
    )?;
    if json {
        return Ok(serde_json::to_string_pretty(&plan)?);
    }
    let action = if apply { "Created" } else { "Preview" };
    let label = if worktree { "Worktree" } else { "Leaf" };
    Ok(format!(
        "{action}: {label} {} from {parent} ({} at {})\nPath: {}\nBranch: {branch}\nType: {}",
        plan.id, plan.from, plan.commit, plan.path, plan.kind
    ))
}

fn forget(
    root: &Path,
    manifest: &Value,
    address: &str,
    kind: &str,
    apply: bool,
    json: bool,
) -> Result<String> {
    let id = local::edit(
        apply,
        |store| store.forget(root, manifest, address, kind),
        |_| Ok(()),
    )?;
    Ok(if json {
        json!({"id":id,"applied":apply}).to_string()
    } else {
        format!(
            "{}: forget {id} (files kept)",
            if apply { "Applied" } else { "Preview" }
        )
    })
}

pub fn checkout_command(
    root: &Path,
    kind: &str,
    op: &str,
    target: Option<&str>,
    m: &ArgMatches,
    apply: bool,
    json: bool,
) -> Result<String> {
    let mut manifest = if op == "apply" {
        workspace::load_layout(root, None)?
    } else {
        workspace::load(root, None)?
    };
    ensure!(manifest.get("ground").is_some(), "Expected a Forest Ground");
    let worktree = kind == "worktree";
    match op {
        "info" => info(
            root,
            manifest,
            target.context("Expected a checkout")?,
            kind,
            json,
        ),
        "new" => new_checkout(
            root,
            manifest,
            target.context("Expected a parent")?,
            worktree,
            m,
            apply,
            json,
        ),
        "apply" => {
            let result = ground::apply(
                root,
                &manifest,
                None,
                ground::ApplyOptions {
                    write: apply,
                    ..Default::default()
                },
            )?;
            view::plan(&result, op, apply, json)
        }
        "forget" => forget(
            root,
            &manifest,
            target.context("Expected a checkout")?,
            kind,
            apply,
            json,
        ),
        "list" => {
            let registrations = Store::load()?.merge(root, &mut manifest)?;
            let target = target.map(|id| registrations.resolve(id)).transpose()?;
            if let Some(id) = target {
                if worktree {
                    registrations.leaf(id)?;
                } else {
                    ensure!(
                        !registrations.children.contains_key(id),
                        "Expected a Tree: {id}"
                    );
                }
            }
            let specs = view::repositories(&manifest);
            let mut rows = Vec::new();
            for (id, child) in &registrations.children {
                let parent = id
                    .split_once('*')
                    .map_or(child.tree.as_str(), |(leaf, _)| leaf);
                if child.kind() == kind && target.is_none_or(|t| t == parent) {
                    registrations.initialized(root, child)?;
                    rows.push((
                        registrations.display(id),
                        child,
                        specs
                            .get(child.path.as_str())
                            .copied()
                            .unwrap_or(&Value::Null),
                    ));
                }
            }
            rows.sort_by_key(|(id, _, _)| *id);
            if json {
                return Ok(serde_json::to_string_pretty(
                    &rows
                        .into_iter()
                        .map(|(id, child, spec)| metadata(id, child, spec))
                        .collect::<Vec<_>>(),
                )?);
            }
            let headers = if worktree {
                ["WORKTREE", "LEAF", "TREE", "PATH"]
            } else {
                ["LEAF", "TREE", "TYPE", "PATH"]
            };
            Ok(view::repository_table(
                headers,
                rows.into_iter().map(|(id, child, spec)| {
                    let (parent, detail) = match &child.leaf {
                        Some(leaf) => (leaf.clone(), child.tree.clone()),
                        None => (child.tree.clone(), "independent".into()),
                    };
                    ([id.to_owned(), parent, detail, child.path.clone()], spec)
                }),
            ))
        }
        _ => unreachable!(),
    }
}

pub fn run(
    root: &Path,
    op: &str,
    address: &str,
    m: &ArgMatches,
    apply: bool,
    json: bool,
) -> Result<String> {
    let mut manifest = workspace::load(root, None)?;
    ensure!(manifest.get("ground").is_some(), "Expected a Forest Ground");
    if op == "info" {
        return info(root, manifest, address, "tree", json);
    }
    let id = address;
    ground::check_id(id)?;
    let repo = opt(m, "repo");
    if let Some(repo) = repo {
        ground::check_path(repo)?;
    }
    let branch = opt(m, "branch");
    let reset = flag(m, "reset");
    let change = op == "add" || repo.is_some() || branch.is_some() || reset;
    if op == "forget" {
        return forget(root, &manifest, id, "tree", apply, json);
    }
    if change {
        local::edit(
            apply,
            |store| {
                let settings = store.settings(root);
                if op == "add" {
                    let path_buf = checkout_path(&root.join(id), "root", m)?;
                    let path = path_buf.as_str();
                    ensure!(!settings.contains_key(id), "Tree already configured: {id}");
                    ensure!(
                        Path::new(path).join(".git").is_dir(),
                        "Tree needs its own .git directory at {path}; use --path to specify another checkout or declare submodules in Nix"
                    );
                    leaf::source_commit(root, path, "HEAD")?;
                    settings.insert(
                        id.into(),
                        Settings {
                            path: Some(path.into()),
                            ..Settings::default()
                        },
                    );
                }
                let entry = settings.entry(id.into()).or_default();
                if reset {
                    entry.default_repo = None;
                    entry.default_branch = None;
                    if entry.path.is_none() {
                        settings.remove(id);
                    }
                } else {
                    if let Some(repo) = repo {
                        entry.default_repo = Some(repo.into());
                    }
                    if let Some(branch) = branch {
                        entry.default_branch = Some(branch.into());
                    }
                }
                let merged = store.merge(root, &mut manifest);
                if op == "add" {
                    merged.context(
                        "Cannot register Tree; use --path for a non-overlapping checkout",
                    )?;
                } else {
                    merged?;
                }
                let (source, from) = defaults(tree(&manifest, id)?);
                if !reset {
                    leaf::source_commit(root, source, from)?;
                }
                Ok(())
            },
            |_| Ok(()),
        )?;
    } else {
        Store::load()?.merge(root, &mut manifest)?;
    }
    let node = tree(&manifest, id)?;
    let (source, from) = defaults(node);
    let path = node["path"].as_str().context("Missing absolute path")?;
    if json {
        return Ok(serde_json::to_string_pretty(
            &json!({"id":id,"path":path,"defaultRepo":source,"defaultBranch":from,"applied":change && apply}),
        )?);
    }
    let action = if !change {
        ""
    } else if apply {
        "Saved: "
    } else {
        "Preview: "
    };
    Ok(format!(
        "{action}{id}\nPath: {path}\nDefault repo: {source}\nDefault branch: {from}"
    ))
}
