//! POM parsing and effective-model construction: parent inheritance,
//! property interpolation, dependencyManagement and BOM imports.

use crate::maven::cache::Fetcher;
use crate::model::{Coord, Exclusion, ModuleId};
use anyhow::{anyhow, bail, Context, Result};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MgmtKey {
    pub module: ModuleId,
    pub classifier: Option<String>,
    pub ext: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MavenScope {
    Compile,
    Runtime,
    Provided,
    Test,
    System,
    Import,
    Other(String),
}

impl MavenScope {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "compile" => MavenScope::Compile,
            "runtime" => MavenScope::Runtime,
            "provided" => MavenScope::Provided,
            "test" => MavenScope::Test,
            "system" => MavenScope::System,
            "import" => MavenScope::Import,
            other => MavenScope::Other(other.to_string()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct EffectiveDep {
    pub coord: Coord,
    pub scope: MavenScope,
    pub optional: bool,
    pub exclusions: Vec<Exclusion>,
}

#[derive(Clone, Debug)]
pub struct EffectivePom {
    pub group: String,
    pub artifact: String,
    pub version: String,
    pub packaging: String,
    pub dependencies: Vec<EffectiveDep>,
    pub managed: BTreeMap<MgmtKey, String>,
    pub properties: BTreeMap<String, String>,
}

// ---------------------------------------------------------------------------
// Minimal XML DOM
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub(crate) struct XmlNode {
    pub(crate) name: String,
    pub(crate) text: String,
    pub(crate) children: Vec<XmlNode>,
}

impl XmlNode {
    pub(crate) fn child(&self, name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.name == name)
    }

    pub(crate) fn children_named<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = &'a XmlNode> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }

    pub(crate) fn child_text(&self, name: &str) -> Option<String> {
        self.child(name).map(|c| c.text.trim().to_string())
    }
}

pub(crate) fn parse_xml(bytes: &[u8]) -> Result<XmlNode> {
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                stack.push(XmlNode {
                    name,
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            Ok(Event::Empty(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                let node = XmlNode {
                    name,
                    text: String::new(),
                    children: Vec::new(),
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok(Event::End(_)) => {
                if let Some(node) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else {
                        root = Some(node);
                    }
                }
            }
            Ok(Event::Text(e)) => {
                let text = e.unescape().context("invalid XML text escape")?;
                if let Some(current) = stack.last_mut() {
                    current.text.push_str(&text);
                }
            }
            Ok(Event::CData(e)) => {
                let text = String::from_utf8_lossy(e.as_ref());
                if let Some(current) = stack.last_mut() {
                    current.text.push_str(&text);
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => return Err(anyhow!("invalid XML in POM: {}", e)),
        }
        buf.clear();
    }
    root.ok_or_else(|| anyhow!("empty XML document"))
}

// ---------------------------------------------------------------------------
// Raw POM
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct RawParent {
    group_id: String,
    artifact_id: String,
    version: String,
}

#[derive(Clone, Debug, Default)]
struct RawDep {
    group_id: Option<String>,
    artifact_id: Option<String>,
    version: Option<String>,
    scope: Option<String>,
    type_: Option<String>,
    classifier: Option<String>,
    optional: bool,
    exclusions: Vec<(Option<String>, Option<String>)>,
}

#[derive(Clone, Debug)]
struct RawPom {
    parent: Option<RawParent>,
    group_id: Option<String>,
    artifact_id: Option<String>,
    version: Option<String>,
    packaging: Option<String>,
    properties: Vec<(String, String)>,
    dep_mgmt: Vec<RawDep>,
    dependencies: Vec<RawDep>,
}

fn parse_raw_dep(node: &XmlNode) -> RawDep {
    let mut dep = RawDep {
        group_id: node.child_text("groupId"),
        artifact_id: node.child_text("artifactId"),
        version: node.child_text("version"),
        scope: node.child_text("scope"),
        type_: node.child_text("type"),
        classifier: node.child_text("classifier"),
        optional: node
            .child_text("optional")
            .map(|s| s.eq_ignore_ascii_case("true"))
            .unwrap_or(false),
        exclusions: Vec::new(),
    };
    if let Some(exclusions) = node.child("exclusions") {
        for ex in exclusions.children_named("exclusion") {
            let group = ex.child_text("groupId").filter(|s| !s.is_empty());
            let module = ex.child_text("artifactId").filter(|s| !s.is_empty());
            dep.exclusions.push((group, module));
        }
    }
    dep
}

fn parse_raw_pom(bytes: &[u8]) -> Result<RawPom> {
    let root = parse_xml(bytes).context("failed to parse POM XML")?;
    let parent = root.child("parent").map(|p| RawParent {
        group_id: p.child_text("groupId").unwrap_or_default(),
        artifact_id: p.child_text("artifactId").unwrap_or_default(),
        version: p.child_text("version").unwrap_or_default(),
    });
    let properties = root
        .child("properties")
        .map(|props| {
            props
                .children
                .iter()
                .map(|c| (c.name.clone(), c.text.trim().to_string()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut dep_mgmt = Vec::new();
    if let Some(mgmt) = root.child("dependencyManagement") {
        if let Some(deps) = mgmt.child("dependencies") {
            for dep in deps.children_named("dependency") {
                dep_mgmt.push(parse_raw_dep(dep));
            }
        }
    }
    let mut dependencies = Vec::new();
    if let Some(deps) = root.child("dependencies") {
        for dep in deps.children_named("dependency") {
            dependencies.push(parse_raw_dep(dep));
        }
    }
    Ok(RawPom {
        parent,
        group_id: root.child_text("groupId"),
        artifact_id: root.child_text("artifactId"),
        version: root.child_text("version"),
        packaging: root.child_text("packaging"),
        properties,
        dep_mgmt,
        dependencies,
    })
}

// ---------------------------------------------------------------------------
// Interpolation
// ---------------------------------------------------------------------------

fn interpolate(input: &str, props: &BTreeMap<String, String>) -> String {
    let mut current = input.to_string();
    for _ in 0..12 {
        if !current.contains("${") {
            break;
        }
        let mut out = String::with_capacity(current.len());
        let chars: Vec<char> = current.chars().collect();
        let mut i = 0;
        let mut changed = false;
        while i < chars.len() {
            if chars[i] == '$' && chars.get(i + 1) == Some(&'{') {
                let mut j = i + 2;
                while j < chars.len() && chars[j] != '}' {
                    j += 1;
                }
                if j < chars.len() {
                    let key: String = chars[i + 2..j].iter().collect();
                    if let Some(value) = lookup_property(&key, props) {
                        out.push_str(&value);
                        i = j + 1;
                        changed = true;
                        continue;
                    } else {
                        out.push_str("${");
                        out.push_str(&key);
                        out.push('}');
                        i = j + 1;
                        continue;
                    }
                }
            }
            out.push(chars[i]);
            i += 1;
        }
        current = out;
        if !changed {
            break;
        }
    }
    current
}

fn lookup_property(key: &str, props: &BTreeMap<String, String>) -> Option<String> {
    if let Some(v) = props.get(key) {
        return Some(v.clone());
    }
    if let Some(env_key) = key.strip_prefix("env.") {
        if let Ok(v) = std::env::var(env_key) {
            return Some(v);
        }
    }
    None
}

fn interp_opt(value: &Option<String>, props: &BTreeMap<String, String>) -> Option<String> {
    value.as_ref().map(|s| interpolate(s.trim(), props))
}

// ---------------------------------------------------------------------------
// Effective POM loader
// ---------------------------------------------------------------------------

pub struct PomLoader<'a> {
    fetcher: &'a Fetcher,
    cache: HashMap<(ModuleId, String), Arc<EffectivePom>>,
    loading: HashSet<(ModuleId, String)>,
}

impl<'a> PomLoader<'a> {
    pub fn new(fetcher: &'a Fetcher) -> Self {
        Self {
            fetcher,
            cache: HashMap::new(),
            loading: HashSet::new(),
        }
    }

    pub fn cached(&self, module: &ModuleId, version: &str) -> Option<Arc<EffectivePom>> {
        self.cache
            .get(&(module.clone(), version.to_string()))
            .cloned()
    }

    pub fn load(&mut self, module: &ModuleId, version: &str) -> Result<Arc<EffectivePom>> {
        let key = (module.clone(), version.to_string());
        if let Some(pom) = self.cache.get(&key) {
            return Ok(pom.clone());
        }
        if !self.loading.insert(key.clone()) {
            bail!(
                "cyclic POM parent or BOM import involving {}:{}",
                module,
                version
            );
        }
        let result = (|| -> Result<EffectivePom> {
            let bytes = self
                .fetcher
                .get_pom_bytes(module, version)
                .with_context(|| format!("failed to load POM for {}:{}", module, version))?;
            let raw = parse_raw_pom(&bytes)
                .with_context(|| format!("failed to parse POM for {}:{}", module, version))?;
            self.build_effective(module, version, raw)
        })();
        self.loading.remove(&key);
        let pom = Arc::new(result?);
        self.cache.insert(key, pom.clone());
        Ok(pom)
    }

    fn build_effective(
        &mut self,
        module: &ModuleId,
        version: &str,
        raw: RawPom,
    ) -> Result<EffectivePom> {
        let mut inherited_props: BTreeMap<String, String> = BTreeMap::new();
        let mut inherited_mgmt: BTreeMap<MgmtKey, String> = BTreeMap::new();
        let mut inherited_group: Option<String> = None;
        let mut inherited_version: Option<String> = None;
        let mut parent_info: Option<(String, String, String)> = None;
        if let Some(parent) = &raw.parent {
            if parent.group_id.is_empty()
                || parent.artifact_id.is_empty()
                || parent.version.is_empty()
            {
                bail!(
                    "POM {}:{} has an incomplete <parent> section",
                    module,
                    version
                );
            }
            let parent_module = ModuleId::new(&parent.group_id, &parent.artifact_id);
            let parent_pom = self
                .load(&parent_module, &parent.version)
                .with_context(|| {
                    format!(
                        "failed to resolve parent POM {}:{} of {}:{}",
                        parent_module, parent.version, module, version
                    )
                })?;
            inherited_props = parent_pom.properties.clone();
            inherited_mgmt = parent_pom.managed.clone();
            inherited_group = Some(parent_pom.group.clone());
            inherited_version = Some(parent_pom.version.clone());
            parent_info = Some((
                parent_pom.group.clone(),
                parent_pom.artifact.clone(),
                parent_pom.version.clone(),
            ));
        }

        let artifact = raw
            .artifact_id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| module.name.clone());

        let mut props = inherited_props;
        for (k, v) in &raw.properties {
            props.insert(k.clone(), v.clone());
        }
        let packaging_raw = raw.packaging.clone().unwrap_or_else(|| "jar".to_string());
        let packaging = interpolate(&packaging_raw, &props).trim().to_string();
        let packaging = if packaging.is_empty() {
            "jar".to_string()
        } else {
            packaging
        };

        let group_raw = raw
            .group_id
            .clone()
            .filter(|s| !s.is_empty())
            .or(inherited_group)
            .unwrap_or_else(|| module.group.clone());
        let version_raw = raw
            .version
            .clone()
            .filter(|s| !s.is_empty())
            .or(inherited_version)
            .unwrap_or_else(|| version.to_string());
        let mut group = interpolate(group_raw.trim(), &props);
        let mut pom_version = interpolate(version_raw.trim(), &props);

        // Built-in properties. They intentionally override user properties
        // with the same name, mirroring Maven's model interpolation.
        insert_builtin_props(
            &mut props,
            &group,
            &artifact,
            &pom_version,
            &packaging,
            &parent_info,
        );

        // Resolve property values now that built-ins are available, then
        // interpolate group/version once more.
        let keys: Vec<String> = props.keys().cloned().collect();
        for key in keys {
            if key.starts_with("project.") || key.starts_with("pom.") || key.starts_with("parent.")
            {
                continue;
            }
            if let Some(raw_value) = props.get(&key).cloned() {
                let resolved = interpolate(&raw_value, &props);
                props.insert(key, resolved);
            }
        }
        group = interpolate(&group, &props);
        pom_version = interpolate(&pom_version, &props);
        insert_builtin_props(
            &mut props,
            &group,
            &artifact,
            &pom_version,
            &packaging,
            &parent_info,
        );

        // Effective dependencyManagement.
        let mut managed = inherited_mgmt;
        let mut own_explicit: HashSet<MgmtKey> = HashSet::new();
        let mut imports: Vec<(ModuleId, String)> = Vec::new();
        for dep in &raw.dep_mgmt {
            let scope_raw = interp_opt(&dep.scope, &props).unwrap_or_else(|| "compile".into());
            let scope = MavenScope::parse(&scope_raw);
            let type_raw = interp_opt(&dep.type_, &props).unwrap_or_else(|| "jar".into());
            let type_norm = normalize_type(&type_raw);
            if scope == MavenScope::Import {
                let g = interp_opt(&dep.group_id, &props).unwrap_or_default();
                let a = interp_opt(&dep.artifact_id, &props).unwrap_or_default();
                let v = interp_opt(&dep.version, &props).unwrap_or_default();
                if !g.is_empty() && !a.is_empty() && !v.is_empty() {
                    imports.push((ModuleId::new(g, a), v));
                }
                continue;
            }
            let Some(g) = interp_opt(&dep.group_id, &props).filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(a) = interp_opt(&dep.artifact_id, &props).filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(v) = interp_opt(&dep.version, &props).filter(|s| !s.is_empty()) else {
                continue;
            };
            let classifier = interp_opt(&dep.classifier, &props).filter(|s| !s.is_empty());
            let key = MgmtKey {
                module: ModuleId::new(g, a),
                classifier,
                ext: type_norm.clone(),
            };
            managed.insert(key.clone(), v);
            own_explicit.insert(key);
        }
        for (bom_module, bom_version) in imports {
            let bom = self.load(&bom_module, &bom_version).with_context(|| {
                format!(
                    "failed to import BOM {}:{} used by {}:{}",
                    bom_module, bom_version, module, version
                )
            })?;
            for (key, value) in &bom.managed {
                if !own_explicit.contains(key) {
                    managed.insert(key.clone(), value.clone());
                }
            }
        }

        // Dependencies with versions resolved through this POM's own
        // dependencyManagement.
        let mut dependencies = Vec::new();
        for dep in &raw.dependencies {
            let Some(g) = interp_opt(&dep.group_id, &props).filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(a) = interp_opt(&dep.artifact_id, &props).filter(|s| !s.is_empty()) else {
                continue;
            };
            let dep_module = ModuleId::new(g, a);
            let scope = MavenScope::parse(
                &interp_opt(&dep.scope, &props).unwrap_or_else(|| "compile".into()),
            );
            let type_raw = interp_opt(&dep.type_, &props).unwrap_or_else(|| "jar".into());
            let type_norm = normalize_type(&type_raw);
            let classifier = interp_opt(&dep.classifier, &props).filter(|s| !s.is_empty());
            let version = match interp_opt(&dep.version, &props).filter(|s| !s.is_empty()) {
                Some(v) => v,
                None => {
                    let lookup_classifier = if type_raw == "test-jar" && classifier.is_none() {
                        Some("tests")
                    } else {
                        classifier.as_deref()
                    };
                    let key = MgmtKey {
                        module: dep_module.clone(),
                        classifier: lookup_classifier.map(|s| s.to_string()),
                        ext: type_norm.clone(),
                    };
                    managed
                        .get(&key)
                        .cloned()
                        .or_else(|| {
                            managed
                                .iter()
                                .find(|(k, _)| {
                                    k.module == dep_module && k.classifier.is_none() && k.ext == "jar"
                                })
                                .map(|(_, v)| v.clone())
                        })
                        .ok_or_else(|| {
                            anyhow!(
                                "dependency {}:{} in POM {}:{} has no version and is not managed by dependencyManagement",
                                dep_module,
                                type_raw,
                                module,
                                version
                            )
                        })?
                }
            };
            let (effective_classifier, ext) = effective_artifact_coordinates(&type_raw, classifier);
            let exclusions = dep
                .exclusions
                .iter()
                .map(|(group, module_name)| Exclusion {
                    group: interp_opt(group, &props).filter(|s| !s.is_empty()),
                    module: interp_opt(module_name, &props).filter(|s| !s.is_empty()),
                })
                .collect();
            dependencies.push(EffectiveDep {
                coord: Coord {
                    module: dep_module,
                    version: Some(version),
                    classifier: effective_classifier,
                    ext,
                },
                scope,
                optional: dep.optional,
                exclusions,
            });
        }

        Ok(EffectivePom {
            group,
            artifact,
            version: pom_version,
            packaging,
            dependencies,
            managed,
            properties: props,
        })
    }
}

fn insert_builtin_props(
    props: &mut BTreeMap<String, String>,
    group: &str,
    artifact: &str,
    version: &str,
    packaging: &str,
    parent: &Option<(String, String, String)>,
) {
    for prefix in ["project", "pom"] {
        props.insert(format!("{}.groupId", prefix), group.to_string());
        props.insert(format!("{}.artifactId", prefix), artifact.to_string());
        props.insert(format!("{}.version", prefix), version.to_string());
        props.insert(format!("{}.packaging", prefix), packaging.to_string());
    }
    props.insert("groupId".into(), group.to_string());
    props.insert("artifactId".into(), artifact.to_string());
    props.insert("version".into(), version.to_string());
    props.insert("packaging".into(), packaging.to_string());
    if let Some((pg, pa, pv)) = parent {
        for prefix in ["project.parent", "parent"] {
            props.insert(format!("{}.groupId", prefix), pg.clone());
            props.insert(format!("{}.artifactId", prefix), pa.clone());
            props.insert(format!("{}.version", prefix), pv.clone());
        }
    }
}

fn normalize_type(type_raw: &str) -> String {
    let t = type_raw.trim().to_ascii_lowercase();
    match t.as_str() {
        "" | "jar" | "bundle" | "ejb" | "maven-plugin" | "test-jar" => "jar".to_string(),
        other => other.to_string(),
    }
}

/// Returns (classifier, extension override) for the artifact referenced by a
/// POM dependency type.
fn effective_artifact_coordinates(
    type_raw: &str,
    classifier: Option<String>,
) -> (Option<String>, Option<String>) {
    match type_raw.trim().to_ascii_lowercase().as_str() {
        "" | "jar" | "bundle" | "ejb" | "maven-plugin" => (classifier, None),
        "test-jar" => {
            let cls = classifier.or_else(|| Some("tests".to_string()));
            (cls, None)
        }
        "pom" => (classifier, Some("pom".to_string())),
        other => (classifier, Some(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script;

    #[test]
    fn xml_dom_and_interpolation() {
        let xml = br#"<?xml version="1.0"?>
        <project xmlns="http://maven.apache.org/POM/4.0.0">
          <groupId>g</groupId><artifactId>a</artifactId><version>1.0</version>
          <properties><x>hello</x></properties>
          <dependencies><dependency><groupId>j</groupId><artifactId>k</artifactId><version>${x}</version></dependency></dependencies>
        </project>"#;
        let raw = parse_raw_pom(xml).unwrap();
        assert_eq!(raw.dependencies.len(), 1);
        assert_eq!(raw.properties[0], ("x".into(), "hello".into()));
        let mut props = BTreeMap::new();
        props.insert("x".into(), "1.2.3".into());
        assert_eq!(interpolate("${x}-${missing}", &props), "1.2.3-${missing}");
    }

    #[test]
    fn parses_gradle_script_as_smoke() {
        let _ = script::parse_script("plugins { id 'java' }").unwrap();
    }
}
