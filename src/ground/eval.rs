//! Nix evaluates declarations, never the editable repositories or their locks.
use super::{manifest_file, segment, trees, MANIFEST};
use crate::util::stat;
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

const LIMIT: u64 = 16 * 1024 * 1024;

// Give both entry points the same small source tree. In particular, path: must
// not upload an entire workspace (including ignored repositories) to the store.
fn snapshot(root: &Path, dest: &Path, flake: bool) -> Result<()> {
    let mut files = vec![PathBuf::from(MANIFEST)];
    if flake {
        files.extend([PathBuf::from("flake.nix"), PathBuf::from("flake.lock")]);
    }
    let mut pending = vec![PathBuf::from("trees"), PathBuf::from("modules")];
    while let Some(dir) = pending.pop() {
        let path = root.join(&dir);
        let Some(meta) = stat(&path)? else { continue };
        ensure!(
            meta.is_dir(),
            "Not a regular module directory: {}",
            path.display()
        );
        if stat(&path.join(".git"))?.is_some() {
            continue;
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let ty = entry.file_type()?;
            if ty.is_dir() {
                pending.push(dir.join(name));
            } else if entry.path().extension().is_some_and(|s| s == "nix") {
                files.push(dir.join(name));
            }
            ensure!(
                files.len() + pending.len() <= 1024,
                "Too many Ground modules"
            );
        }
    }
    let mut size = 0;
    for file in files {
        let src = root.join(&file);
        let Some(meta) = stat(&src)? else { continue };
        ensure!(meta.is_file(), "Unsafe Nix declaration: {}", src.display());
        size += meta.len();
        ensure!(size <= LIMIT, "Ground configuration exceeds 16 MiB");
        let target = dest.join(file);
        fs::create_dir_all(target.parent().unwrap())?;
        fs::copy(src, target)?;
    }
    Ok(())
}

fn nix() -> Command {
    let mut cmd = Command::new("nix");
    cmd.args([
        "eval",
        "--extra-experimental-features",
        "nix-command flakes",
        "--json",
        "--option",
        "allow-import-from-derivation",
        "false",
        "--option",
        "accept-flake-config",
        "false",
    ]);
    cmd
}

fn evaluate(cmd: &mut Command) -> Result<Value> {
    let result = cmd
        .output()
        .context("Cannot start nix eval; install Nix to read Forest declarations")?;
    ensure!(
        result.status.success(),
        "Nix evaluation failed: {}",
        String::from_utf8_lossy(&result.stderr).trim_end()
    );
    serde_json::from_slice(&result.stdout).context("Expected JSON from nix eval")
}

fn nixpkgs_lib() -> Result<PathBuf> {
    if let Some(path) = env::var_os("FOREST_NIXPKGS_LIB") {
        return Ok(fs::canonicalize(path)?);
    }
    let path = evaluate(nix().args([
        "--impure",
        "--expr",
        "builtins.findFile builtins.nixPath \"nixpkgs/lib\"",
    ]))
    .context("Use nix develop or set FOREST_NIXPKGS_LIB to the nixpkgs lib directory")?;
    Ok(fs::canonicalize(
        path.as_str().context("Invalid nixpkgs lib path")?,
    )?)
}

// Standalone modules don't need store writes, network access, a channel lookup
// in packaged builds or access to the caller's environment.
fn restricted(dir: &Path) -> Command {
    let mut cmd = nix();
    cmd.env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .env("NIX_PATH", "")
        .env("HOME", dir)
        .current_dir(dir)
        .args([
            "--store",
            "dummy://",
            "--impure",
            "--option",
            "restrict-eval",
            "true",
            "-I",
        ])
        .arg(format!("config={}", dir.display()));
    cmd
}

