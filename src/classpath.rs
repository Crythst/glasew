//! Classpath assembly for compile/runtime/test/annotation-processor
//! configurations, including transitive project dependencies.

use crate::loader::Build;
use crate::maven::cache::{FetchStats, Fetcher};
use crate::maven::resolver::{
    render_dependency_tree, ConstraintSpec, PlatformSpec, ResolveRequest, ResolveResult,
    ResolveRoot, Resolver, Usage,
};
use crate::model::{DepKind, DependencyEntry, ModuleId, Project};
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CpKind {
    MainCompile,
    MainRuntime,
    TestCompile,
    TestRuntime,
    AnnotationProcessor,
    TestAnnotationProcessor,
}

impl CpKind {
    pub fn usage(self) -> Usage {
        match self {
            CpKind::MainCompile | CpKind::TestCompile => Usage::Compile,
            CpKind::MainRuntime
            | CpKind::TestRuntime
            | CpKind::AnnotationProcessor
            | CpKind::TestAnnotationProcessor => Usage::Runtime,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CpKind::MainCompile => "compileClasspath",
            CpKind::MainRuntime => "runtimeClasspath",
            CpKind::TestCompile => "testCompileClasspath",
            CpKind::TestRuntime => "testRuntimeClasspath",
            CpKind::AnnotationProcessor => "annotationProcessor",
            CpKind::TestAnnotationProcessor => "testAnnotationProcessor",
        }
    }

    pub fn is_ap(self) -> bool {
        matches!(
            self,
            CpKind::AnnotationProcessor | CpKind::TestAnnotationProcessor
        )
    }
}

#[derive(Clone, Debug, Default)]
pub struct Classpath {
    pub entries: Vec<PathBuf>,
    /// Annotation processor path (only populated for compile classpaths).
    pub ap_path: Vec<PathBuf>,
    pub modules: BTreeMap<ModuleId, String>,
}

pub struct ClasspathManager {
    pub cache_dir: PathBuf,
    pub workers: usize,
    pub offline: bool,
    pub refresh: bool,
    cache: Mutex<HashMap<(String, CpKind), Arc<Classpath>>>,
}

struct BuilderState {
    roots: Vec<ResolveRoot>,
    platforms: Vec<PlatformSpec>,
    constraints: Vec<ConstraintSpec>,
    files: Vec<PathBuf>,
    visited: HashSet<(String, Usage)>,
    warned_files: HashSet<PathBuf>,
}

impl BuilderState {
    fn new() -> Self {
        Self {
            roots: Vec::new(),
            platforms: Vec::new(),
            constraints: Vec::new(),
            files: Vec::new(),
            visited: HashSet::new(),
            warned_files: HashSet::new(),
        }
    }

    fn add_file(&mut self, path: PathBuf) {
        if self.files.contains(&path) {
            return;
        }
        if path.exists() {
            self.files.push(path);
        } else if self.warned_files.insert(path.clone()) {
            util::warn(format!(
                "file dependency does not exist: {}",
                path.display()
            ));
        }
    }

    /// Project outputs may not exist yet when a dependency report is rendered;
    /// keep them on the classpath without warning.
    fn add_output(&mut self, path: PathBuf) {
        if !self.files.contains(&path) {
            self.files.push(path);
        }
    }
}

const MAIN_COMPILE_CONFIGS: &[&str] = &["api", "implementation", "compileOnly", "compileOnlyApi"];
const MAIN_RUNTIME_CONFIGS: &[&str] = &["api", "implementation", "runtimeOnly"];
const TEST_COMPILE_CONFIGS: &[&str] = &["testImplementation", "testCompileOnly"];
const TEST_RUNTIME_CONFIGS: &[&str] = &["testImplementation", "testRuntimeOnly"];

