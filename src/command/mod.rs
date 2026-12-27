mod address;
mod catalog;
mod history;
mod nix;
mod view;

use crate::{
    ground, job, layout, registry,
    workspace::{self, Scope},
};
use anyhow::{ensure, Context, Result};
use clap::ArgMatches;
use serde_json::{json, to_string_pretty};
use std::path::Path;

fn opt<'a>(m: &'a ArgMatches, key: &str) -> Option<&'a str> {
    m.try_get_one::<String>(key)
        .ok()
        .flatten()
        .map(String::as_str)
}
fn required<'a>(m: &'a ArgMatches, key: &str) -> &'a str {
    m.get_one::<String>(key).expect("required clap argument")
}
fn flag(m: &ArgMatches, key: &str) -> bool {
    m.try_get_one::<bool>(key)
        .ok()
        .flatten()
        .copied()
        .unwrap_or(false)
}
fn values(m: &ArgMatches, key: &str) -> Vec<String> {
    m.try_get_many::<String>(key)
        .ok()
        .flatten()
        .into_iter()
        .flatten()
        .cloned()
        .collect()
}

fn manage_ground(
    root: &Path,
    selectors: &[String],
    op: &str,
    m: &ArgMatches,
    apply: bool,
    json: bool,
) -> Result<String> {
    match op {
        "init" | "export" => {
            let dir = Path::new(required(m, "directory"));
            let name = opt(m, "name")
                .or_else(|| dir.file_name()?.to_str())
                .context("Expected Ground name")?;
            let manifest = if op == "init" {
                json!({"version":1,"ground":name,"trees":{}})
            } else {
                let (config, repos) =
                    workspace::select(root, opt(m, "config"), &[], Scope::Declared)?;
                ensure!(
                    config.get("ground").is_none(),
                    "Already a Ground; use forest ground lock"
                );
                ground::capture(name, root, &repos)?
            };
            ground::create(dir, manifest, opt(m, "flake"))
        }
        "log" | "checkout" => {
            ensure!(
                !registry::is_managed(root)?,
                "NixOS-managed Ground history belongs to the configuration repository"
            );
            history::history(root, op, apply, opt(m, "revision"))
        }
        _ => {
            let (config, repos) = workspace::select(root, None, selectors, Scope::Declared)?;
            ensure!(
                config.get("ground").is_some(),
                "Not a Ground; use forest ground export <directory>"
            );
            if op == "ground" {
                let trees = config["trees"].as_object().unwrap().len();
                if registry::is_managed(root)? {
                    let name = ground::name(&config)?;
                    return Ok(format!(
                        "{name}  {}\nNixOS-managed Ground (read-only declaration)\n{trees} trees",
                        root.display()
                    ));
                }
                let meta = ground::metadata(root, &config)?;
                return Ok(format!(
                    "{}  {}\nGit: {}  {}\n{trees} trees",
                    ground::name(&config)?,
                    root.display(),
                    meta["branch"].as_str().unwrap_or("(detached)"),
                    meta["commit"].as_str().unwrap_or("(initial)")
                ));
            }
            let lock_file = opt(m, "lock-file").map(Path::new);
            let update = op == "update";
            if registry::is_managed(root)? {
                let options = ground::lock::ManagedOptions {
                    apply,
                    update,
                    json,
                    lock_file,
                };
                ground::lock::run_managed(root, &config, &repos, options)
            } else {
                ensure!(
                    lock_file.is_none(),
                    "--lock-file is only for NixOS-managed Grounds"
                );
                ground::lock::run(root, &config, &repos, apply, update, json)
            }
        }
    }
}