pub fn workspace(path: &Path) -> Result<Value> {
    ensure!(
        stat(path)?.is_some_and(|m| m.is_file() && m.len() <= LIMIT),
        "Invalid workspace file: {}",
        path.display()
    );
    let tmp = tempfile::tempdir()?;
    fs::copy(path, tmp.path().join(MANIFEST))?;
    evaluate(restricted(tmp.path()).args(["--expr", "import <config/forest.nix>"]))
}

pub fn declaration(root: &Path) -> Result<Value> {
    declaration_at(root, root)
}

// Historical declarations are read from a temporary Git snapshot, but their
// derived checkout paths must still point at the live Ground.
pub(crate) fn declaration_at(entry_dir: &Path, root: &Path) -> Result<Value> {
    let config = load_at(entry_dir, root)?;
    ensure!(
        config.get("ground").is_some(),
        "Expected a Ground declaration in forest.nix, not a workspace mapping"
    );
    Ok(config)
}

pub fn load(root: &Path) -> Result<Value> {
    load_at(root, root)
}

fn load_at(entry_dir: &Path, root: &Path) -> Result<Value> {
    let entry =
        manifest_file(entry_dir).context("Expected forest.nix or flake.nix with forestGround")?;
    let flake = entry == entry_dir.join("flake.nix");
    ensure!(
        flake || entry == entry_dir.join(MANIFEST),
        "Not a Nix Ground"
    );
    let tmp = tempfile::tempdir()?;
    snapshot(entry_dir, tmp.path(), flake)?;
    let mut config = if flake {
        evaluate(
            nix()
                .args([
                    "--no-update-lock-file",
                    "--no-write-lock-file",
                    "--option",
                    "pure-eval",
                    "true",
                ])
                .arg(format!("path:{}#forestGround", tmp.path().display())),
        )?
    } else {
        let lib = nixpkgs_lib()?;
        let modules = tempfile::tempdir()?;
        for (file, contents) in NIX_MODULES {
            let path = modules.path().join(file);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, contents)?;
        }
        // Restricted Nix evaluation hides environment variables.
        fs::write(tmp.path().join("root.json"), serde_json::to_vec(root)?)?;
        let mut cmd = restricted(tmp.path());
        cmd.arg("-I")
            .arg(format!("forest={}", modules.path().display()));
        cmd.arg("-I").arg(format!("nixpkgsLib={}", lib.display()));
        // Evaluate the entry once. A simple discovery mapping is not a Ground
        // module; do not let a failed module silently fall back to scanning Git.
        let mut result = evaluate(cmd.args([
            "--expr",
            r#"let
              entry = import <config/forest.nix>;
              mapping = builtins.isAttrs entry && builtins.all
                (key: builtins.elem key [ "source" "layout" "directories" ])
                (builtins.attrNames entry);
            in if mapping then { workspace = entry; } else {
              declaration = (import <forest/lib> { lib = import <nixpkgsLib>; }).makeGroundAt
                (builtins.fromJSON (builtins.readFile <config/root.json>)) entry;
            }"#,
        ]))?;
        if let Some(mapping) = result.get_mut("workspace") {
            crate::workspace::validate(mapping, false, &entry)?;
            return Ok(mapping.take());
        }
        result["declaration"].take()
    };
    if flake {
        fill_paths(&mut config, root)?;
    }
    validate_declaration(&config, &entry)?;
    super::validate_locations(root, &config)?;
    Ok(config)
}

