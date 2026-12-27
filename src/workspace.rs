use crate::{
    git::{self, Repository},
    ground, registry,
    util::{stat, valid_path},
};
use anyhow::{ensure, Context, Result};
use glob::{MatchOptions, Pattern};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub fn root(explicit: Option<&str>) -> Result<PathBuf> {
    if registry::pinned_file().is_some() {
        let path = explicit.context("FOREST_GROUND_FILE requires an explicit -C /path")?;
        ensure!(
            Path::new(path).is_absolute(),
            "FOREST_GROUND_FILE requires an absolute Ground path"
        );
        return Ok(fs::canonicalize(path)?);
    }
    let registry = registry::Registry::read()?;
    if let Some(dir) = explicit {
        let path = match dir.strip_prefix('@') {
            Some(alias) => registry
                .aliases
                .get(alias)
                .with_context(|| format!("Unknown Ground {dir}; run forest grounds"))?
                .as_str(),
            None => dir,
        };
        let root =
            fs::canonicalize(path).with_context(|| format!("Cannot open workspace: {path}"))?;
        ensure!(
            !registry.contains(Path::new(path)) || root == Path::new(path),
            "Managed Ground path must not contain symlinks: {path}"
        );
        return Ok(root);
    }
    let cwd = std::env::current_dir()?;
    Ok(cwd
        .ancestors()
        .find(|dir| registry.contains(dir) || ground::manifest_file(dir).is_some())
        .unwrap_or(&cwd)
        .to_owned())
}

pub fn init(root: &Path, submodules: bool) -> Result<String> {
    ensure!(
        !registry::is_managed(root)?
            && ground::manifest_file(root).is_none_or(|p| p != root.join("flake.nix"))
            && stat(&root.join("ground.yaml"))?.is_none(),
        "Ground already managed or declared by a flake"
    );
    if submodules {
        ensure!(
            !git::gitlinks(root, true)?.is_empty(),
            "No Git submodules under this root"
        );
    }
    let file = root.join(ground::MANIFEST);
    let source = if submodules { "submodules" } else { "auto" };
    let mut out = fs::File::create_new(&file).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow::anyhow!("EEXIST: {}", file.display())
        } else {
            e.into()
        }
    })?;
    writeln!(out, "{{ source = \"{source}\"; layout = {{ }}; }}")?;
    Ok(format!("Created {}", file.display()))
}

pub fn load(root: &Path, file: Option<&str>) -> Result<Value> {
    let mut config = load_layout(root, file)?;
    if config.get("ground").is_some() {
        ground::submodule::bind(root, &mut config)?;
    }
    Ok(config)
}

// Reconciliation binds Gitlinks under the layout lock, before the declared
// destination necessarily exists. Other commands only accept the exact path.
pub fn load_layout(root: &Path, file: Option<&str>) -> Result<Value> {
    if let Some(snapshot) = registry::managed(root)? {
        ensure!(
            file.is_none(),
            "Cannot override a NixOS-managed Ground with --config"
        );
        let mut config = snapshot.declaration;
        ground::lock::merge_value(&mut config, &snapshot.lock)?;
        return Ok(config);
    }
    let Some(path) = file
        .map(PathBuf::from)
        .or_else(|| ground::manifest_file(root))
    else {
        return Ok(json!({}));
    };
    ensure!(
        path.extension().is_some_and(|ext| ext == "nix"),
        "Migrate {} to Nix before using Forest",
        path.display()
    );
    if file.is_none() {
        let mut config = ground::eval::load(root)?;
        if config.get("ground").is_some() {
            ground::lock::merge(root, &mut config)?;
        }
        return Ok(config);
    }
    let config = ground::eval::workspace(&path)?;
    validate(&config, false, &path)?;
    Ok(config)
}

pub(crate) fn validate(config: &Value, is_ground: bool, path: &Path) -> Result<()> {
    let fields = config.as_object().context("Expected a Nix attribute set")?;
    let allowed: &[&str] = if is_ground {
        ensure!(
            fields.contains_key("ground"),
            "Missing ground name in {}",
            path.display()
        );
        &["version", "ground", "trees", "directories", "deployment"]
    } else {
        &["source", "directories", "layout"]
    };
    ensure!(
        fields.keys().all(|k| allowed.contains(&k.as_str())),
        "Invalid fields in {}",
        path.display()
    );
    if let Some(source) = fields.get("source") {
        ensure!(
            source == "auto" || source == "submodules",
            "source must be auto or submodules"
        );
    }
    if let Some(dirs) = fields.get("directories") {
        ensure!(
            dirs.as_array()
                .is_some_and(|dirs| dirs.iter().all(|d| d.as_str().is_some_and(
                    |p| valid_path(p) && !p.strip_suffix("/*").unwrap_or(p).contains('*')
                ))),
            "directories must be a list of relative paths or prefix/* patterns"
        );
    }
    if let Some(layout) = fields.get("layout") {
        ensure!(
            layout.as_object().is_some_and(|l| l
                .iter()
                .all(|(k, v)| valid_path(k) && v.as_str().is_some_and(valid_path))),
            "layout must map relative checkout paths to relative repository IDs"
        );
    }
    if let Some(deployment) = fields.get("deployment") {
        ensure!(
            deployment
                .as_object()
                .is_some_and(|options| options.len() == 1
                    && matches!(
                        deployment["onRemove"].as_str(),
                        Some("remove" | "retain" | "trash")
                    )),
            "Invalid deployment.onRemove: expected remove, retain or trash"
        );
    }
    Ok(())
}

