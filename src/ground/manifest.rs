use super::{lock, name, normalize_absolute, trees, MANIFEST};
use crate::{git::git, util::stat};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

pub fn manifest_file(root: &Path) -> Option<PathBuf> {
    let flake = root.join("flake.nix");
    // A project's unrelated development flake must not hide its parent Ground.
    if flake
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 16 * 1024 * 1024)
        && fs::read_to_string(&flake).is_ok_and(|text| text.contains("forestGround"))
    {
        return Some(flake);
    }
    [MANIFEST, "ground.yaml", "forest.yaml"]
        .into_iter()
        .map(|file| root.join(file))
        .find(|path| path.symlink_metadata().is_ok())
}

pub(crate) fn check_root(root: &Path) -> Result<()> {
    ensure!(
        stat(&root.join(".git"))?.is_some_and(|m| m.is_dir())
            && Path::new(git(root, &["rev-parse", "--show-toplevel"])?.trim_end()) == root,
        "A Ground requires its own Git repository at the root"
    );
    Ok(())
}

pub fn metadata(root: &Path, manifest: &Value) -> Result<Value> {
    let name = name(manifest)?;
    let refs = git(
        root,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=no",
            "--ignore-submodules=all",
        ],
    )?;
    let field = |prefix: &str| {
        refs.lines()
            .find_map(|s| s.strip_prefix(prefix))
            .filter(|s| !s.is_empty())
            .context("Cannot read Ground HEAD")
    };
    let branch = field("# branch.head ")?;
    let commit = field("# branch.oid ")?;
    Ok(json!({
        "name": name,
        "branch": (branch != "(detached)").then_some(branch),
        "commit": (commit != "(initial)").then_some(commit),
    }))
}

pub fn create(target: &Path, manifest: Value, flake: Option<&str>) -> Result<String> {
    let root = normalize_absolute(&std::env::current_dir()?.join(target));
    ensure!(
        !crate::registry::is_managed(&root)?,
        "Cannot initialize a standalone Ground over a NixOS-managed directory"
    );
    ensure!(
        flake.is_none_or(|s| !s.is_empty()),
        "Expected a Forest flake URL"
    );
    let items = trees(&manifest)?;
    if let Some(entry) = stat(&root)? {
        ensure!(
            entry.is_dir() && fs::read_dir(&root)?.next().is_none(),
            "Ground directory must be empty: {}",
            root.display()
        );
    }
    let declaration = render(&manifest)?;
    fs::create_dir_all(&root)?;
    git(&root, &["init", "-q", "-b", "main"])?;
    let ignore = "/*\n!/.gitignore\n!/forest.nix\n!/ground.lock\n!/flake.nix\n!/flake.lock\n!/trees/\n!/modules/\n/trees/**\n/modules/**\n!/trees/**/\n!/modules/**/\n!/trees/**/*.nix\n!/modules/**/*.nix\n";
    File::create_new(root.join(".gitignore"))?.write_all(ignore.as_bytes())?;
    let path = root.join(MANIFEST);
    File::create_new(&path)?.write_all(declaration.as_bytes())?;
    lock::write_initial(&root, &manifest)?;
    let mut stage = vec!["add", "--", MANIFEST, "ground.lock", ".gitignore"];
    if let Some(input) = flake {
        let template = format!("{{\n  inputs.forest.url = {};\n  outputs = {{ forest, ... }}: {{\n    forestGround = forest.lib.makeGround ./forest.nix;\n  }};\n}}\n",quote(input));
        File::create_new(root.join("flake.nix"))?.write_all(template.as_bytes())?;
        stage.push("flake.nix");
    }
    git(&root, &stage)?;
    Ok(format!(
        "Ground {}: {} trees, {} directory references\n{} (staged, not committed){}",
        name(&manifest)?,
        items.len(),
        manifest["directories"].as_array().map_or(0, Vec::len),
        path.display(),
        if flake.is_some() {
            "\nRun nix flake lock in the new Ground before evaluating it."
        } else {
            ""
        }
    ))
}

fn quote(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace("${", "\\${")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t")
    )
}

fn render_checkout(out: &mut String, key: &str, checkout: &Value) -> std::fmt::Result {
    use std::fmt::Write;
    for field in [
        "ref",
        "path",
        "environment",
        "branch",
        "location",
        "remoteUrl",
        "visibility",
        "version",
        "versionFile",
        "versionField",
    ] {
        if let Some(value) = checkout[field].as_str() {
            writeln!(out, "  {key}.{field} = {};", quote(value))?;
        }
    }
    for kind in ["leaves", "worktrees"] {
        if let Some(children) = checkout[kind].as_object() {
            for (id, child) in children {
                render_checkout(out, &format!("{key}.{kind}.{}", quote(id)), child)?;
            }
        }
    }
    Ok(())
}

// Only emit fresh templates. Never try to round-trip a user's Nix expression.
fn render(manifest: &Value) -> Result<String> {
    use std::fmt::Write;
    let mut out = format!("{{\n  meta.name = {};\n", quote(name(manifest)?));
    for (id, tree) in trees(manifest)? {
        render_checkout(&mut out, &format!("trees.{}", quote(&id)), &tree)?;
    }
    if let Some(dirs) = manifest.get("directories") {
        writeln!(out, "  directories = {};", list(dirs))?;
    }
    out.push_str("}\n");
    Ok(out)
}

fn list(items: &Value) -> String {
    let values = items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(quote)
        .collect::<Vec<_>>();
    format!("[ {} ]", values.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_independent_versions_without_inheritance() -> Result<()> {
        let manifest = json!({"version":1, "ground":"demo", "trees":{"app":{
            "path":"/work/app", "version":"1.2.3", "leaves":{
                "plain":{"path":"/work/plain"},
                "feature/ui":{"path":"/work/ui", "version":"2.0.0-rc.1",
                    "versionFile":"ui/Cargo.toml", "versionField":"package.version",
                    "worktrees":{"test":{"path":"/work/test", "branch":"testing"}}}
            }
        }}});
        let output = render(&manifest)?;
        assert!(output.contains(r#"trees."app".version = "1.2.3";"#));
        assert!(output.contains(r#"leaves."feature/ui".version = "2.0.0-rc.1";"#));
        assert!(output.contains(r#"leaves."feature/ui".versionFile = "ui/Cargo.toml";"#));
        assert!(output.contains(r#"leaves."feature/ui".versionField = "package.version";"#));
        assert!(output.contains(r#"worktrees."test".branch = "testing";"#));
        assert_eq!(output.matches(".version = ").count(), 2);
        Ok(())
    }

    #[test]
    fn renders_quoted_tree_ids_without_lock_data() -> Result<()> {
        let manifest = json!({"version":1, "ground":"demo", "trees":{
            "app":{"path":"/work/app"},
            "tools/cli/v1/main":{"ref":"stable", "path":"/old/cli", "environment":"cli", "commit":"a".repeat(40)}
        }});
        assert_eq!(
            render(&manifest)?,
            r#"{
  meta.name = "demo";
  trees."app".ref = "HEAD";
  trees."app".path = "/work/app";
  trees."tools/cli/v1/main".ref = "stable";
  trees."tools/cli/v1/main".path = "/old/cli";
  trees."tools/cli/v1/main".environment = "cli";
}
"#
        );
        Ok(())
    }
}