// Pure flake outputs cannot know the host checkout directory. Only fill
// absent fields; explicit relative, null and unsafe paths still fail validation.
fn fill_paths(config: &mut Value, root: &Path) -> Result<()> {
    let root = root.to_str().context("Non-UTF8 Ground root")?;
    for (id, tree) in config["trees"]
        .as_object_mut()
        .context("Expected a trees mapping")?
    {
        let base = format!("{root}/{id}");
        let tree = tree.as_object_mut().context("Expected a Tree object")?;
        tree.entry("path")
            .or_insert_with(|| Value::String(format!("{base}/root")));
        let Some(leaves) = tree.get_mut("leaves") else {
            continue;
        };
        for (name, leaf) in leaves
            .as_object_mut()
            .context("Expected a leaves mapping")?
        {
            let base = format!("{base}/leaves/{name}");
            let leaf = leaf.as_object_mut().context("Expected a Leaf object")?;
            leaf.entry("path")
                .or_insert_with(|| Value::String(format!("{base}/repo")));
            let Some(worktrees) = leaf.get_mut("worktrees") else {
                continue;
            };
            for (name, wt) in worktrees
                .as_object_mut()
                .context("Expected a worktrees mapping")?
            {
                wt.as_object_mut()
                    .context("Expected a Worktree object")?
                    .entry("path")
                    .or_insert_with(|| Value::String(format!("{base}/worktrees/{name}")));
            }
        }
    }
    Ok(())
}

// Older deployed NixOS snapshots bypass the current Nix module.
// Preserve the old logical IDs so existing ground.lock pins still match.
fn normalize_snapshot(config: &mut Value) -> Result<()> {
    // Discard obsolete grouping metadata in previously deployed snapshots.
    let fields = config.as_object_mut().context("Invalid Ground snapshot")?;
    fields.shift_remove("tags");
    fields.shift_remove("tagOrder");
    let items = config["trees"]
        .as_object()
        .context("Expected a trees mapping")?;
    if config.get("repositories").is_none() && items.values().all(|v| v.get("projects").is_none()) {
        return Ok(());
    }
    let mut flat = serde_json::Map::new();
    let mut add = |id: String, tree: &Value| -> Result<()> {
        ensure!(!flat.contains_key(&id), "Duplicate tree ID: {id}");
        flat.insert(id, tree.clone());
        Ok(())
    };
    if let Some(repos) = config.get("repositories") {
        for (id, tree) in repos
            .as_object()
            .context("Expected a repositories mapping")?
        {
            ensure!(segment(id), "Invalid tree ID: {id}");
            add(id.clone(), tree)?;
        }
    }
    for (group, node) in items {
        let Some(projects) = node.get("projects") else {
            add(group.clone(), node)?;
            continue;
        };
        let projects = projects
            .as_object()
            .filter(|_| segment(group) && node.as_object().unwrap().len() == 1)
            .with_context(|| format!("Invalid legacy tree group: {group}"))?;
        for (project, node) in projects {
            let entries = node
                .as_object()
                .filter(|m| segment(project) && m.len() == 1)
                .and_then(|m| {
                    ["leaves", "branches", "checkouts"]
                        .iter()
                        .find_map(|k| m.get(*k))
                })
                .and_then(Value::as_object)
                .with_context(|| format!("Invalid legacy tree group: {group}/{project}"))?;
            for (name, tree) in entries {
                ensure!(segment(name), "Invalid tree ID: {group}/{project}/{name}");
                add(format!("{group}/{project}/{name}"), tree)?;
            }
        }
    }
    config.as_object_mut().unwrap().shift_remove("repositories");
    config["trees"] = Value::Object(flat);
    Ok(())
}

fn validate_declaration(config: &Value, entry: &Path) -> Result<()> {
    crate::workspace::validate(config, true, entry)?;
    ensure!(
        config["ground"].is_string(),
        "Expected forest.lib.makeGround output with a Ground name"
    );
    for (id, tree) in trees(config)? {
        ensure!(
            tree.get("commit").is_none(),
            "Unexpected declaration field for {id}; use rev or ground.lock for revisions"
        );
    }
    Ok(())
}