impl ClasspathManager {
    pub fn new(cache_dir: PathBuf, workers: usize, offline: bool, refresh: bool) -> Self {
        Self {
            cache_dir,
            workers: workers.max(1),
            offline,
            refresh,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn resolve(
        &self,
        build: &Build,
        project_path: &str,
        kind: CpKind,
    ) -> Result<Arc<Classpath>> {
        let key = (project_path.to_string(), kind);
        if let Some(cp) = self.cache.lock().unwrap().get(&key).cloned() {
            return Ok(cp);
        }
        let cp = Arc::new(self.resolve_uncached(build, project_path, kind)?);
        self.cache.lock().unwrap().insert(key, cp.clone());
        Ok(cp)
    }

    fn resolve_uncached(
        &self,
        build: &Build,
        project_path: &str,
        kind: CpKind,
    ) -> Result<Classpath> {
        let started = std::time::Instant::now();
        let project = build
            .project(project_path)
            .ok_or_else(|| anyhow!("project '{}' not found", project_path))?;
        let (request, mut files) = self.prepare_request(build, project, kind)?;

        let (result, stats) = if request.roots.is_empty() {
            (
                ResolveResult {
                    selected: BTreeMap::new(),
                    poms: BTreeMap::new(),
                    artifacts: Vec::new(),
                    stats: FetchStats::default(),
                },
                FetchStats::default(),
            )
        } else {
            let fetcher = Fetcher::new(
                self.cache_dir.clone(),
                project.repositories.clone(),
                self.offline,
                self.refresh,
                self.workers,
            );
            let mut resolver = Resolver::new(&fetcher, self.workers);
            let result = resolver.resolve(&request).with_context(|| {
                format!(
                    "failed to resolve {} for project {}",
                    kind.label(),
                    project.path
                )
            })?;
            let stats = fetcher.stats();
            (result, stats)
        };

        let mut entries: Vec<PathBuf> = result.artifacts.iter().map(|a| a.path.clone()).collect();
        for file in files.drain(..) {
            if !entries.contains(&file) {
                entries.push(file);
            }
        }
        // Different local caches may hold the same jar file (for example an
        // ASM jar reused by both dependency resolution and Loom's classpath).
        // Fabric Loader rejects duplicate classes with the same file name, so
        // keep only the first entry for each jar name.
        let mut seen_names = HashSet::new();
        entries.retain(|path| {
            if path.is_dir() || path.extension().and_then(|e| e.to_str()) != Some("jar") {
                return true;
            }
            path.file_name()
                .map(|name| seen_names.insert(name.to_os_string()))
                .unwrap_or(true)
        });

        let ap_path = if kind.is_ap() {
            entries.clone()
        } else {
            let ap_kind = if matches!(kind, CpKind::TestCompile | CpKind::TestRuntime) {
                CpKind::TestAnnotationProcessor
            } else {
                CpKind::AnnotationProcessor
            };
            let ap_cp = self.resolve(build, project_path, ap_kind)?;
            ap_cp.entries.clone()
        };

        if util::info_enabled() && !result.artifacts.is_empty() {
            util::info(format!(
                "glasew: {} for project {}: {} artifacts ({} downloaded, {} reused from local caches) in {}",
                kind.label(),
                project.path,
                result.artifacts.len(),
                stats.total_downloaded(),
                stats.total_reused(),
                util::format_duration(started.elapsed())
            ));
        }

        let _ = stats;
        Ok(Classpath {
            entries,
            ap_path,
            modules: result.selected.into_iter().collect(),
        })
    }

    /// Assemble the resolver request and non-module classpath entries (project
    /// output directories and file dependencies) for one classpath kind.
    fn prepare_request(
        &self,
        build: &Build,
        project: &Project,
        kind: CpKind,
    ) -> Result<(ResolveRequest, Vec<PathBuf>)> {
        let usage = kind.usage();
        let mut state = BuilderState::new();

        // Project outputs that belong on this classpath but are not Maven
        // modules.
        match kind {
            CpKind::TestCompile => {
                state.add_output(project.classes_dir(false));
            }
            CpKind::TestRuntime => {
                state.add_output(project.classes_dir(false));
                state.add_output(project.resources_output_dir(false));
            }
            _ => {}
        }

        // Fabric Loom compatibility: reuse the Minecraft jar and Mojang
        // library jars that Loom already prepared in the Gradle caches.
        if project.plugins.contains("fabric-loom")
            && matches!(
                kind,
                CpKind::MainCompile
                    | CpKind::MainRuntime
                    | CpKind::TestCompile
                    | CpKind::TestRuntime
            )
        {
            add_loom_classpath(
                project,
                &mut state,
                self.offline,
                self.refresh,
                self.workers,
            )?;
        }

        match kind {
            CpKind::MainCompile => {
                collect_from_project(
                    build,
                    &mut state,
                    project,
                    MAIN_COMPILE_CONFIGS,
                    Usage::Compile,
                )?;
            }
            CpKind::MainRuntime => {
                collect_from_project(
                    build,
                    &mut state,
                    project,
                    MAIN_RUNTIME_CONFIGS,
                    Usage::Runtime,
                )?;
            }
            CpKind::TestCompile => {
                collect_from_project(
                    build,
                    &mut state,
                    project,
                    MAIN_COMPILE_CONFIGS,
                    Usage::Compile,
                )?;
                collect_from_project(
                    build,
                    &mut state,
                    project,
                    TEST_COMPILE_CONFIGS,
                    Usage::Compile,
                )?;
            }
            CpKind::TestRuntime => {
                collect_from_project(
                    build,
                    &mut state,
                    project,
                    MAIN_RUNTIME_CONFIGS,
                    Usage::Runtime,
                )?;
                collect_from_project(
                    build,
                    &mut state,
                    project,
                    TEST_RUNTIME_CONFIGS,
                    Usage::Runtime,
                )?;
            }
            CpKind::AnnotationProcessor => {
                collect_from_project(
                    build,
                    &mut state,
                    project,
                    &["annotationProcessor"],
                    Usage::Runtime,
                )?;
            }
            CpKind::TestAnnotationProcessor => {
                collect_from_project(
                    build,
                    &mut state,
                    project,
                    &["annotationProcessor", "testAnnotationProcessor"],
                    Usage::Runtime,
                )?;
            }
        }

        let files = state.files;
        Ok((
            ResolveRequest {
                roots: state.roots,
                platforms: state.platforms,
                constraints: state.constraints,
                usage,
            },
            files,
        ))
    }

    /// Render the dependency tree for one configuration of a project.
    pub fn dependency_tree(
        &self,
        build: &Build,
        project_path: &str,
        config: &str,
    ) -> Result<String> {
        let project = build
            .project(project_path)
            .ok_or_else(|| anyhow!("project '{}' not found", project_path))?;
        if !project.is_java() {
            return Ok(String::new());
        }
        let kind = match config {
            "compileClasspath" => CpKind::MainCompile,
            "runtimeClasspath" => CpKind::MainRuntime,
            "testCompileClasspath" => CpKind::TestCompile,
            "testRuntimeClasspath" => CpKind::TestRuntime,
            "annotationProcessor" => CpKind::AnnotationProcessor,
            "testAnnotationProcessor" => CpKind::TestAnnotationProcessor,
            other => bail!(
                "unknown configuration '{}' (supported: compileClasspath, runtimeClasspath, testCompileClasspath, testRuntimeClasspath, annotationProcessor, testAnnotationProcessor)",
                other
            ),
        };
        let (request, _files) = self.prepare_request(build, project, kind)?;
        let header = match config {
            "compileClasspath" => "compileClasspath - Compile classpath for source set 'main'.",
            "runtimeClasspath" => "runtimeClasspath - Runtime classpath of source set 'main'.",
            "testCompileClasspath" => "testCompileClasspath - Compile classpath for source set 'test'.",
            "testRuntimeClasspath" => "testRuntimeClasspath - Runtime classpath of source set 'test'.",
            "annotationProcessor" => "annotationProcessor - Annotation processors and their dependencies for source set 'main'.",
            "testAnnotationProcessor" => {
                "testAnnotationProcessor - Annotation processors and their dependencies for source set 'test'."
            }
            _ => config,
        };
        let mut out = String::new();
        out.push_str(header);
        out.push('\n');
        if request.roots.is_empty() {
            if request.platforms.is_empty() {
                out.push_str("No dependencies\n");
                return Ok(out);
            }
            // Platforms without regular dependencies still show platform roots.
            for (idx, platform) in request.platforms.iter().enumerate() {
                let last = idx + 1 == request.platforms.len();
                out.push_str(if last { "\\--- " } else { "+--- " });
                out.push_str(&format!("{} (platform)\n", platform.coord.notation()));
            }
            return Ok(out);
        }
        let fetcher = Fetcher::new(
            self.cache_dir.clone(),
            project.repositories.clone(),
            self.offline,
            self.refresh,
            self.workers,
        );
        let mut resolver = Resolver::new(&fetcher, self.workers);
        let result = resolver.resolve(&request).with_context(|| {
            format!(
                "failed to resolve configuration '{}' for project {}",
                config, project.path
            )
        })?;
        out.push_str(&render_dependency_tree(&request, &result));
        out.push_str("\n(*) - Indicates repeated dependency (subtree already displayed)\n");
        Ok(out)
    }

    /// Resolve artifacts of a build-script custom configuration (for example
    /// `bulletNatives` used by Copy tasks that unpack `zipTree(it)`).
    pub fn resolve_named_configuration(
        &self,
        build: &Build,
        project_path: &str,
        config_name: &str,
    ) -> Result<Vec<PathBuf>> {
        let project = build
            .project(project_path)
            .ok_or_else(|| anyhow!("project '{}' not found", project_path))?;
        let mut state = BuilderState::new();
        collect_from_project(build, &mut state, project, &[config_name], Usage::Runtime)?;
        let request = ResolveRequest {
            roots: state.roots,
            platforms: state.platforms,
            constraints: state.constraints,
            usage: Usage::Runtime,
        };
        let mut paths: Vec<PathBuf> = Vec::new();
        if !request.roots.is_empty() {
            let fetcher = Fetcher::new(
                self.cache_dir.clone(),
                project.repositories.clone(),
                self.offline,
                self.refresh,
                self.workers,
            );
            let mut resolver = Resolver::new(&fetcher, self.workers);
            let result = resolver.resolve(&request).with_context(|| {
                format!(
                    "failed to resolve configuration '{}' for project {}",
                    config_name, project.path
                )
            })?;
            paths.extend(result.artifacts.iter().map(|a| a.path.clone()));
        }
        for file in state.files {
            if !paths.contains(&file) {
                paths.push(file);
            }
        }
        Ok(paths)
    }

    pub fn clear(&self) {
        self.cache.lock().unwrap().clear();
    }
}

/// Fabric Loom runtime setup.
///
/// First tries to reuse the Gradle/Loom caches directly (project-local
/// `.gradle/loom-cache` Minecraft jar, Mojang libraries and Fabric companion
/// jars from the Gradle module cache). If anything is missing, falls back to
/// `loom::ensure_runtime`, which bootstraps the Minecraft jar/libraries and the
/// Fabric Loader profile from Mojang/Fabric metadata and keeps them in
/// glasew's own cache, so no Gradle installation is required after that.
fn add_loom_classpath(
    project: &Project,
    state: &mut BuilderState,
    offline: bool,
    refresh: bool,
    workers: usize,
) -> Result<()> {
    let existing_names: HashSet<String> = state
        .files
        .iter()
        .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
        .collect();
    let mut add_unique = |state: &mut BuilderState, jar: PathBuf| {
        if let Some(name) = jar.file_name().and_then(|n| n.to_str()) {
            if existing_names.contains(name) {
                return;
            }
        }
        state.add_output(jar);
    };
    if let Some((minecraft_jar, library_jars, fabric_jars)) = try_gradle_loom_cache(project) {
        add_unique(state, minecraft_jar);
        for jar in library_jars {
            add_unique(state, jar);
        }
        for jar in fabric_jars {
            add_unique(state, jar);
        }
        return Ok(());
    }
    let runtime = crate::loom::ensure_runtime(project, offline, refresh, workers)?;
    state.add_output(runtime.minecraft_jar);
    for jar in runtime.library_jars {
        state.add_output(jar);
    }
    for jar in runtime.fabric_jars {
        state.add_output(jar);
    }
    Ok(())
}

fn try_gradle_loom_cache(project: &Project) -> Option<(PathBuf, Vec<PathBuf>, Vec<PathBuf>)> {
    let mc_version = project.dependencies.iter().find_map(|entry| {
        if entry.config == "minecraft" {
            if let DepKind::Module(coord) = &entry.kind {
                if coord.module.group == "com.mojang" && coord.module.name == "minecraft" {
                    return coord.version.clone();
                }
            }
        }
        None
    })?;
    let loader_version = project.dependencies.iter().find_map(|entry| {
        if let DepKind::Module(coord) = &entry.kind {
            if coord.module.group == "net.fabricmc" && coord.module.name == "fabric-loader" {
                return coord.version.clone();
            }
        }
        None
    });

    let local_maven_root = project
        .dir
        .join(".gradle/loom-cache/minecraftMaven/net/minecraft");
    let minecraft_jar = find_loom_minecraft_jar(&local_maven_root, &mc_version).or_else(|| {
        let global_root =
            util::gradle_user_home().join("caches/fabric-loom/minecraftMaven/net/minecraft");
        find_global_loom_minecraft_jar(&global_root, &mc_version)
    })?;

    let metadata_candidates = [
        util::gradle_user_home()
            .join("caches/fabric-loom")
            .join(&mc_version)
            .join("mojang_minecraft_info.json"),
        project
            .dir
            .join(".gradle/loom-cache")
            .join(&mc_version)
            .join("mojang_minecraft_info.json"),
        project
            .dir
            .join(".gradle/loom-cache")
            .join("mojang_minecraft_info.json"),
    ];
    let metadata_text = metadata_candidates
        .iter()
        .find(|p| p.is_file())
        .and_then(|p| fs::read_to_string(p).ok())?;
    let metadata: serde_json::Value = serde_json::from_str(&metadata_text).ok()?;
    let libraries = metadata.get("libraries")?.as_array()?;

    let mut library_jars = Vec::new();
    for lib in libraries {
        let name = lib.get("name").and_then(|v| v.as_str())?;
        let parts: Vec<&str> = name.split(':').collect();
        if parts.len() < 3 {
            continue;
        }
        let classifier = parts.get(3).copied();
        if classifier
            .map(|c| c.starts_with("natives"))
            .unwrap_or(false)
        {
            continue;
        }
        let (group, artifact, version) = (parts[0], parts[1], parts[2]);
        let filename = match classifier {
            Some(c) => format!("{}-{}-{}.jar", artifact, version, c),
            None => format!("{}-{}.jar", artifact, version),
        };
        library_jars.push(find_cached_jar(group, artifact, version, &filename)?);
    }

    let mut fabric_jars = Vec::new();
    if let Some(loader_version) = loader_version {
        let loader_filename = format!("fabric-loader-{}.jar", loader_version);
        if let Some(jar) = find_cached_jar(
            "net.fabricmc",
            "fabric-loader",
            &loader_version,
            &loader_filename,
        ) {
            fabric_jars.push(jar);
        }
    }
    for (group, artifact) in [
        ("net.fabricmc", "sponge-mixin"),
        ("io.github.llamalad7", "mixinextras-fabric"),
        ("org.jetbrains", "annotations"),
        ("org.ow2.asm", "asm"),
        ("org.ow2.asm", "asm-analysis"),
        ("org.ow2.asm", "asm-commons"),
        ("org.ow2.asm", "asm-tree"),
        ("org.ow2.asm", "asm-util"),
    ] {
        fabric_jars.push(find_highest_cached_jar(group, artifact)?);
    }
    Some((minecraft_jar, library_jars, fabric_jars))
}

fn find_loom_minecraft_jar(maven_root: &Path, mc_version: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(maven_root).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let artifact_dir = entry.path();
        let artifact_name = entry.file_name().to_string_lossy().to_string();
        if !artifact_name.starts_with("minecraft-merged-") {
            continue;
        }
        let version_dir = artifact_dir.join(mc_version);
        let Ok(files) = fs::read_dir(&version_dir) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let name = file.file_name().to_string_lossy().to_string();
            if path.extension().and_then(|e| e.to_str()) != Some("jar")
                || name.contains("sources")
                || name.contains("backup")
            {
                continue;
            }
            let modified = file
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

fn find_global_loom_minecraft_jar(maven_root: &Path, mc_version: &str) -> Option<PathBuf> {
    let artifact_root = maven_root.join("minecraft-merged");
    let entries = fs::read_dir(&artifact_root).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let version_dir = entry.path();
        let version_name = entry.file_name().to_string_lossy().to_string();
        if !version_name.starts_with(&format!("{}-", mc_version)) {
            continue;
        }
        let Ok(files) = fs::read_dir(&version_dir) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let name = file.file_name().to_string_lossy().to_string();
            if path.extension().and_then(|e| e.to_str()) != Some("jar")
                || name.contains("sources")
                || name.contains("backup")
            {
                continue;
            }
            let modified = file
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

fn find_highest_cached_jar(group: &str, artifact: &str) -> Option<PathBuf> {
    let group_path = group.replace('.', "/");
    let roots = [
        util::gradle_user_home()
            .join("caches/modules-2/files-2.1")
            .join(group)
            .join(artifact),
        util::glasew_cache_dir()
            .join("jars")
            .join(&group_path)
            .join(artifact),
    ];
    let mut versions: Vec<String> = Vec::new();
    for root in &roots {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    if let Some(name) = entry.file_name().to_str() {
                        versions.push(name.to_string());
                    }
                }
            }
        }
    }
    versions.sort_by(|a, b| crate::maven::version::compare_versions(a, b));
    versions.dedup();
    for version in versions.iter().rev() {
        let filename = format!("{}-{}.jar", artifact, version);
        if let Some(jar) = find_cached_jar(group, artifact, version, &filename) {
            return Some(jar);
        }
    }
    None
}

fn find_cached_jar(group: &str, artifact: &str, version: &str, filename: &str) -> Option<PathBuf> {
    let group_path = group.replace('.', "/");
    // Gradle module cache: files-2.1/<group>/<artifact>/<version>/<hash>/<file>
    let gradle_base = util::gradle_user_home()
        .join("caches/modules-2/files-2.1")
        .join(group)
        .join(artifact)
        .join(version);
    if let Ok(entries) = fs::read_dir(&gradle_base) {
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let candidate = dir.join(filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // glasew cache
    let glasew_base = util::glasew_cache_dir()
        .join("jars")
        .join(&group_path)
        .join(artifact)
        .join(version);
    let direct = glasew_base.join(filename);
    if direct.is_file() {
        return Some(direct);
    }
    if let Ok(entries) = fs::read_dir(&glasew_base) {
        for entry in entries.flatten() {
            let candidate = entry.path().join(filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn collect_from_project(
    build: &Build,
    state: &mut BuilderState,
    project: &Project,
    configs: &[&str],
    usage: Usage,
) -> Result<()> {
    let mut expanded: Vec<String> = configs.iter().map(|s| s.to_string()).collect();
    let mut idx = 0usize;
    while idx < expanded.len() {
        let name = expanded[idx].clone();
        idx += 1;
        if let Some(parents) = project.configuration_extends.get(&name) {
            for parent in parents {
                if !expanded.iter().any(|c| c == parent) {
                    expanded.push(parent.clone());
                }
            }
        }
    }
    for entry in &project.dependencies {
        if !expanded.iter().any(|c| c == &entry.config) {
            continue;
        }
        collect_entry(build, state, project, entry, usage)?;
    }
    for constraint in &project.constraints {
        if configs.contains(&constraint.config.as_str()) {
            state.constraints.push(ConstraintSpec {
                module: constraint.module.clone(),
                version: constraint.version.clone(),
            });
        }
    }
    Ok(())
}

fn inferred_module_version(owner: &Project, module: &ModuleId) -> Option<String> {
    if module.group == "org.junit.platform" && module.name == "junit-platform-launcher" {
        for dep in &owner.dependencies {
            if let DepKind::Module(coord) = &dep.kind {
                let Some(version) = coord.version.as_deref() else {
                    continue;
                };
                if coord.module.group == "org.junit.platform"
                    && coord.module.name == "junit-platform-engine"
                {
                    return Some(version.to_string());
                }
                if coord.module.group == "org.junit.jupiter"
                    && (coord.module.name == "junit-jupiter"
                        || coord.module.name == "junit-jupiter-engine"
                        || coord.module.name == "junit-jupiter-api")
                {
                    if let Some(rest) = version.strip_prefix("5.") {
                        return Some(format!("1.{}", rest));
                    }
                    if let Some(rest) = version.strip_prefix("6.") {
                        return Some(format!("6.{}", rest));
                    }
                }
            }
        }
    }
    None
}

fn collect_entry(
    build: &Build,
    state: &mut BuilderState,
    owner: &Project,
    entry: &DependencyEntry,
    usage: Usage,
) -> Result<()> {
    match &entry.kind {
        DepKind::Module(coord) => {
            let mut coord = coord.clone();
            if coord.version.is_none() {
                if let Some(inferred) = inferred_module_version(owner, &coord.module) {
                    coord.version = Some(inferred);
                }
            }
            let coord = &coord;
            // Fabric Loader is published with a bare POM and is supplied by
            // the Loom compatibility layer (loader jar + companions). Skipping
            // it here avoids requiring a fabric-loader POM in offline mode.
            if owner.plugins.contains("fabric-loom")
                && coord.module.group == "net.fabricmc"
                && coord.module.name == "fabric-loader"
            {
                return Ok(());
            }
            if entry.platform {
                state.platforms.push(PlatformSpec {
                    coord: coord.clone(),
                    enforced: entry.enforced_platform,
                });
            } else {
                let transitive = entry.transitive
                    && owner
                        .configuration_transitive
                        .get(&entry.config)
                        .copied()
                        .unwrap_or(true);
                state.roots.push(ResolveRoot {
                    coord: coord.clone(),
                    exclusions: entry.exclusions.clone(),
                    transitive,
                });
            }
        }
        DepKind::Files(paths) => {
            for path in paths {
                let abs = owner.abs_path(path);
                state.add_file(abs);
            }
        }
        DepKind::Project { path } => {
            add_project_dependency(build, state, path, usage)?;
        }
    }
    Ok(())
}

fn exposure_configs(usage: Usage) -> &'static [&'static str] {
    match usage {
        Usage::Compile => &["api", "compileOnlyApi"],
        Usage::Runtime => &["api", "implementation", "runtimeOnly"],
    }
}

fn add_project_dependency(
    build: &Build,
    state: &mut BuilderState,
    path: &str,
    usage: Usage,
) -> Result<()> {
    if !state.visited.insert((path.to_string(), usage)) {
        return Ok(());
    }
    let target = build
        .project(path)
        .ok_or_else(|| anyhow!("project dependency '{}' does not exist", path))?;
    if !target.is_java() {
        bail!(
            "project dependency '{}' is not a Java project (apply the java or java-library plugin)",
            path
        );
    }
    state.add_output(target.classes_dir(false));
    if usage == Usage::Runtime {
        state.add_output(target.resources_output_dir(false));
    }
    collect_from_project(build, state, target, exposure_configs(usage), usage)
}
