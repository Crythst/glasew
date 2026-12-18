//! Parallel Maven dependency resolution.
//!
//! Features:
//! * BFS graph discovery with POMs fetched in parallel per level
//! * fixed-point conflict resolution (highest version wins, Gradle's default)
//! * BOM / platform imports, enforced platforms and dependency constraints
//! * exclusions, optional dependencies and Maven scope mapping
//! * parallel artifact downloads with checksums and cache reuse

use crate::maven::cache::{FetchStats, Fetcher};
use crate::maven::pom::{EffectivePom, MavenScope, PomLoader};
use crate::maven::version::{compare_versions, filter_dynamic, is_dynamic, max_version};
use crate::model::{Coord, Exclusion, ModuleId};
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct ResolveRoot {
    pub coord: Coord,
    pub exclusions: Vec<Exclusion>,
    pub transitive: bool,
}

#[derive(Clone, Debug)]
pub struct PlatformSpec {
    pub coord: Coord,
    pub enforced: bool,
}

#[derive(Clone, Debug)]
pub struct ConstraintSpec {
    pub module: ModuleId,
    pub version: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Usage {
    Compile,
    Runtime,
}

#[derive(Clone, Debug)]
pub struct ResolveRequest {
    pub roots: Vec<ResolveRoot>,
    pub platforms: Vec<PlatformSpec>,
    pub constraints: Vec<ConstraintSpec>,
    pub usage: Usage,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct ResolvedArtifact {
    pub module: ModuleId,
    pub version: String,
    pub classifier: Option<String>,
    pub ext: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct ResolveResult {
    pub selected: BTreeMap<ModuleId, String>,
    pub poms: BTreeMap<ModuleId, Arc<EffectivePom>>,
    pub artifacts: Vec<ResolvedArtifact>,
    #[allow(dead_code)]
    pub stats: FetchStats,
}

impl ResolveResult {
    pub fn selected_version(&self, module: &ModuleId) -> Option<&str> {
        self.selected.get(module).map(|s| s.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct TraversalKey {
    module: ModuleId,
    exclusions: Vec<Exclusion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct ArtifactRequest {
    module: ModuleId,
    classifier: Option<String>,
    ext: Option<String>,
}

struct Traversal {
    module: ModuleId,
    version: String,
    exclusions: Vec<Exclusion>,
}

struct RootPlan {
    coord: Coord,
    resolved_version: String,
    exclusions: Vec<Exclusion>,
    transitive: bool,
}

pub struct Resolver<'a> {
    fetcher: &'a Fetcher,
    loader: PomLoader<'a>,
    workers: usize,
    dynamic_cache: HashMap<(ModuleId, String), String>,
}

impl<'a> Resolver<'a> {
    pub fn new(fetcher: &'a Fetcher, workers: usize) -> Self {
        Self {
            fetcher,
            loader: PomLoader::new(fetcher),
            workers: workers.max(1),
            dynamic_cache: HashMap::new(),
        }
    }

    pub fn resolve(&mut self, request: &ResolveRequest) -> Result<ResolveResult> {
        // 1. Constraints and platforms.
        let mut constraints: HashMap<ModuleId, String> = HashMap::new();
        let mut forced: HashMap<ModuleId, String> = HashMap::new();

        for c in &request.constraints {
            let version = self.resolve_requested_version(&c.module, &c.version)?;
            insert_max(&mut constraints, &c.module, version);
        }
        for platform in &request.platforms {
            let raw = platform.coord.version.as_deref().ok_or_else(|| {
                anyhow!(
                    "platform dependency {} has no version",
                    platform.coord.module
                )
            })?;
            let version = self.resolve_requested_version(&platform.coord.module, raw)?;
            let bom = self
                .loader
                .load(&platform.coord.module, &version)
                .with_context(|| {
                    format!(
                        "failed to load platform/BOM {}:{}",
                        platform.coord.module, version
                    )
                })?;
            let entries: Vec<(ModuleId, String)> = bom
                .managed
                .iter()
                .filter(|(k, _)| k.classifier.is_none() && k.ext == "jar")
                .map(|(k, v)| (k.module.clone(), v.clone()))
                .collect();
            for (module, managed_version) in entries {
                let version = if is_dynamic(&managed_version) {
                    self.resolve_requested_version(&module, &managed_version)?
                } else {
                    managed_version
                };
                if platform.enforced {
                    insert_max(&mut forced, &module, version);
                } else {
                    insert_max(&mut constraints, &module, version);
                }
            }
        }

        // 2. Root dependencies.
        let mut roots: Vec<RootPlan> = Vec::new();
        for root in &request.roots {
            let module = &root.coord.module;
            let raw_version = match &root.coord.version {
                Some(v) if !v.trim().is_empty() => v.trim().to_string(),
                _ => {
                    if let Some(v) = forced.get(module) {
                        v.clone()
                    } else if let Some(v) = constraints.get(module) {
                        v.clone()
                    } else {
                        bail!(
                            "no version specified for dependency {} (declare a version, a platform/BOM, or a constraint)",
                            module
                        );
                    }
                }
            };
            let resolved_version = self.resolve_requested_version(module, &raw_version)?;
            let mut exclusions: Vec<Exclusion> = root.exclusions.clone();
            normalize_exclusions(&mut exclusions);
            roots.push(RootPlan {
                coord: root.coord.clone(),
                resolved_version,
                exclusions,
                transitive: root.transitive,
            });
        }

        let mut current: HashMap<ModuleId, String> = HashMap::new();
        for root in &roots {
            let module = &root.coord.module;
            let candidate = apply_candidate(&root.resolved_version, module, &constraints, &forced);
            insert_max(&mut current, module, candidate);
        }

        let mut final_selected: BTreeMap<ModuleId, String> = BTreeMap::new();
        let mut final_poms: BTreeMap<ModuleId, Arc<EffectivePom>> = BTreeMap::new();
        let mut final_artifact_requests: BTreeSet<ArtifactRequest> = BTreeSet::new();

        for _iteration in 0..40 {
            let mut wanted: HashMap<ModuleId, String> = HashMap::new();
            let mut artifact_requests: BTreeSet<ArtifactRequest> = BTreeSet::new();
            let mut reachable_poms: BTreeMap<ModuleId, Arc<EffectivePom>> = BTreeMap::new();
            let mut visited: HashSet<TraversalKey> = HashSet::new();
            let mut frontier: Vec<Traversal> = Vec::new();

            for root in &roots {
                let module = &root.coord.module;
                let candidate =
                    apply_candidate(&root.resolved_version, module, &constraints, &forced);
                insert_max(&mut wanted, module, candidate.clone());
                let selected_version = current.get(module).cloned().unwrap_or(candidate);
                artifact_requests.insert(ArtifactRequest {
                    module: module.clone(),
                    classifier: root.coord.classifier.clone(),
                    ext: root.coord.ext.clone(),
                });
                if root.transitive {
                    let key = TraversalKey {
                        module: module.clone(),
                        exclusions: root.exclusions.clone(),
                    };
                    if visited.insert(key) {
                        frontier.push(Traversal {
                            module: module.clone(),
                            version: selected_version,
                            exclusions: root.exclusions.clone(),
                        });
                    }
                }
            }

            let mut level = 0usize;
            while !frontier.is_empty() {
                level += 1;
                if level > 400 {
                    bail!("dependency graph is too deep (possible cycle without exclusions)");
                }
                // Prefetch all POMs needed for this BFS level in parallel.
                let mut missing: Vec<(ModuleId, String)> = Vec::new();
                let mut seen_missing: HashSet<(ModuleId, String)> = HashSet::new();
                for state in &frontier {
                    if self.loader.cached(&state.module, &state.version).is_none() {
                        let key = (state.module.clone(), state.version.clone());
                        if seen_missing.insert(key.clone()) {
                            missing.push(key);
                        }
                    }
                }
                self.prefetch_poms(&missing)?;

                let mut next_frontier: Vec<Traversal> = Vec::new();
                for state in frontier {
                    let pom = self
                        .loader
                        .load(&state.module, &state.version)
                        .with_context(|| {
                            format!(
                                "failed to resolve POM for {}:{}",
                                state.module, state.version
                            )
                        })?;
                    reachable_poms.insert(state.module.clone(), pom.clone());

                    for dep in &pom.dependencies {
                        if dep.optional || !scope_included(&dep.scope, request.usage) {
                            continue;
                        }
                        if state
                            .exclusions
                            .iter()
                            .any(|exclusion| exclusion.matches(&dep.coord.module))
                        {
                            continue;
                        }
                        let raw_version = dep.coord.version.as_deref().ok_or_else(|| {
                            anyhow!(
                                "dependency {} in {}:{} has no version",
                                dep.coord.module,
                                state.module,
                                state.version
                            )
                        })?;
                        let resolved_version =
                            self.resolve_requested_version(&dep.coord.module, raw_version)?;
                        let candidate = apply_candidate(
                            &resolved_version,
                            &dep.coord.module,
                            &constraints,
                            &forced,
                        );
                        insert_max(&mut wanted, &dep.coord.module, candidate.clone());
                        artifact_requests.insert(ArtifactRequest {
                            module: dep.coord.module.clone(),
                            classifier: dep.coord.classifier.clone(),
                            ext: dep.coord.ext.clone(),
                        });
                        let selected_version =
                            current.get(&dep.coord.module).cloned().unwrap_or(candidate);
                        let mut exclusions = state.exclusions.clone();
                        for exclusion in &dep.exclusions {
                            exclusions.push(exclusion.clone());
                        }
                        normalize_exclusions(&mut exclusions);
                        let key = TraversalKey {
                            module: dep.coord.module.clone(),
                            exclusions: exclusions.clone(),
                        };
                        if visited.insert(key) {
                            next_frontier.push(Traversal {
                                module: dep.coord.module.clone(),
                                version: selected_version,
                                exclusions,
                            });
                        }
                    }
                }
                frontier = next_frontier;
            }

            if current == wanted {
                final_selected = wanted.into_iter().collect();
                final_poms = reachable_poms;
                final_artifact_requests = artifact_requests;
                break;
            }
            current = wanted;
            if _iteration == 39 {
                bail!("dependency version conflict resolution did not converge");
            }
        }

        // 3. Collect concrete artifacts and download them in parallel.
        let mut specs: Vec<(ModuleId, String, Option<String>, String)> = Vec::new();
        let mut seen_specs: HashSet<(ModuleId, Option<String>, String)> = HashSet::new();
        for req in &final_artifact_requests {
            let version = final_selected.get(&req.module).cloned().ok_or_else(|| {
                anyhow!(
                    "internal error: missing selected version for {}",
                    req.module
                )
            })?;
            let pom = final_poms.get(&req.module).cloned();
            let packaging = pom.as_ref().map(|p| p.packaging.as_str()).unwrap_or("jar");
            let explicit_ext = req.ext.as_deref();
            if explicit_ext == Some("pom") {
                continue;
            }
            let ext = match explicit_ext {
                Some(e) => e.to_string(),
                None => {
                    if packaging == "pom" {
                        continue;
                    }
                    if is_jar_like(packaging) {
                        "jar".to_string()
                    } else {
                        bail!(
                            "dependency {}:{} uses packaging '{}' which is not supported on a JVM classpath",
                            req.module,
                            version,
                            packaging
                        );
                    }
                }
            };
            if ext == "pom" {
                continue;
            }
            if !seen_specs.insert((req.module.clone(), req.classifier.clone(), ext.clone())) {
                continue;
            }
            specs.push((req.module.clone(), version, req.classifier.clone(), ext));
        }
        specs.sort_by(|a, b| (&a.0, &a.2, &a.3).cmp(&(&b.0, &b.2, &b.3)));

        let results = util::parallel_map(
            &specs,
            self.workers,
            |(module, version, classifier, ext)| {
                self.fetcher
                    .get_artifact(module, version, classifier.as_deref(), Some(ext.as_str()))
                    .with_context(|| {
                        format!(
                            "failed to resolve artifact {}:{} (classifier: {:?}, ext: {})",
                            module, version, classifier, ext
                        )
                    })
            },
        );
        let mut artifacts = Vec::with_capacity(specs.len());
        for ((module, version, classifier, ext), result) in specs.into_iter().zip(results) {
            artifacts.push(ResolvedArtifact {
                module,
                version,
                classifier,
                ext,
                path: result?,
            });
        }

        Ok(ResolveResult {
            selected: final_selected,
            poms: final_poms,
            artifacts,
            stats: self.fetcher.stats(),
        })
    }

    fn prefetch_poms(&mut self, missing: &[(ModuleId, String)]) -> Result<()> {
        if missing.is_empty() {
            return Ok(());
        }
        if missing.len() == 1 || self.workers <= 1 {
            for (module, version) in missing {
                self.fetcher
                    .get_pom_bytes(module, version)
                    .with_context(|| {
                        format!("failed to download POM for {}:{}", module, version)
                    })?;
            }
            return Ok(());
        }
        let fetcher = self.fetcher;
        let results = util::parallel_map(missing, self.workers, |(module, version)| {
            fetcher
                .get_pom_bytes(module, version)
                .with_context(|| format!("failed to download POM for {}:{}", module, version))
        });
        for result in results {
            result?;
        }
        Ok(())
    }

    fn resolve_requested_version(&mut self, module: &ModuleId, spec: &str) -> Result<String> {
        let spec = spec.trim();
        if !is_dynamic(spec) {
            return Ok(spec.to_string());
        }
        let key = (module.clone(), spec.to_string());
        if let Some(resolved) = self.dynamic_cache.get(&key) {
            return Ok(resolved.clone());
        }
        let metadata = self.fetcher.fetch_metadata(module)?.ok_or_else(|| {
            anyhow!(
                "cannot resolve dynamic version '{}' for {}: no maven-metadata.xml found",
                spec,
                module
            )
        })?;
        let mut available = metadata.versions.clone();
        if available.is_empty() {
            if let Some(release) = &metadata.release {
                available.push(release.clone());
            }
            if let Some(latest) = &metadata.latest {
                available.push(latest.clone());
            }
        }
        let resolved = if spec.is_empty() {
            metadata
                .release
                .clone()
                .or_else(|| metadata.latest.clone())
                .or_else(|| max_version(available.iter().map(|s| s.as_str())))
        } else {
            let matching = filter_dynamic(spec, &available);
            max_version(matching.iter().map(|s| s.as_str()))
        };
        let resolved = resolved.ok_or_else(|| {
            anyhow!(
                "no versions of {} match '{}' (available: {})",
                module,
                spec,
                if available.is_empty() {
                    "<none>".to_string()
                } else {
                    available.join(", ")
                }
            )
        })?;
        self.dynamic_cache.insert(key, resolved.clone());
        Ok(resolved)
    }
}

fn insert_max(map: &mut HashMap<ModuleId, String>, module: &ModuleId, version: String) {
    match map.get(module) {
        Some(existing) if compare_versions(existing, &version) != Ordering::Less => {}
        _ => {
            map.insert(module.clone(), version);
        }
    }
}

fn apply_candidate(
    edge_version: &str,
    module: &ModuleId,
    constraints: &HashMap<ModuleId, String>,
    forced: &HashMap<ModuleId, String>,
) -> String {
    if let Some(forced_version) = forced.get(module) {
        return forced_version.clone();
    }
    let mut best = edge_version.to_string();
    if let Some(constraint) = constraints.get(module) {
        if compare_versions(constraint, &best) == Ordering::Greater {
            best = constraint.clone();
        }
    }
    best
}

fn scope_included(scope: &MavenScope, usage: Usage) -> bool {
    match usage {
        Usage::Compile => matches!(scope, MavenScope::Compile),
        Usage::Runtime => matches!(scope, MavenScope::Compile | MavenScope::Runtime),
    }
}

fn normalize_exclusions(exclusions: &mut Vec<Exclusion>) {
    exclusions.sort_by(|a, b| (&a.group, &a.module).cmp(&(&b.group, &b.module)));
    exclusions.dedup();
}

fn is_jar_like(packaging: &str) -> bool {
    matches!(
        packaging,
        "jar" | "bundle" | "maven-plugin" | "ejb" | "orbit" | "eclipse-plugin" | "hk2-jar"
    )
}

/// Render a Gradle-style dependency tree for the given request and result.
pub fn render_dependency_tree(request: &ResolveRequest, result: &ResolveResult) -> String {
    let mut out = String::new();
    let mut visited: HashSet<ModuleId> = HashSet::new();
    let roots: Vec<&ResolveRoot> = request.roots.iter().collect();
    for (idx, root) in roots.iter().enumerate() {
        let last = idx + 1 == roots.len();
        let connector = if last { "\\--- " } else { "+--- " };
        let selected = result.selected_version(&root.coord.module);
        let version = selected.unwrap_or_else(|| root.coord.version.as_deref().unwrap_or("?"));
        let label = module_label(
            &root.coord.module,
            root.coord.version.as_deref(),
            Some(version),
        );
        out.push_str(connector);
        out.push_str(&label);
        if !root.transitive {
            out.push_str(" (not transitive)");
            out.push('\n');
            continue;
        }
        let prefix = if last { "     " } else { "|    " };
        let mut exclusions = root.exclusions.clone();
        normalize_exclusions(&mut exclusions);
        let is_repeat = !visited.insert(root.coord.module.clone());
        if is_repeat {
            out.push_str(" (*)");
            out.push('\n');
            continue;
        }
        out.push('\n');
        render_children(
            &root.coord.module,
            prefix,
            &mut exclusions,
            request.usage,
            result,
            &mut visited,
            &mut out,
        );
    }
    out
}

fn render_children(
    module: &ModuleId,
    prefix: &str,
    exclusions: &[Exclusion],
    usage: Usage,
    result: &ResolveResult,
    visited: &mut HashSet<ModuleId>,
    out: &mut String,
) {
    let Some(pom) = result.poms.get(module) else {
        return;
    };
    let children: Vec<_> = pom
        .dependencies
        .iter()
        .filter(|dep| !dep.optional && scope_included(&dep.scope, usage))
        .filter(|dep| !exclusions.iter().any(|e| e.matches(&dep.coord.module)))
        .filter(|dep| result.selected.contains_key(&dep.coord.module))
        .collect();
    for (idx, dep) in children.iter().enumerate() {
        let last = idx + 1 == children.len();
        let connector = if last { "\\--- " } else { "+--- " };
        let selected = result.selected_version(&dep.coord.module);
        let requested = dep.coord.version.as_deref();
        out.push_str(prefix);
        out.push_str(connector);
        out.push_str(&module_label(&dep.coord.module, requested, selected));
        let mut child_exclusions = exclusions.to_vec();
        for e in &dep.exclusions {
            child_exclusions.push(e.clone());
        }
        normalize_exclusions(&mut child_exclusions);
        if !visited.insert(dep.coord.module.clone()) {
            out.push_str(" (*)\n");
            continue;
        }
        out.push('\n');
        let child_prefix = format!("{}{}", prefix, if last { "     " } else { "|    " });
        render_children(
            &dep.coord.module,
            &child_prefix,
            &child_exclusions,
            usage,
            result,
            visited,
            out,
        );
    }
}

fn module_label(module: &ModuleId, requested: Option<&str>, selected: Option<&str>) -> String {
    match (requested, selected) {
        (Some(req), Some(sel)) if compare_versions(req, sel) != Ordering::Equal => {
            format!("{}:{} -> {}", module, req, sel)
        }
        (_, Some(sel)) => format!("{}:{}", module, sel),
        (Some(req), None) => format!("{}:{}", module, req),
        (None, None) => module.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_selection() {
        let mut constraints = HashMap::new();
        let module = ModuleId::new("g", "a");
        constraints.insert(module.clone(), "2.0".to_string());
        let forced = HashMap::new();
        assert_eq!(
            apply_candidate("1.0", &module, &constraints, &forced),
            "2.0"
        );
        assert_eq!(
            apply_candidate("3.0", &module, &constraints, &forced),
            "3.0"
        );
        let mut forced = HashMap::new();
        forced.insert(module.clone(), "1.5".to_string());
        assert_eq!(
            apply_candidate("3.0", &module, &constraints, &forced),
            "1.5"
        );
    }
}