fn include_directories(root: &Path, config: &Value, repos: &mut Vec<Repository>) -> Result<()> {
    let mut known: HashSet<_> = repos.iter().map(|r| r.checkout_path(root)).collect();
    let mut add = |path: &str, initialized: bool| -> Result<()> {
        if known.insert(root.join(path)) && stat(&root.join(path).join(".git"))?.is_none() {
            repos.push(Repository {
                path: path.into(),
                id: path.into(),
                kind: "directory".into(),
                initialized,
                ..Default::default()
            });
        }
        Ok(())
    };
    for item in config["directories"].as_array().into_iter().flatten() {
        let pattern = item.as_str().context("Invalid directory")?;
        let path = pattern.strip_suffix("/*").unwrap_or(pattern);
        let mut dir = root.to_owned();
        let mut exists = true;
        for part in path.split('/') {
            dir.push(part);
            let Some(m) = stat(&dir)? else {
                exists = false;
                break;
            };
            ensure!(
                m.is_dir(),
                "Not a directory or is a symlink: {}",
                dir.display()
            );
        }
        if pattern == path {
            add(path, exists)?;
        } else if exists {
            for entry in fs::read_dir(&dir)? {
                let child = entry?;
                let name = child.file_name();
                let name = name.to_str().context("Non-UTF8 directory name")?;
                if child.file_type()?.is_dir() && !name.starts_with('.') && name != "node_modules" {
                    add(&format!("{path}/{name}"), true)?;
                }
            }
        }
    }
    Ok(())
}

fn matches(p: &Pattern, id: &str) -> bool {
    id == p.as_str()
        || p.matches_with(
            id,
            MatchOptions {
                require_literal_separator: true,
                ..MatchOptions::new()
            },
        )
}

pub enum Scope {
    Scan,
    Declared,
    Reconcile,
    Interactive,
}

pub fn select(
    root: &Path,
    file: Option<&str>,
    selectors: &[String],
    scope: Scope,
) -> Result<(Value, Vec<Repository>)> {
    let mut config = match scope {
        Scope::Scan => json!({}),
        Scope::Reconcile => load_layout(root, file)?,
        _ => load(root, file)?,
    };
    let ground = config.get("ground").is_some();
    let mut resolved = selectors.to_vec();
    let mut repos = if ground {
        let local = if matches!(scope, Scope::Interactive) {
            let registrations = ground::local::Store::load()?.merge(root, &mut config)?;
            for selector in &mut resolved {
                *selector = registrations
                    .display(registrations.resolve(selector)?)
                    .to_owned();
            }
            registrations
        } else {
            ensure!(
                !selectors.iter().any(|s| s.contains('#')),
                "Select the source Tree for pin or layout operations, not a Leaf or Worktree"
            );
            Default::default()
        };
        ground::registered_entries(root, &config, &local, matches!(scope, Scope::Reconcile))?
    } else {
        git::discover(root, config["source"] == "submodules")?
    };
    include_directories(root, &config, &mut repos)?;
    let mut layout = config["layout"].as_object().cloned().unwrap_or_default();
    let mut ids = HashSet::new();
    for repo in &mut repos {
        if let Some(id) = layout.remove(&repo.path) {
            ensure!(
                repo.kind != "directory" || id == repo.path,
                "Cannot migrate ordinary directory: {}",
                repo.path
            );
            repo.id = id.as_str().unwrap().to_owned();
        }
        let id = &repo.id;
        ensure!(ids.insert(id.clone()), "Duplicate repository ID: {id}");
    }
    for (from, to) in layout {
        ensure!(
            repos.iter().any(|r| r.path == to),
            "Unknown checkout path: {from}"
        );
    }
    if !ground {
        for id in &ids {
            for (pos, _) in id.match_indices('/') {
                ensure!(
                    !ids.contains(&id[..pos]),
                    "Nested submodule destination: {}",
                    &id[..pos]
                );
            }
        }
    }
    // A resolved Worktree key contains a literal '*'. Never let a request for
    // dev*login execute on a different checkout such as dev-other-login.
    let filters = resolved
        .iter()
        .map(String::as_str)
        .map(|id| {
            if ground && id.contains('*') && ids.contains(id) {
                Pattern::new(&Pattern::escape(id))
            } else {
                Pattern::new(id)
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    repos.retain(|r| filters.is_empty() || filters.iter().any(|p| matches(p, &r.id)));
    ensure!(
        !repos.is_empty() || filters.is_empty(),
        "No matching repositories"
    );
    repos.sort_by_cached_key(|r| r.id.to_lowercase());
    Ok((config, repos))
}
