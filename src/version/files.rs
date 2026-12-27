//! Locate only the selected string tokens. Do not reserialize the rest of a
//! project's manifest or modify registry dependencies with the same name.
use super::Edit;
use crate::util::stat;
use anyhow::{bail, ensure, Context, Result};
use serde::de::{self, Deserialize, MapAccess, Visitor};
use serde_json::{value::RawValue, Value};
use std::{collections::BTreeMap, fmt, fs, ops::Range, path::Path};
use toml_edit::{ImDocument, Item};

pub(super) fn read(path: &Path) -> Result<String> {
    ensure!(
        fs::symlink_metadata(path)?.is_file() && path.canonicalize()? == path,
        "Expected a regular file without symlinks: {}",
        path.display()
    );
    fs::read_to_string(path).with_context(|| format!("Cannot read {}", path.display()))
}

struct Object<'a>(BTreeMap<String, &'a RawValue>);

impl<'de> Deserialize<'de> for Object<'de> {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = Object<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, &'de RawValue>()? {
                    if fields.insert(key.clone(), value).is_some() {
                        return Err(de::Error::custom(format!("Duplicate key: {key}")));
                    }
                }
                Ok(Object(fields))
            }
        }
        d.deserialize_map(Fields)
    }
}

struct Token {
    value: String,
    span: Range<usize>,
}

fn json_token(text: &str, keys: &[&str]) -> Result<Token> {
    let mut raw = text;
    for key in keys {
        let Object(fields) = serde_json::from_str(raw)?;
        raw = fields
            .get(*key)
            .with_context(|| format!("Missing JSON field: {key}"))?
            .get();
    }
    let start = raw.as_ptr() as usize - text.as_ptr() as usize;
    Ok(Token {
        value: serde_json::from_str(raw)?,
        span: start..start + raw.len(),
    })
}

fn toml_token(item: &Item) -> Result<Token> {
    Ok(Token {
        value: item
            .as_str()
            .context("Expected a literal TOML version string")?
            .to_owned(),
        span: item.span().context("Missing TOML version location")?,
    })
}

fn edit(path: &Path, before: String, mut tokens: Vec<Token>, version: &str, edits: &mut Vec<Edit>) {
    let mut after = before.clone();
    tokens.sort_by_key(|t| std::cmp::Reverse(t.span.start));
    for token in tokens {
        if token.value != version {
            let quote = if before[token.span.clone()].starts_with('\'') {
                '\''
            } else {
                '"'
            };
            after.replace_range(token.span, &format!("{quote}{version}{quote}"));
        }
    }
    if before != after {
        edits.push(Edit {
            path: path.to_owned(),
            before,
            after,
        });
    }
}

fn cargo_lock(text: &str, name: &str, old: &str, new: &str) -> Result<Token> {
    let doc = ImDocument::parse(text)?;
    let packages = doc
        .get("package")
        .and_then(Item::as_array_of_tables)
        .context("Missing Cargo.lock packages")?;
    let mut local = packages.iter().filter(|p| {
        p.get("name").and_then(Item::as_str) == Some(name) && !p.contains_key("source")
    });
    let package = local.next().context("Missing local Cargo.lock package")?;
    ensure!(local.next().is_none(), "Ambiguous local Cargo.lock package");
    let token = toml_token(
        package
            .get("version")
            .context("Missing Cargo.lock version")?,
    )?;
    ensure!(
        token.value == old || token.value == new,
        "Cargo.lock is out of sync with Cargo.toml"
    );
    if token.value != new {
        let reference = format!("{name} {}", token.value);
        ensure!(
            !packages
                .iter()
                .filter_map(|p| p.get("dependencies")?.as_array())
                .flatten()
                .any(|d| d.as_str() == Some(&reference)),
            "Version-qualified Cargo.lock dependency; update the workspace manually"
        );
    }
    Ok(token)
}

fn npm_lock(text: &str) -> Result<Vec<Token>> {
    let Object(fields) = serde_json::from_str(text)?;
    let mut tokens = vec![json_token(text, &["version"])?];
    if fields.contains_key("packages") {
        tokens.push(json_token(text, &["packages", "", "version"])?);
    }
    Ok(tokens)
}

pub(super) fn plan(
    dir: &Path,
    spec: &Value,
    version: &str,
    edits: &mut Vec<Edit>,
) -> Result<String> {
    let file = if let Some(file) = spec["versionFile"].as_str() {
        file
    } else {
        let mut found = Vec::new();
        for file in ["Cargo.toml", "package.json", "pyproject.toml"] {
            if stat(&dir.join(file))?.is_some() {
                found.push(file);
            }
        }
        ensure!(
            found.len() == 1,
            "Expected one project manifest; specify versionFile and versionField (found {found:?})"
        );
        found[0]
    };
    let path = dir.join(file);
    for parent in path.parent().unwrap().ancestors().take_while(|p| *p != dir) {
        ensure!(
            stat(&parent.join(".git"))?.is_none(),
            "Nested checkout in versionFile: {file}"
        );
    }
    let before = read(&path)?;
    let field = spec["versionField"].as_str();
    let mut package = None;
    let token = if file.ends_with(".json") {
        json_token(
            &before,
            &field.unwrap_or("version").split('.').collect::<Vec<_>>(),
        )?
    } else {
        let doc = ImDocument::parse(before.as_str())?;
        let field = field.unwrap_or_else(|| {
            if file == "Cargo.toml" {
                "package.version"
            } else if doc.get("project").is_some() {
                "project.version"
            } else {
                "tool.poetry.version"
            }
        });
        if file == "Cargo.toml" && field == "package.version" {
            package = doc
                .get("package")
                .and_then(|v| v.get("name"))
                .and_then(Item::as_str)
                .map(str::to_owned);
        }
        let item = field
            .split('.')
            .try_fold(doc.as_item(), |item, key| item.get(key))
            .with_context(|| format!("Missing TOML field: {field}"))?;
        toml_token(item)?
    };
    let old = token.value.clone();
    edit(&path, before, vec![token], version, edits);
    let locks: &[&str] = match (file, field) {
        ("Cargo.toml", None | Some("package.version")) => &["Cargo.lock"],
        ("package.json", None | Some("version")) => &["package-lock.json", "npm-shrinkwrap.json"],
        _ => &[],
    };
    for lock in locks {
        let path = dir.join(lock);
        if stat(&path)?.is_none() {
            continue;
        }
        let text = read(&path)?;
        let tokens = if *lock == "Cargo.lock" {
            vec![cargo_lock(
                &text,
                package.as_deref().context("Missing package.name")?,
                &old,
                version,
            )?]
        } else {
            let tokens = npm_lock(&text)?;
            if tokens.iter().any(|t| t.value != old && t.value != version) {
                bail!("{lock} is out of sync with package.json");
            }
            tokens
        };
        edit(&path, text, tokens, version, edits);
    }
    Ok(old)
}
