use crate::{
    git::{self, Repository},
    Action, Plan,
};
use anyhow::{ensure, Result};
use serde::Serialize;
use serde_json::{to_string_pretty, Value};
use std::{collections::HashMap, path::Path};

pub(super) fn plan(report: &Plan, command: &str, write: bool, json: bool) -> Result<String> {
    if json {
        return Ok(if command == "plan" {
            to_string_pretty(report)?
        } else {
            to_string_pretty(&serde_json::json!({"applied":write,"changes":report.changes}))?
        });
    }
    let prefix = if write { "Applied" } else { "Preview" };
    let noun = if command == "version" {
        "version changes"
    } else {
        "changes"
    };
    let mut lines = vec![format!("{prefix}: {} {noun}", report.changes.len())];
    for change in &report.changes {
        let path = change.path.display();
        let id = &change.id;
        lines.push(match &change.action {
            Action::Trash { to, .. } => format!("trash {path} -> {}", to.display()),
            Action::Move { from, .. } => format!("move {} -> {path}", from.display()),
            Action::Rebind { .. } => format!("rebind {path}"),
            Action::Remove { .. } => format!("remove {path}"),
            Action::Retain => format!("retain {path}"),
            Action::Version { from, to, files } => {
                format!("version {id}: {from} -> {to} ({})", files.join(", "))
            }
            Action::Create { branch, commit, .. } => {
                format!("create {id} at {path} on {branch} ({commit})")
            }
            Action::Update { to, .. } => format!("update {path} -> {to}"),
        });
    }
    Ok(lines.join("\n"))
}

// Checkout paths are unique within a Ground, even when Leaf display IDs are shortened.
pub(super) fn repositories(manifest: &Value) -> HashMap<&str, &Value> {
    let mut repos = HashMap::new();
    if let Some(trees) = manifest["trees"].as_object() {
        for tree in trees.values() {
            let leaves = tree["leaves"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.values());
            for node in std::iter::once(tree).chain(leaves) {
                if let Some(path) = node["path"].as_str() {
                    repos.insert(path, node);
                }
            }
        }
    }
    repos
}

pub(super) fn labels(spec: &Value) -> Value {
    Value::Object(
        LABELS
            .into_iter()
            .filter_map(|(key, _)| spec.get(key).map(|value| (key.to_owned(), value.clone())))
            .collect(),
    )
}

pub(super) const LABELS: [(&str, &str); 4] = [
    ("version", "Version"),
    ("visibility", "Visibility"),
    ("location", "Location"),
    ("remoteUrl", "Remote URL"),
];

// Only show columns declared by at least one selected repository.
pub(super) fn repository_table<'a, const N: usize>(
    headers: [&str; N],
    rows: impl Iterator<Item = ([String; N], &'a Value)>,
) -> String {
    let rows: Vec<_> = rows.collect();
    let labels: Vec<_> = LABELS
        .into_iter()
        .filter(|(key, _)| rows.iter().any(|(_, spec)| spec[*key].is_string()))
        .collect();
    let mut headers = Vec::from(headers.map(str::to_owned));
    headers.extend(labels.iter().map(|(_, name)| name.to_uppercase()));
    render_table(
        headers,
        rows.into_iter().map(|(row, spec)| {
            let mut cells = Vec::from(row);
            cells.extend(
                labels
                    .iter()
                    .map(|(key, _)| spec[*key].as_str().unwrap_or("-").to_owned()),
            );
            cells
        }),
    )
}

pub(super) fn table<const N: usize>(
    headers: [&str; N],
    rows: impl Iterator<Item = [String; N]>,
) -> String {
    render_table(Vec::from(headers.map(str::to_owned)), rows.map(Vec::from))
}