/// Dispatch arguments validated by the matching `forest` binary's Clap parser.
/// This internal adapter returns the output and success flag, never an exit code.
pub async fn run(args: &ArgMatches) -> Result<(String, bool)> {
    let (mut cmd, mut m) = args.subcommand().unwrap();
    if cmd == "submodule" {
        (cmd, m) = m.subcommand().unwrap();
    }
    let (op, m) = m.subcommand().unwrap_or((cmd, m));
    let json = flag(args, "json");
    let apply = flag(m, "apply");
    ensure!(
        !apply || !flag(m, "dry-run"),
        "Choose either --dry-run or --apply"
    );
    if cmd == "grounds" {
        let grounds = registry::grounds()?;
        let output = if json {
            to_string_pretty(&grounds)?
        } else if grounds.is_empty() {
            "No registered Grounds".into()
        } else {
            grounds
                .iter()
                .map(|(k, v)| format!("{k}:  {v}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        return Ok((output, true));
    }
    let groups = address::targets(args, m, cmd)?;
    let target = groups.first().unwrap().1;
    let root = &target.root;
    let selectors = &target.selectors;
    let id = selectors.first().map(String::as_str);
    let output = match cmd {
        "ground" | "lock" | "update" => manage_ground(root, selectors, op, m, apply, json)?,
        "version" => view::plan(
            &crate::version::sync(root, selectors, apply)?,
            cmd,
            apply,
            json,
        )?,
        "eval" => match registry::managed(root)? {
            Some(snapshot) => to_string_pretty(&snapshot.declaration)?,
            None => to_string_pretty(&ground::eval::declaration(root)?)?,
        },
        "env" | "shell" | "run" | "nix" => nix::run(
            root,
            cmd,
            id,
            opt(m, "flake"),
            &values(m, "program"),
            json,
            flag(m, "dry-run"),
        )?,
        "leaf" | "worktree" => catalog::checkout_command(root, cmd, op, id, m, apply, json)?,
        "tree" if !matches!(op, "tree" | "list") => {
            catalog::run(root, op, id.context("Expected a Tree ID")?, m, apply, json)?
        }
        "init" | "import" => workspace::init(root, cmd == "import")?,
        "move" => {
            ensure!(
                !registry::is_managed(root)?,
                "Cannot move submodules in a NixOS-managed Ground"
            );
            let from = required(m, "from");
            let to = required(m, "to");
            layout::move_all(
                root,
                &[layout::Move {
                    from: from.into(),
                    to: to.into(),
                }],
                apply,
            )?;
            format!(
                "{}: {from} -> {to}",
                if apply { "Staged" } else { "Preview" }
            )
        }
        _ => {
            let cmd = if cmd == "tree" { "trees" } else { cmd };
            let scope = match cmd {
                "scan" => Scope::Scan,
                "plan" | "apply" => Scope::Reconcile,
                _ => Scope::Interactive,
            };
            let mut selections = if groups.len() > 1 {
                address::combined(&groups, opt(m, "config"))?
            } else {
                vec![workspace::select(root, opt(m, "config"), selectors, scope)?]
            };
            if cmd == "trees" {
                return Ok((view::trees(root, &selections, json)?, true));
            }
            let (config, repos) = if selections.len() == 1 {
                selections.pop().unwrap()
            } else {
                let repos = selections
                    .into_iter()
                    .flat_map(|(_, repos)| repos)
                    .collect();
                (serde_json::Value::Null, repos)
            };
            match cmd {
                "exec" => {
                    let program = values(m, "program");
                    return job::batch(
                        root,
                        &repos,
                        *m.get_one::<usize>("jobs").unwrap(),
                        &program,
                        crate::progress::counter(cmd, json),
                    )
                    .await?
                    .render(json);
                }
                "doctor" => {
                    return job::doctor(
                        root,
                        &repos,
                        selectors.is_empty(),
                        config.get("ground").is_some(),
                    )?
                    .render(json)
                }
                "status" => return view::status(root, &repos, flag(m, "changed"), json),
                "plan" | "apply" if config.get("ground").is_some() => {
                    let options = ground::ApplyOptions {
                        write: apply,
                        plan: cmd == "plan",
                        require_clean: flag(m, "require-clean"),
                        filtered: !selectors.is_empty(),
                    };
                    let result = ground::apply(root, &config, Some(&repos), options)?;
                    view::plan(&result, cmd, apply, json)?
                }
                "plan" | "apply" => {
                    ensure!(
                        !flag(m, "require-clean"),
                        "--require-clean requires a Ground"
                    );
                    let moves = layout::plan(&repos);
                    if cmd == "apply" {
                        layout::move_all(root, &moves, apply)?;
                    }
                    if json && cmd == "plan" {
                        to_string_pretty(&moves)?
                    } else if json {
                        to_string_pretty(&json!({"applied":apply,"moves":moves}))?
                    } else {
                        let title = if cmd == "plan" {
                            "Preview only"
                        } else if apply {
                            "Staged"
                        } else {
                            "Preview"
                        };
                        let mut lines = vec![format!("{title}: {} path changes", moves.len())];
                        lines.extend(moves.iter().map(|m| format!("{} -> {}", m.from, m.to)));
                        lines.join("\n")
                    }
                }
                _ => view::render(cmd, root, &repos, selectors, json)?,
            }
        }
    };
    Ok((output, true))
}