// Compatibility is confined to deployed snapshots, never fresh Nix declarations.
pub(crate) fn prepare_declaration(config: &mut Value, entry: &Path, root: &Path) -> Result<()> {
    normalize_snapshot(config)?;
    for (id, tree) in config["trees"].as_object_mut().unwrap() {
        if let Some(repo) = tree
            .as_object_mut()
            .and_then(|fields| fields.shift_remove("repo"))
        {
            ensure!(
                repo.as_str()
                    .is_some_and(|s| !s.trim().is_empty() && !s.contains(char::is_control)),
                "Invalid legacy repo for {id}"
            );
        }
        let fields = tree.as_object_mut().context("Invalid Tree snapshot")?;
        let path = fields
            .entry("path")
            .or_insert_with(|| Value::String(id.clone()));
        *path = Value::String(super::saved_path(
            root,
            path.as_str().context("Invalid Tree path")?,
        )?);
        if let Some(repo) = fields.get_mut("defaultRepo") {
            *repo = Value::String(super::saved_path(
                root,
                repo.as_str().context("Invalid defaultRepo")?,
            )?);
        }
        if let Some(leaves) = fields.get_mut("leaves").and_then(Value::as_object_mut) {
            for (leaf_id, leaf) in leaves {
                let path = leaf
                    .as_object_mut()
                    .context("Invalid Leaf snapshot")?
                    .entry("path")
                    .or_insert_with(|| Value::String(leaf_id.clone()));
                *path = Value::String(super::saved_path(
                    root,
                    path.as_str().context("Invalid Leaf path")?,
                )?);
            }
        }
    }
    validate_declaration(config, entry)?;
    super::validate_locations(root, config)?;
    Ok(())
}

