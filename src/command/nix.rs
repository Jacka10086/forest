use std::{
    env,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    process::{self, Command},
};

use anyhow::{bail, ensure, Context, Result};
use serde_json::json;

use crate::{ground, util::stat, workspace};

fn export(root: &Path) -> Result<String> {
    let config = workspace::load(root, None)?;
    ensure!(config.get("ground").is_some(), "Expected a Nix Ground");
    let trees = ground::trees(&config)?;
    Ok(serde_json::to_string_pretty(&json!({
        "name": ground::name(&config)?, "trees": trees,
    }))?)
}

fn explicit_flake(reference: &str) -> Result<String> {
    ensure!(
        !reference.starts_with('-') && !reference.bytes().any(|b| b < 0x20),
        "Invalid --flake reference"
    );
    if !reference.starts_with('.') {
        return Ok(reference.to_owned());
    }
    // Resolve from the caller's directory, not the selected checkout. A preview
    // must work even for paths that don't exist, so don't canonicalize symlinks.
    let (path, suffix) = reference.split_at(reference.find('#').unwrap_or(reference.len()));
    let mut resolved = env::current_dir()?;
    for part in Path::new(path).components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => (),
            _ => resolved.push(part),
        }
    }
    Ok(format!("{}{suffix}", resolved.display()))
}

fn flake(
    root: &Path,
    cwd: &Path,
    profile: Option<&str>,
    explicit: Option<&str>,
) -> Result<Option<String>> {
    if let Some(reference) = explicit.filter(|s| !s.is_empty()) {
        return explicit_flake(reference).map(Some);
    }
    let has_flake = |dir: &Path| -> Result<bool> {
        Ok(stat(&dir.join("flake.nix"))?.is_some_and(|meta| meta.is_file()))
    };
    if let Some(profile) = profile {
        ensure!(has_flake(root)?, "Ground flake.nix required for {profile}");
        return Ok(Some(format!("{}#{profile}", root.display())));
    }
    if cwd != root && has_flake(cwd)? {
        return Ok(Some(cwd.display().to_string()));
    }
    Ok(has_flake(root)?.then(|| root.display().to_string()))
}

fn develop(
    root: &Path,
    selector: Option<&str>,
    explicit: Option<&str>,
) -> Result<(PathBuf, Option<String>)> {
    let mut cwd = root.to_owned();
    let mut profile = None;
    if let Some(selector) = selector.filter(|s| !s.is_empty()) {
        let (config, selected) = workspace::select(
            root,
            None,
            &[selector.to_owned()],
            workspace::Scope::Interactive,
        )?;
        ensure!(
            selected.len() == 1 && selected[0].initialized,
            "Select one available checkout"
        );
        let checkout = &selected[0];
        cwd = checkout.checkout_path(root);
        if config.get("ground").is_some() {
            profile = config["trees"][&checkout.id]["environment"]
                .as_str()
                .map(str::to_owned);
        }
    }
    let reference = flake(root, &cwd, profile.as_deref(), explicit)?;
    Ok((cwd, reference))
}

fn invoke(cwd: &Path, args: &[&str]) -> Result<()> {
    let status = match Command::new("nix").args(args).current_dir(cwd).status() {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            bail!("Install Nix to use forest shell and forest run")
        }
        result => result.context("Failed to invoke nix")?,
    };
    if !status.success() {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if status.signal() == Some(2) {
                process::exit(130);
            }
        }
        process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

pub fn run(
    root: &Path,
    op: &str,
    selector: Option<&str>,
    explicit: Option<&str>,
    args: &[String],
    json: bool,
    dry_run: bool,
) -> Result<String> {
    if op == "nix" {
        return export(root);
    }
    ensure!(
        matches!(op, "env" | "shell" | "run"),
        "Unknown Nix command: {op}"
    );
    let (cwd, flake) = develop(root, selector, explicit)?;
    ensure!(
        op != "run" || !args.is_empty(),
        "Usage: forest run [tree] -- program [args...]"
    );
    let mut nix_args = Vec::new();
    if let Some(reference) = flake.as_deref() {
        nix_args.extend(["develop", "--no-write-lock-file", reference]);
        if !args.is_empty() {
            nix_args.push("--command");
            nix_args.extend(args.iter().map(String::as_str));
        }
    }
    if json {
        return Ok(serde_json::to_string_pretty(
            &json!({"cwd": cwd, "flake": flake, "args": nix_args}),
        )?);
    }
    if op == "env" || dry_run {
        let mut output = format!(
            "Directory: {}\nFlake: {}",
            cwd.display(),
            flake.as_deref().unwrap_or("(none)")
        );
        if !args.is_empty() {
            output.push_str(&format!("\nCommand: {}", serde_json::to_string(args)?));
        }
        return Ok(output);
    }
    ensure!(
        flake.is_some(),
        "No flake.nix in tree or Ground; specify --flake"
    );
    invoke(&cwd, &nix_args)?;
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fs;

    #[test]
    fn export_preserves_profiles_and_absolute_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join(ground::MANIFEST),
            r#"{
            meta.name = "demo";
            trees.app = { path = "/src/app"; environment = "node24"; };
            trees.lib.path = "/legacy/lib";
        }"#,
        )?;
        let output: Value = serde_json::from_str(&export(dir.path())?)?;
        assert_eq!(output["name"], "demo");
        assert_eq!(output["trees"]["app"]["path"], "/src/app");
        assert_eq!(output["trees"]["app"]["environment"], "node24");
        assert_eq!(output["trees"]["lib"]["path"], "/legacy/lib");
        Ok(())
    }

    #[test]
    fn flake_precedence_and_profile_requirements() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let app = root.join("app");
        fs::create_dir(&app)?;
        assert_eq!(flake(root, &app, None, None)?, None);
        fs::write(app.join("flake.nix"), "{}")?;
        assert!(flake(root, &app, Some("node"), None).is_err());
        assert_eq!(
            flake(root, &app, Some("node"), Some("github:org/repo"))?.as_deref(),
            Some("github:org/repo")
        );
        fs::write(root.join("flake.nix"), "{}")?;
        assert_eq!(
            flake(root, &app, Some("node"), None)?,
            Some(format!("{}#node", root.display()))
        );
        assert_eq!(flake(root, &app, None, None)?.as_deref(), app.to_str());
        fs::remove_file(app.join("flake.nix"))?;
        assert_eq!(flake(root, &app, None, None)?.as_deref(), root.to_str());
        Ok(())
    }

    #[test]
    fn explicit_references_are_lexical_and_not_flags() -> Result<()> {
        assert_eq!(
            explicit_flake("./missing/../#dev")?,
            format!("{}#dev", env::current_dir()?.display())
        );
        assert!(explicit_flake("--debug").is_err());
        assert!(explicit_flake("flake\nref").is_err());
        Ok(())
    }

    #[test]
    fn previews_preserve_argv_without_executing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let args = ["echo".into(), "--flag".into(), "a b; $(exit 1)".into()];
        let preview = run(root, "run", None, Some("example"), &args, true, false)?;
        assert_eq!(
            serde_json::from_str::<Value>(&preview)?["args"],
            json!([
                "develop",
                "--no-write-lock-file",
                "example",
                "--command",
                "echo",
                "--flag",
                "a b; $(exit 1)"
            ])
        );
        assert!(
            run(root, "run", None, None, &args, false, true)?.contains("Flake: (none)\nCommand: [")
        );
        assert!(run(root, "run", None, None, &[], true, false).is_err());
        assert!(run(root, "run", None, None, &args, false, false).is_err());
        Ok(())
    }
}
