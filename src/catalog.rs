//! Gradle version catalog (`gradle/libs.versions.toml`) support.

use anyhow::{anyhow, Context, Result};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, Debug, Default)]
pub struct VersionCatalog {
    versions: BTreeMap<String, String>,
    libraries: BTreeMap<String, String>,
    bundles: BTreeMap<String, Vec<String>>,
    plugins: BTreeMap<String, CatalogPlugin>,
}

#[derive(Clone, Debug)]
pub struct CatalogPlugin {
    pub id: String,
    pub version: Option<String>,
}

fn normalize(alias: &str) -> String {
    let mut out = String::with_capacity(alias.len());
    let mut last_dot = false;
    for ch in alias.chars() {
        let ch = if ch == '-' || ch == '_' { '.' } else { ch };
        if ch == '.' {
            if last_dot {
                continue;
            }
            last_dot = true;
        } else {
            last_dot = false;
        }
        out.push(ch);
    }
    out
}

impl VersionCatalog {
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join("gradle/libs.versions.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let doc: toml::Value = text
            .parse()
            .with_context(|| format!("failed to parse {}", path.display()))?;
        let table = doc
            .as_table()
            .ok_or_else(|| anyhow!("{} must contain a TOML table", path.display()))?;

        let mut catalog = VersionCatalog::default();

        if let Some(versions) = table.get("versions").and_then(|v| v.as_table()) {
            for (key, value) in versions {
                if let Some(s) = value.as_str() {
                    catalog.versions.insert(normalize(key), s.to_string());
                }
            }
        }

        if let Some(libraries) = table.get("libraries").and_then(|v| v.as_table()) {
            // First pass: direct entries.
            for (key, value) in libraries {
                match value {
                    toml::Value::String(notation) => {
                        catalog.libraries.insert(normalize(key), notation.clone());
                    }
                    toml::Value::Table(entry) => {
                        if let Some(coord) = catalog.library_from_table(entry)? {
                            catalog.libraries.insert(normalize(key), coord);
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(bundles) = table.get("bundles").and_then(|v| v.as_table()) {
            for (key, value) in bundles {
                let Some(items) = value.as_array() else {
                    continue;
                };
                let mut coords = Vec::new();
                for item in items {
                    let Some(alias) = item.as_str() else {
                        continue;
                    };
                    let norm = normalize(alias);
                    if let Some(coord) = catalog.libraries.get(&norm) {
                        coords.push(coord.clone());
                    } else {
                        return Err(anyhow!(
                            "version catalog bundle '{}' references unknown library '{}'",
                            key,
                            alias
                        ));
                    }
                }
                catalog.bundles.insert(normalize(key), coords);
            }
        }

        if let Some(plugins) = table.get("plugins").and_then(|v| v.as_table()) {
            for (key, value) in plugins {
                let Some(entry) = value.as_table() else {
                    continue;
                };
                let Some(id) = entry.get("id").and_then(|v| v.as_str()) else {
                    continue;
                };
                let version = match entry.get("version") {
                    Some(v) => catalog.version_value(v)?,
                    None => None,
                };
                catalog.plugins.insert(
                    normalize(key),
                    CatalogPlugin {
                        id: id.to_string(),
                        version,
                    },
                );
            }
        }

        Ok(catalog)
    }

    fn library_from_table(
        &self,
        entry: &toml::map::Map<String, toml::Value>,
    ) -> Result<Option<String>> {
        let (group, name) = if let Some(module) = entry.get("module").and_then(|v| v.as_str()) {
            let Some((g, a)) = module.split_once(':') else {
                return Err(anyhow!("invalid catalog module notation '{}'", module));
            };
            (g.to_string(), a.to_string())
        } else {
            let group = entry.get("group").and_then(|v| v.as_str());
            let name = entry.get("name").and_then(|v| v.as_str());
            match (group, name) {
                (Some(g), Some(n)) => (g.to_string(), n.to_string()),
                _ => return Ok(None),
            }
        };
        let version = match entry.get("version") {
            Some(v) => self.version_value(v)?,
            None => None,
        };
        Ok(Some(match version {
            Some(v) if !v.is_empty() => format!("{}:{}:{}", group, name, v),
            _ => format!("{}:{}", group, name),
        }))
    }

    fn version_value(&self, value: &toml::Value) -> Result<Option<String>> {
        match value {
            toml::Value::String(s) => Ok(Some(s.clone())),
            toml::Value::Table(t) => {
                if let Some(reference) = t.get("ref").and_then(|v| v.as_str()) {
                    let norm = normalize(reference);
                    return self.versions.get(&norm).cloned().map(Some).ok_or_else(|| {
                        anyhow!("catalog version reference '{}' not found", reference)
                    });
                }
                for key in ["strictly", "require", "prefer"] {
                    if let Some(s) = t.get(key).and_then(|v| v.as_str()) {
                        return Ok(Some(s.to_string()));
                    }
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    pub fn version(&self, segments: &[String]) -> Option<&str> {
        self.versions.get(&segments.join(".")).map(|s| s.as_str())
    }

    pub fn library(&self, segments: &[String]) -> Option<&str> {
        self.libraries.get(&segments.join(".")).map(|s| s.as_str())
    }

    pub fn bundle(&self, segments: &[String]) -> Option<&[String]> {
        self.bundles.get(&segments.join(".")).map(|v| v.as_slice())
    }

    pub fn plugin(&self, segments: &[String]) -> Option<&CatalogPlugin> {
        self.plugins.get(&segments.join("."))
    }
}