// Cargo-installed binaries must also work after the source checkout is removed.
const NIX_MODULES: &[(&str, &str)] = &[
    ("lib/default.nix", include_str!("../../nix/lib/default.nix")),
    (
        "lib/validate.nix",
        include_str!("../../nix/lib/validate.nix"),
    ),
    (
        "modules/default.nix",
        include_str!("../../nix/modules/default.nix"),
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn snapshots_reject_inconsistent_repository_locations() {
        for spec in [
            json!({"location":"remote"}),
            json!({"location":"local", "remoteUrl":"git@host:repo.git"}),
            json!({"remoteUrl":"git@host:repo.git"}),
            json!({"location":"remote", "remoteUrl":"https://user:secret@host/repo"}),
            json!({"location":"remote", "remoteUrl":"https://host/repo?token=secret"}),
            json!({"location":"remote", "remoteUrl":false}),
            json!({"location":"unknown"}),
        ] {
            for tree in [spec.clone(), json!({"leaves":{"dev":spec}})] {
                let mut config = json!({"version":1,"ground":"demo","trees":{"app":tree}});
                assert!(prepare_declaration(
                    &mut config,
                    Path::new("snapshot.json"),
                    Path::new("/work")
                )
                .is_err());
            }
        }
    }

    #[test]
    fn snapshots_reject_invalid_visibility() {
        for value in [json!("internal"), json!(true), Value::Null] {
            for tree in [
                json!({"visibility":value}),
                json!({"leaves":{"dev":{"visibility":value}}}),
            ] {
                let mut config = json!({"version":1,"ground":"demo","trees":{"app":tree}});
                assert!(prepare_declaration(
                    &mut config,
                    Path::new("snapshot.json"),
                    Path::new("/work")
                )
                .is_err());
            }
        }
    }

    #[test]
    fn snapshots_preserve_project_versions_separately_from_the_schema() -> Result<()> {
        let entry = Path::new("snapshot.json");
        let root = Path::new("/work");
        let mut config = json!({"version":1, "ground":"demo", "trees":{"app":{
            "version":"1.0.0", "versionFile":"src/pkg.json", "versionField":"meta.version",
            "leaves":{"dev":{"version":"2.0.0"}, "plain":{}}
        }}});
        prepare_declaration(&mut config, entry, root)?;
        let app = &config["trees"]["app"];
        assert_eq!(config["version"], 1);
        assert_eq!(app["version"], "1.0.0");
        assert_eq!(app["versionFile"], "src/pkg.json");
        assert_eq!(app["versionField"], "meta.version");
        assert_eq!(
            app["leaves"]["dev"],
            json!({"path":"/work/dev", "version":"2.0.0"})
        );
        assert_eq!(app["leaves"]["plain"], json!({"path":"/work/plain"}));
        config["trees"]["app"]["leaves"]["dev"]["worktrees"] =
            json!({"test":{"path":"/work/test", "version":"1.0.0"}});
        assert!(prepare_declaration(&mut config, entry, root).is_err());
        Ok(())
    }

    #[test]
    fn legacy_snapshots_preserve_tree_ids_and_pins() -> Result<()> {
        for key in ["leaves", "branches", "checkouts"] {
            let mut config = json!({
                "version": 1, "ground": "demo",
                "repositories": {"app": {"repo":"/app", "ref":"HEAD"}},
                "trees": {"lib": {"projects": {"api": {(key): {
                    "dev": {"repo":"/api", "ref":"stable", "path":"old/api"}
                }}}}},
                "tags": {"all": ["*"]}, "tagOrder": ["all"], "directories": ["notes"]
            });
            assert!(trees(&config).is_err());
            prepare_declaration(&mut config, Path::new("snapshot.json"), Path::new("/work"))?;
            assert!(config.get("repositories").is_none());
            assert!(config.get("tags").is_none() && config.get("tagOrder").is_none());
            assert_eq!(
                config["trees"],
                json!({
                    "app": {"path":"/work/app", "ref":"HEAD"},
                    "lib/api/dev": {"ref":"stable", "path":"/work/old/api"}
                })
            );
            let lock = json!({"version": 1, "repositories": {
                "lib/api/dev": {"repo":"/api", "ref":"stable", "rev":"f".repeat(40)}
            }});
            crate::ground::lock::merge_value(&mut config, &lock)?;
            assert_eq!(config["trees"]["lib/api/dev"]["commit"], "f".repeat(40));
        }
        Ok(())
    }

    #[test]
    fn only_deployed_snapshots_accept_legacy_repo_strings() -> Result<()> {
        let mut config = json!({"version":1, "ground":"demo", "trees":{
            "app":{"repo":"github:owner/app", "path":"tools/app", "ref":"stable", "environment":"dev"}
        }});
        assert!(validate_declaration(&config, Path::new("flake.nix")).is_err());
        let entry = Path::new("snapshot.json");
        for invalid in [json!(false), Value::Null, json!(""), json!("/bad\npath")] {
            let mut snapshot = config.clone();
            snapshot["trees"]["app"]["repo"] = invalid;
            assert!(prepare_declaration(&mut snapshot, entry, Path::new("/work")).is_err());
        }
        prepare_declaration(&mut config, entry, Path::new("/work"))?;
        assert_eq!(
            config["trees"]["app"],
            json!({"path":"/work/tools/app", "ref":"stable", "environment":"dev"})
        );
        Ok(())
    }

    #[test]
    fn snapshots_reject_conflicts_and_invalid_declarations() {
        let tree = json!({"repo":"/api", "ref":"HEAD"});
        for items in [
            json!({"app": tree}),
            json!({"lib": {"projects":{}, "repo":"/lib", "ref":"HEAD"}}),
            json!({"lib": {"projects":{"api":{"leaves":{}, "branches":{}}}}}),
            json!({"lib": {"projects":{"api":{"leaves":{"dev":tree}}}}, "lib/api/dev":tree}),
            json!({"lib": {"repo":"/lib", "ref":null}}),
            json!({"lib": {"repo":"/lib", "ref":"HEAD", "commit":"a".repeat(40)}}),
        ] {
            let mut config = json!({"version":1, "ground":"demo", "trees":items,
                "repositories":{"app":{"repo":"/app", "ref":"HEAD"}}});
            assert!(
                prepare_declaration(&mut config, Path::new("snapshot.json"), Path::new("/work"))
                    .is_err(),
                "{items}"
            );
        }
    }
}