fn render_table(headers: Vec<String>, rows: impl Iterator<Item = Vec<String>>) -> String {
    let mut widths = vec![0; headers.len()];
    let rows: Vec<_> = std::iter::once(headers).chain(rows).collect();
    for row in &rows {
        for (i, v) in row.iter().enumerate() {
            widths[i] = widths[i].max(v.chars().count());
        }
    }
    rows.iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .filter(|(i, _)| widths[*i] != 0)
                .map(|(i, v)| format!("{v:<width$}", width = widths[i]))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn status(
    root: &Path,
    repos: &[Repository],
    changed: bool,
    json: bool,
) -> Result<(String, bool)> {
    #[derive(Serialize)]
    struct Row<'a> {
        #[serde(flatten)]
        repo: &'a Repository,
        #[serde(flatten)]
        status: git::Status,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    }
    let mut rows = Vec::new();
    for repo in repos {
        let (status, error) = match git::status(root, repo) {
            Ok(info) if changed && matches!(info.state.as_str(), "clean" | "directory") => continue,
            Ok(info) => (info, None),
            Err(e) => (
                git::Status {
                    state: "error".into(),
                    branch: None,
                    commit: None,
                },
                Some(e.to_string()),
            ),
        };
        rows.push(Row {
            repo,
            status,
            error,
        });
    }
    let out = if json {
        to_string_pretty(&rows)?
    } else if changed && rows.is_empty() {
        "No changes".into()
    } else {
        table(
            ["PATH", "GIT REF", "COMMIT", "STATE"],
            rows.iter().map(|r| {
                [
                    r.repo.id.clone(),
                    r.status.branch.as_deref().unwrap_or("-").into(),
                    r.status
                        .commit
                        .as_deref()
                        .unwrap_or("-")
                        .chars()
                        .take(8)
                        .collect(),
                    r.error.as_ref().unwrap_or(&r.status.state).clone(),
                ]
            }),
        )
    };
    Ok((out, rows.iter().all(|row| row.error.is_none())))
}

pub(super) fn trees(
    root: &Path,
    selections: &[(Value, Vec<Repository>)],
    json: bool,
) -> Result<String> {
    #[derive(Serialize)]
    struct Row<'a> {
        id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
        path: &'a str,
        #[serde(flatten)]
        labels: Value,
    }
    let mut rows = Vec::new();
    for (manifest, repos) in selections {
        let specs = repositories(manifest);
        for r in repos.iter().filter(|r| r.kind != "directory") {
            let spec = specs.get(r.path.as_str()).copied().unwrap_or(&Value::Null);
            let commit = if r.kind != "tree" && r.initialized {
                git::status(root, r)?.commit
            } else {
                r.pinned.clone()
            };
            rows.push(Row {
                id: &r.id,
                commit,
                path: &r.path,
                labels: labels(spec),
            });
        }
    }
    if json {
        return Ok(to_string_pretty(&rows)?);
    }
    Ok(repository_table(
        ["TREE", "PATH", "PIN"],
        rows.iter().map(|r| {
            let pin = r
                .commit
                .as_deref()
                .unwrap_or("-")
                .chars()
                .take(12)
                .collect();
            ([r.id.into(), r.path.into(), pin], &r.labels)
        }),
    ))
}

pub fn render(
    cmd: &str,
    root: &Path,
    repos: &[Repository],
    selectors: &[String],
    json: bool,
) -> Result<String> {
    match cmd {
        "path" => {
            let mut path = root.to_owned();
            if !selectors.is_empty() {
                ensure!(
                    repos.len() == 1,
                    "Expected one tree, matched {}. Try forest list.",
                    repos.len()
                );
                ensure!(repos[0].initialized, "Path unavailable: {}", repos[0].path);
                path = repos[0].checkout_path(root);
            }
            if json {
                Ok(serde_json::to_string(&path)?)
            } else {
                Ok(path.display().to_string())
            }
        }
        _ if json => Ok(to_string_pretty(repos)?),
        _ => Ok(table(
            ["ID", "KIND", "PATH"],
            repos
                .iter()
                .map(|r| [r.id.clone(), r.kind.clone(), r.path.clone()]),
        )),
    }
}
