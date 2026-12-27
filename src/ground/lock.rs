//! Standalone revisions come from the declaration or ground.lock; Gitlinks stay in Git.
use super::{check_id, entries, sha, tree_mut, tree_path, trees};
use super::{manifest::check_root, submodule};
use crate::git::{git, status, Repository};
use crate::util::stat;
use anyhow::{ensure, Context, Result};
use indexmap::IndexMap;
use serde::{de, Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const LOCK: &str = "ground.lock";
const VERSION: u8 = 2;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Lock {
    version: u8,
    repositories: BTreeMap<String, Pin>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    path: String,
    #[serde(rename = "ref")]
    reference: String,
    rev: String,
}

// JSON maps normally keep the last duplicate key, and serde structs also accept
// positional arrays. Neither representation is safe for a file we might rewrite.
struct LockJson(Value);

impl<'de> Deserialize<'de> for LockJson {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = LockJson;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a ground.lock object, string or version number")
            }
            fn visit_u64<E>(self, value: u64) -> Result<LockJson, E> {
                Ok(LockJson(value.into()))
            }
            fn visit_str<E>(self, value: &str) -> Result<LockJson, E> {
                Ok(LockJson(value.into()))
            }
            fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<LockJson, M::Error> {
                let mut values = serde_json::Map::new();
                while let Some((key, LockJson(value))) = map.next_entry::<String, LockJson>()? {
                    if values.insert(key.clone(), value).is_some() {
                        return Err(de::Error::custom(format!("Duplicate key: {key}")));
                    }
                }
                Ok(LockJson(Value::Object(values)))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

pub(super) fn validate_ref(reference: &str) -> Result<()> {
    let name = match reference.strip_prefix("refs/") {
        Some(qualified) => qualified
            .strip_prefix("heads/")
            .or_else(|| qualified.strip_prefix("tags/"))
            .with_context(|| format!("Invalid Git ref: {reference:?}"))?,
        None => reference,
    };
    ensure!(
        name != "@"
            && !name.starts_with('-')
            && !name.ends_with('.')
            && !name.contains("..")
            && !name.contains("@{")
            && !name
                .contains(|c: char| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
            && name
                .split('/')
                .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock")),
        "Invalid Git ref: {reference:?}"
    );
    Ok(())
}

pub(super) fn valid_rev(rev: &str) -> bool {
    sha(rev) && rev.bytes().any(|b| b != b'0')
}

fn reference(tree: &Value) -> &str {
    tree["ref"].as_str().unwrap_or("HEAD")
}

impl Lock {
    fn empty() -> Self {
        Self {
            version: VERSION,
            repositories: BTreeMap::new(),
        }
    }

    fn parse(bytes: &[u8], declared: &IndexMap<String, Value>) -> Result<Self> {
        Self::from_json(serde_json::from_slice(bytes)?, declared)
    }

    fn from_json(
        LockJson(mut value): LockJson,
        declared: &IndexMap<String, Value>,
    ) -> Result<Self> {
        let legacy = value["version"] == 1;
        if let Some(pins) = value.get_mut("repositories").and_then(Value::as_object_mut) {
            for (id, pin) in pins {
                check_id(id)?;
                ensure!(
                    !declared.get(id).is_some_and(submodule::declared),
                    "Submodule {id} must not have a ground.lock pin"
                );
                if legacy {
                    // Old snapshots have no path. Discard the obsolete field without
                    // interpreting it; never allow a v1 pin to supply its own path.
                    let fields = pin.as_object_mut().context("Expected a pin object")?;
                    ensure!(
                        matches!(fields.remove("repo"), Some(Value::String(_)))
                            && !fields.contains_key("path"),
                        "Invalid legacy ground.lock pin for {id}"
                    );
                    // Removed legacy IDs are dropped below; they had no stored path.
                    let path = declared
                        .get(id)
                        .map(|tree| tree_path(id, tree))
                        .transpose()?;
                    fields.insert("path".into(), json!(path.unwrap_or_default()));
                } else {
                    tree_path(id, pin)?;
                }
            }
        }
        let mut lock: Self = serde_json::from_value(value)?;
        ensure!(
            legacy || lock.version == VERSION,
            "Unsupported ground.lock version: {}",
            lock.version
        );
        for (id, pin) in &lock.repositories {
            validate_ref(&pin.reference)?;
            ensure!(valid_rev(&pin.rev), "Invalid ground.lock revision for {id}");
        }
        if legacy {
            // Do not invent a path binding for a missing or stale declaration.
            lock.repositories.retain(|id, pin| {
                declared
                    .get(id)
                    .is_some_and(|tree| pin.reference == reference(tree))
            });
        }
        Ok(lock)
    }

    fn read(path: &Path, declared: &IndexMap<String, Value>) -> Result<(Option<Vec<u8>>, Self)> {
        let bytes = read_file(path)?;
        let lock = match &bytes {
            Some(data) => Self::parse(data, declared).context("Invalid ground.lock")?,
            None => Self::empty(),
        };
        Ok((bytes, lock))
    }

    fn from_declaration(declared: &IndexMap<String, Value>, require_all: bool) -> Result<Self> {
        let mut lock = Self::empty();
        for (id, tree) in declared {
            if submodule::declared(tree) || (!require_all && tree.get("commit").is_none()) {
                continue;
            }
            let rev = tree["commit"]
                .as_str()
                .filter(|rev| valid_rev(rev))
                .with_context(|| format!("Missing valid commit for {id}"))?;
            lock.repositories.insert(
                id.clone(),
                Pin {
                    path: tree_path(id, tree)?.to_owned(),
                    reference: reference(tree).to_owned(),
                    rev: rev.to_owned(),
                },
            );
        }
        Ok(lock)
    }

    fn revision(&self, id: &str, tree: &Value) -> Result<Option<&str>> {
        if let Some(pin) = self.repositories.get(id) {
            if pin.reference == reference(tree) && pin.path == tree_path(id, tree)? {
                return Ok(Some(&pin.rev));
            }
        }
        Ok(None)
    }

    fn merge(&self, manifest: &mut Value, declared: IndexMap<String, Value>) -> Result<()> {
        ensure!(
            self.repositories.is_empty()
                || !declared.values().any(|tree| tree.get("rev").is_some()),
            "Use either Tree rev fields or ground.lock pins, not both"
        );
        for (id, tree) in declared {
            let target = tree_mut(manifest, &id)?
                .as_object_mut()
                .context("Expected repository")?;
            target.remove("commit");
            if let Some(rev) = tree["rev"].as_str().or(self.revision(&id, &tree)?) {
                target.insert("commit".into(), json!(rev));
            }
        }
        Ok(())
    }

    // Use a sibling writer lock and publish atomically. Check the original bytes
    // last, after any expensive Git operations and declaration re-evaluation.
    fn write(
        &self,
        path: &Path,
        before: Option<&[u8]>,
        verify: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut stage = path.as_os_str().to_owned();
        stage.push(".lock");
        let stage = PathBuf::from(stage);
        let mut file = fs::File::create_new(&stage)
            .with_context(|| format!("Cannot create {}", stage.display()))?;
        let stage = tempfile::TempPath::try_from_path(stage)?;
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        verify()?;
        ensure!(
            read_file(&stage)? == Some(bytes) && read_file(path)?.as_deref() == before,
            "ground.lock changed; retry"
        );
        if before.is_some() {
            stage.persist(path)?;
        } else {
            stage.persist_noclobber(path)?;
        }
        Ok(())
    }
}

fn read_file(path: &Path) -> Result<Option<Vec<u8>>> {
    let Some(info) = stat(path)? else {
        return Ok(None);
    };
    ensure!(info.is_file(), "Not a regular file: {}", path.display());
    Ok(Some(fs::read(path)?))
}

pub fn merge(root: &Path, manifest: &mut Value) -> Result<()> {
    let declared = trees(manifest)?;
    Lock::read(&root.join(LOCK), &declared)?
        .1
        .merge(manifest, declared)
}

pub fn merge_value(manifest: &mut Value, lock: &Value) -> Result<()> {
    let declared = trees(manifest)?;
    let pins = if lock.is_null() {
        Lock::empty()
    } else {
        LockJson::deserialize(lock)
            .map_err(anyhow::Error::from)
            .and_then(|value| Lock::from_json(value, &declared))
            .context("Invalid managed ground.lock")?
    };
    pins.merge(manifest, declared)
}

pub fn write_initial(root: &Path, manifest: &Value) -> Result<()> {
    Lock::from_declaration(&trees(manifest)?, true)?.write(&root.join(LOCK), None, || Ok(()))
}

// show-ref patterns can also match suffixes. Only accept exact local names,
// and check both namespaces before peeling the chosen object to a commit.
fn resolve(path: &Path, reference: &str) -> Result<String> {
    validate_ref(reference)?;
    let names = if reference == "HEAD" || reference.starts_with("refs/") {
        vec![reference.to_owned()]
    } else {
        vec![
            format!("refs/heads/{reference}"),
            format!("refs/tags/{reference}"),
        ]
    };
    let mut args = vec!["show-ref", "--head", "--"];
    args.extend(names.iter().map(String::as_str));
    let missing = || format!("Missing local ref {reference} in {}", path.display());
    let output = git(path, &args).with_context(missing)?;
    let mut target = None;
    for line in output.lines() {
        let (oid, name) = line.split_once(' ').context("Invalid show-ref output")?;
        if names.iter().any(|s| s == name) {
            ensure!(valid_rev(oid), "Invalid local ref: {name}");
            ensure!(
                target.replace(oid).is_none(),
                "Ambiguous ref {reference} in {}; specify refs/heads/ or refs/tags/",
                path.display()
            );
        }
    }
    let oid = target.with_context(missing)?;
    let commit = git(
        path,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{oid}^{{commit}}"),
        ],
    )?;
    ensure!(
        valid_rev(commit.trim_end()),
        "Invalid commit for {reference}"
    );
    Ok(commit.trim_end().to_owned())
}

fn local_pins(
    root: &Path,
    manifest: &Value,
    selected: &[Repository],
    update: bool,
) -> Result<Vec<(String, Pin)>> {
    let current: HashMap<_, _> = entries(root, manifest)?
        .into_iter()
        .map(|r| (r.id.clone(), r))
        .collect();
    let mut pins = Vec::new();
    for repo in selected
        .iter()
        .filter(|r| r.kind == "tree" && !submodule::declared(&manifest["trees"][&r.id]))
    {
        let entry = current
            .get(&repo.id)
            .context("Declaration changed; retry")?;
        ensure!(
            entry.path == repo.path
                && entry.pinned == repo.pinned
                && entry.initialized == repo.initialized,
            "Checkout changed; retry"
        );
        ensure!(entry.initialized, "Missing local checkout: {}", entry.path);
        let path = Path::new(&entry.path);
        // Never let Git fall through a damaged .git directory to the Ground.
        check_root(path).with_context(|| format!("Invalid checkout: {}", entry.path))?;
        let reference = reference(&manifest["trees"][&repo.id]);
        let rev = if update {
            resolve(path, reference)?
        } else {
            let state = status(root, entry)?;
            state
                .commit
                .filter(|rev| valid_rev(rev) && !state.state.contains("dirty"))
                .with_context(|| format!("Commit local changes before locking {}", entry.path))?
        };
        pins.push((
            repo.id.clone(),
            Pin {
                path: entry.path.clone(),
                reference: reference.to_owned(),
                rev,
            },
        ));
    }
    Ok(pins)
}

#[derive(PartialEq, Serialize)]
struct Change {
    id: String,
    path: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

pub fn run(
    root: &Path,
    manifest: &Value,
    selected: &[Repository],
    apply: bool,
    update: bool,
    json: bool,
) -> Result<String> {
    run_inner(
        root,
        manifest,
        selected,
        ManagedOptions {
            apply,
            update,
            json,
            lock_file: None,
        },
        false,
    )
}

pub struct ManagedOptions<'a> {
    pub apply: bool,
    pub update: bool,
    pub json: bool,
    pub lock_file: Option<&'a Path>,
}

pub fn run_managed(
    root: &Path,
    manifest: &Value,
    selected: &[Repository],
    options: ManagedOptions<'_>,
) -> Result<String> {
    run_inner(root, manifest, selected, options, true)
}

fn source_path(path: &Path) -> Result<PathBuf> {
    let name = path.file_name().context("Expected a source lock file")?;
    let absolute = std::path::absolute(path)?;
    // Resolve only the parent. read_file must see (and reject) a symlink at
    // the final component, even if it points to a valid source lock.
    let parent = absolute
        .parent()
        .context("Missing lock directory")?
        .canonicalize()?;
    let resolved = parent.join(name);
    for candidate in [super::normalize_absolute(&absolute), resolved.clone()] {
        ensure!(
            !candidate.starts_with("/etc/forest") && !candidate.starts_with("/nix/store"),
            "Cannot use a deployed file as --lock-file: {}",
            path.display()
        );
    }
    Ok(resolved)
}

fn run_inner(
    root: &Path,
    manifest: &Value,
    selected: &[Repository],
    options: ManagedOptions<'_>,
    managed: bool,
) -> Result<String> {
    let ManagedOptions {
        apply,
        update,
        json,
        lock_file,
    } = options;
    let trees_selected: Vec<_> = selected.iter().filter(|r| r.kind == "tree").collect();
    let modules = trees_selected
        .iter()
        .filter(|r| submodule::declared(&manifest["trees"][&r.id]))
        .count();
    if modules > 0 && update {
        ensure!(
            modules == trees_selected.len(),
            "Select submodules and standalone Trees separately for update"
        );
        ensure!(
            lock_file.is_none(),
            "Submodule updates stage Gitlinks, not a lock file"
        );
        return update_gitlinks(root, &trees_selected, apply, json);
    }
    if modules > 0 && modules == trees_selected.len() {
        anyhow::bail!("Submodules use Gitlinks, not ground.lock; use forest update");
    }
    let path = if managed {
        ensure!(
            !apply || lock_file.is_some(),
            "Managed Ground locks are read-only; specify --lock-file to write a source lock"
        );
        lock_file.map(source_path).transpose()?
    } else {
        check_root(root)?;
        Some(root.join(LOCK))
    };
    let declared = trees(manifest)?;
    let inline = declared.values().any(|tree| tree.get("rev").is_some());
    ensure!(
        !inline || !apply,
        "Tree revisions are declared in Nix; edit rev instead of writing ground.lock"
    );
    let (before, mut lock) = match &path {
        Some(path) => Lock::read(path, &declared)?,
        None => (None, Lock::empty()),
    };
    let mut expected = manifest.clone();
    if inline {
        lock = Lock::from_declaration(&declared, false)?;
    } else if managed {
        // An existing source is authoritative, even if partial. Only seed
        // new files (and pathless previews) from matching deployed pins.
        if before.is_none() {
            lock = Lock::from_declaration(&declared, false)?;
        }
    } else {
        for (id, tree) in &declared {
            ensure!(
                submodule::declared(tree) || lock.revision(id, tree)? == tree["commit"].as_str(),
                "ground.lock changed; retry"
            );
            tree_mut(&mut expected, id)?
                .as_object_mut()
                .unwrap()
                .remove("commit");
        }
    }
    let local = local_pins(root, manifest, selected, update)?;
    let changes = plan(&mut lock, &declared, &local);
    if apply && (before.is_none() || lock.version != VERSION || !changes.is_empty()) {
        let path = path.as_deref().context("Missing lock file")?;
        lock.version = VERSION;
        lock.write(path, before.as_deref(), || {
            if !managed {
                check_root(root)?;
            }
            // Compare the entire declaration, including paths and refs,
            // not just the selected repositories or the Nix entry point.
            let current = if let Some(source) = lock_file {
                ensure!(
                    source_path(source)? == path,
                    "Source lock path changed; retry"
                );
                crate::workspace::load(root, None)?
            } else {
                super::eval::declaration(root)?
            };
            ensure!(current == expected, "Ground declaration changed; retry");
            ensure!(
                local_pins(root, manifest, selected, update)? == local,
                "Local refs or checkout changed; retry"
            );
            Ok(())
        })?;
    }
    let verb = if update { "Updated" } else { "Locked" };
    render(changes, apply, json, verb)
}

fn update_gitlinks(root: &Path, repos: &[&Repository], apply: bool, json: bool) -> Result<String> {
    let mut changes = Vec::new();
    let mut updates = Vec::new();
    for repo in repos {
        let old = repo.pinned.as_deref().context("Missing Gitlink")?;
        let head = submodule::clean_head(root, &repo.path, old)?;
        if head != old {
            changes.push(Change {
                id: repo.id.clone(),
                path: Some(repo.path.clone()),
                from: Some(old.to_owned()),
                to: Some(head.clone()),
            });
            updates.push((repo.path.as_str(), old, head));
        }
    }
    if !updates.is_empty() {
        submodule::stage(root, &updates, apply)?;
    }
    render(changes, apply, json, "Staged Gitlinks")
}

fn render(changes: Vec<Change>, apply: bool, json: bool, verb: &str) -> Result<String> {
    if json {
        return Ok(serde_json::to_string_pretty(
            &json!({"apply": apply, "changes": changes}),
        )?);
    }
    let verb = if apply { verb } else { "Preview" };
    let mut lines = vec![format!("{verb}: {} changed pins", changes.len())];
    for change in changes {
        lines.push(format!(
            "{} {}",
            change.path.unwrap_or(change.id),
            change.to.as_deref().unwrap_or("(removed)")
        ));
    }
    Ok(lines.join("\n"))
}

fn plan(
    lock: &mut Lock,
    declared: &IndexMap<String, Value>,
    local: &[(String, Pin)],
) -> Vec<Change> {
    let mut changes = Vec::new();
    // A stale pin may still belong to an unselected repository. Prune only
    // logical IDs that disappeared from the declaration entirely.
    lock.repositories.retain(|id, pin| {
        if declared.contains_key(id) {
            return true;
        }
        changes.push(Change {
            id: id.clone(),
            path: None,
            from: Some(pin.rev.clone()),
            to: None,
        });
        false
    });
    for (id, pin) in local {
        if lock.repositories.get(id) == Some(pin) {
            continue;
        }
        let old = lock.repositories.insert(id.clone(), pin.clone());
        changes.push(Change {
            id: id.clone(),
            path: Some(pin.path.clone()),
            from: old.map(|pin| pin.rev),
            to: Some(pin.rev.clone()),
        });
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_or_ambiguous_lock_data() {
        let declared = IndexMap::new();
        let valid = json!({"version":2,"repositories":{"app":{"path":"/app","ref":"HEAD","rev":"a".repeat(40)}}});
        for (pointer, value) in [
            ("/version", json!(1)),
            ("/version", json!(3)),
            ("/repositories/app/path", json!("app")),
            ("/repositories/app/path", json!("/nested/../app")),
            ("/repositories/app/path", json!("/nested//app")),
            ("/repositories/app/ref", json!("--upload-pack=bad")),
            ("/repositories/app/ref", json!("refs/remotes/other/main")),
            ("/repositories/app/rev", json!("deadbeef")),
            ("/repositories/app/rev", json!("0".repeat(40))),
            ("/repositories/app", json!(["app", "HEAD", "a".repeat(40)])),
            (
                "/repositories/app",
                json!({"path":"/app","rev":"a".repeat(40)}),
            ),
            (
                "/repositories/app",
                json!({"ref":"HEAD","rev":"a".repeat(40)}),
            ),
            (
                "/repositories/app",
                json!({"repo":"old","ref":"HEAD","rev":"a".repeat(40)}),
            ),
        ] {
            let mut invalid = valid.clone();
            *invalid.pointer_mut(pointer).unwrap() = value;
            assert!(
                Lock::parse(invalid.to_string().as_bytes(), &declared).is_err(),
                "{invalid}"
            );
        }
        let pin = &valid["repositories"]["app"];
        for fields in [
            format!(r#""app":{pin},"app":{pin}"#),
            format!(r#""a//b":{pin}"#),
            format!(r#""../x/y":{pin}"#),
        ] {
            let input = format!(r#"{{"version":2,"repositories":{{{fields}}}}}"#);
            assert!(Lock::parse(input.as_bytes(), &declared).is_err());
        }
        let mut extra = valid;
        extra["repositories"]["app"]["commit"] = json!("/other");
        assert!(Lock::parse(extra.to_string().as_bytes(), &declared).is_err());
    }

    #[test]
    fn lock_accepts_tree_ids_of_any_depth() -> Result<()> {
        for id in ["app", "ui/button", "a/b/c", "a/b/c/d/e"] {
            let value = json!({"version":2,"repositories":{(id):{"path":format!("/work/{id}"),"ref":"HEAD","rev":"a".repeat(40)}}});
            let lock = Lock::parse(value.to_string().as_bytes(), &IndexMap::new())?;
            assert_eq!(serde_json::to_value(lock)?, value);
        }
        Ok(())
    }

    #[test]
    fn legacy_snapshots_bind_only_matching_declarations_and_write_v2() -> Result<()> {
        let mut manifest = json!({"version":1,"ground":"test","trees":{
            "app":{"path":"/src/app","ref":"main"},"other":{"path":"/other"},"lib/core":{"path":"/lib/core"}
        }});
        let lock = json!({"version":1,"repositories":{
            "app":{"repo":"discarded","ref":"main","rev":"a".repeat(40)},
            "other":{"repo":"old","ref":"old","rev":"b".repeat(40)},
            "gone":{"repo":"old","ref":"HEAD","rev":"c".repeat(40)},
            "lib/core":{"repo":"old","ref":"HEAD","rev":"d".repeat(64)}
        }});
        for invalid in [
            json!(lock.to_string()),
            json!([1, lock["repositories"]]),
            json!({"version":1,"repositories":{"app":["old","main","a".repeat(40)]}}),
            json!({"version":1,"repositories":{"app":{"path":"/src/app","repo":"old","ref":"main","rev":"a".repeat(40)}}}),
            json!({"version":1,"repositories":{},"extra":1}),
        ] {
            assert!(merge_value(&mut manifest, &invalid).is_err());
        }
        merge_value(&mut manifest, &lock)?;
        assert!(manifest["trees"]["other"].get("commit").is_none());
        let pins = Lock::from_declaration(&trees(&manifest)?, false)?;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(LOCK);
        pins.write(&path, None, || Ok(()))?;
        let saved: Value = serde_json::from_slice(&fs::read(path)?)?;
        assert_eq!(
            saved,
            json!({"version":2,"repositories":{
                "app":{"path":"/src/app","ref":"main","rev":"a".repeat(40)},
                "lib/core":{"path":"/lib/core","ref":"HEAD","rev":"d".repeat(64)}
            }})
        );
        manifest["trees"]["app"]["path"] = json!("/moved");
        merge_value(&mut manifest, &saved)?;
        assert!(manifest["trees"]["app"].get("commit").is_none());
        assert_eq!(manifest["trees"]["lib/core"]["commit"], "d".repeat(64));
        merge_value(&mut manifest, &Value::Null)?;
        assert!(manifest["trees"]["lib/core"].get("commit").is_none());
        Ok(())
    }

    #[test]
    fn managed_preview_uses_explicit_source_without_touching_deployment() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let checkout = root.join("custom");
        fs::create_dir(&checkout)?;
        let rev = init_repo(&checkout)?;
        let manifest = json!({"version":1,"ground":"test","trees":{
            "app":{"path":checkout,"ref":"HEAD","commit":"a".repeat(40)}
        }});
        let selected = entries(root, &manifest)?;
        let run = |apply, lock_file| {
            run_managed(
                root,
                &manifest,
                &selected,
                ManagedOptions {
                    apply,
                    lock_file,
                    update: true,
                    json: true,
                },
            )
        };
        let path = root.join("source.lock");
        let deployed = root.join(LOCK);
        fs::write(&deployed, "not a source lock")?;
        assert!(run(true, None).is_err());
        assert!(run(true, Some(&deployed)).is_err());
        assert_eq!(fs::read_to_string(&deployed)?, "not a source lock");
        for source in [None, Some(path.as_path())] {
            let preview: Value = serde_json::from_str(&run(false, source)?)?;
            assert_eq!(preview["changes"][0]["from"], "a".repeat(40));
            assert_eq!(preview["changes"][0]["to"], rev);
        }
        assert!(!path.exists());
        let source =
            json!({"version":2,"repositories":{"app":{"path":checkout,"ref":"HEAD","rev":rev}}});
        fs::write(&path, source.to_string())?;
        let preview: Value = serde_json::from_str(&run(false, Some(&path))?)?;
        assert_eq!(preview["changes"], json!([]));
        #[cfg(unix)]
        {
            let link = root.join("link.lock");
            std::os::unix::fs::symlink(&path, &link)?;
            assert!(run(true, Some(&link)).is_err());
            assert!(link.is_symlink());
        }
        assert_eq!(fs::read_to_string(&path)?, source.to_string());
        Ok(())
    }

    #[test]
    fn partial_lock_keeps_stale_unselected_pins_but_removes_deleted_ids() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut manifest = json!({"version":1,"ground":"test","trees":{
            "app":{"ref":"HEAD","path":"/custom","commit":"a".repeat(40)},
            "old":{"path":"/old","ref":"HEAD","commit":"b".repeat(40)},
            "gone":{"path":"/gone","ref":"HEAD","commit":"c".repeat(40)},
            "libs/api/main":{"path":"/libs/api/main","ref":"main","commit":"d".repeat(64)}
        }});
        write_initial(dir.path(), &manifest)?;
        assert!(write_initial(dir.path(), &manifest).is_err());
        manifest["trees"].as_object_mut().unwrap().remove("gone");
        manifest["trees"]["old"]["path"] = json!("/other");
        tree_mut(&mut manifest, "libs/api/main")?["ref"] = json!("develop");
        merge(dir.path(), &mut manifest)?;
        let declared = trees(&manifest)?;
        assert_eq!(declared["app"]["commit"], "a".repeat(40));
        assert!(declared["old"].get("commit").is_none());
        assert!(declared["libs/api/main"].get("commit").is_none());
        let (_, mut lock) = Lock::read(&dir.path().join(LOCK), &declared)?;
        let selected = [("app".into(), lock.repositories["app"].clone())];
        let changes = plan(&mut lock, &declared, &selected);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].id, "gone");
        assert!(changes[0].to.is_none());
        assert_eq!(lock.repositories.len(), 3);
        assert_eq!(lock.repositories["app"].reference, "HEAD");
        assert_eq!(lock.repositories["old"].path, "/old");
        assert_eq!(lock.repositories["libs/api/main"].rev, "d".repeat(64));
        Ok(())
    }

    #[test]
    fn refuses_concurrent_writes_and_cleans_up_temporary_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let path = root.join(LOCK);
        let stage = root.join("ground.lock.lock");
        let lock = Lock::empty();
        fs::write(&stage, "another writer")?;
        assert!(lock.write(&path, None, || Ok(())).is_err());
        assert_eq!(fs::read_to_string(&stage)?, "another writer");
        fs::remove_file(&stage)?;
        lock.write(&path, None, || Ok(()))?;
        let before = fs::read(&path)?;
        let result = lock.write(&path, Some(&before), || {
            fs::write(&path, "concurrent change")?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path)?, "concurrent change");
        assert!(!stage.exists());
        #[cfg(unix)]
        {
            fs::remove_file(&path)?;
            std::os::unix::fs::symlink("missing", &path)?;
            assert!(Lock::read(&path, &IndexMap::new()).is_err());
            assert!(lock.write(&path, None, || Ok(())).is_err());
            assert!(path.is_symlink());
        }
        Ok(())
    }

    fn init_repo(root: &Path) -> Result<String> {
        git(root, &["init", "-q", "-b", "main"])?;
        git(root, &["config", "user.name", "Forest"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        git(
            root,
            &["commit", "--no-gpg-sign", "--allow-empty", "-qm", "initial"],
        )?;
        Ok(git(root, &["rev-parse", "HEAD"])?.trim().to_owned())
    }

    #[test]
    fn resolves_exact_refs_and_peels_tags_without_guessing() -> Result<()> {
        for name in [
            "",
            "..",
            "a..b",
            "x/.hidden",
            "@",
            "x@{1}",
            "-x",
            "refs/heads/-x",
            "refs/remotes/other/main",
            "a/b.lock",
            "x*y",
            "a[bc]",
            "a b",
            "x\\y",
            "v^{}",
            "a\nb",
            "a//b",
        ] {
            assert!(validate_ref(name).is_err(), "{name:?}");
        }
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let first = init_repo(root)?;
        git(root, &["tag", "-a", "--no-sign", "-m", "v1", "v1"])?;
        git(root, &["branch", "nested/refs/heads/absent"])?;
        git(
            root,
            &["commit", "--no-gpg-sign", "--allow-empty", "-qm", "next"],
        )?;
        let next = git(root, &["rev-parse", "HEAD"])?.trim().to_owned();
        assert_eq!(resolve(root, "HEAD")?, next);
        assert_eq!(resolve(root, "main")?, next);
        assert_eq!(resolve(root, "v1")?, first);
        assert!(resolve(root, "absent").is_err());
        assert!(resolve(root, &first).is_err());
        git(root, &["tag", "tree", "HEAD^{tree}"])?;
        assert!(resolve(root, "tree").is_err());
        git(root, &["branch", "v1"])?;
        assert!(resolve(root, "v1")
            .unwrap_err()
            .to_string()
            .contains("Ambiguous"));
        assert_eq!(resolve(root, "refs/heads/v1")?, next);
        assert_eq!(resolve(root, "refs/tags/v1")?, first);
        Ok(())
    }

    #[test]
    fn lock_needs_clean_head_while_update_reads_only_the_declared_local_ref() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let checkout = root.join("custom");
        git(&root, &["init", "-q", "-b", "main"])?;
        let manifest =
            json!({"version":1,"ground":"test","trees":{"app":{"path":checkout,"ref":"release"}}});
        let repos = entries(&root, &manifest)?;
        for update in [false, true] {
            assert!(run(&root, &manifest, &repos, false, update, false).is_err());
        }
        assert!(!checkout.exists());
        fs::create_dir(&checkout)?;
        let first = init_repo(&checkout)?;
        let repos = entries(&root, &manifest)?;
        assert!(run(&root, &manifest, &repos, false, true, false).is_err());
        git(&checkout, &["branch", "release"])?;
        git(
            &checkout,
            &["commit", "--no-gpg-sign", "--allow-empty", "-qm", "next"],
        )?;
        let next = resolve(&checkout, "HEAD")?;
        let preview = run(&root, &manifest, &repos, false, false, true)?;
        let change = &serde_json::from_str::<Value>(&preview)?["changes"][0];
        assert_eq!(change["to"], next);
        assert_eq!(change["path"], json!(checkout));
        assert!(!root.join(LOCK).exists());
        fs::write(checkout.join("dirty"), "local change")?;
        assert!(run(&root, &manifest, &repos, false, false, false).is_err());
        assert!(run(&root, &manifest, &repos, false, true, false)?.contains(&first));
        fs::remove_file(checkout.join("dirty"))?;
        // The declaration disappeared between selection and the attempted write.
        assert!(run(&root, &manifest, &repos, true, true, false).is_err());
        assert!(!root.join(LOCK).exists());
        assert!(!root.join("ground.lock.lock").exists());
        Ok(())
    }

    #[test]
    fn both_modes_revalidate_checkout_markers_and_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        init_repo(&root)?;
        let checkout = root.join("app");
        fs::create_dir(&checkout)?;
        init_repo(&checkout)?;
        let manifest = json!({"version":1,"ground":"test","trees":{"app":{"path":checkout}}});
        let repos = entries(&root, &manifest)?;
        let rejected = || {
            for update in [false, true] {
                assert!(run(&root, &manifest, &repos, false, update, false).is_err());
            }
        };
        let saved = root.join("saved");
        fs::rename(&checkout, &saved)?;
        fs::create_dir(&checkout)?;
        let marker = checkout.join(".git");
        fs::create_dir(&marker)?;
        rejected(); // damaged marker must not fall through to the Ground HEAD
        fs::remove_dir(&marker)?;
        fs::write(
            &marker,
            format!("gitdir: {}\n", saved.join(".git").display()),
        )?;
        rejected(); // linked checkout
        #[cfg(unix)]
        {
            fs::remove_file(&marker)?;
            std::os::unix::fs::symlink(saved.join(".git"), &marker)?;
            rejected();
            fs::remove_file(&marker)?;
            fs::remove_dir(&checkout)?;
            std::os::unix::fs::symlink(&saved, &checkout)?;
            rejected();
        }
        Ok(())
    }
}
