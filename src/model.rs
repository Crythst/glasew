//! Build model shared by the script loader, dependency resolver and task engine.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModuleId {
    pub group: String,
    pub name: String,
}

impl ModuleId {
    pub fn new(group: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            group: group.into(),
            name: name.into(),
        }
    }

    pub fn group_path(&self) -> String {
        self.group.replace('.', "/")
    }
}

impl fmt::Display for ModuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.group, self.name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Coord {
    pub module: ModuleId,
    pub version: Option<String>,
    pub classifier: Option<String>,
    pub ext: Option<String>,
}

impl Coord {
    pub fn notation(&self) -> String {
        let mut s = self.module.to_string();
        s.push(':');
        s.push_str(self.version.as_deref().unwrap_or(""));
        if let Some(classifier) = &self.classifier {
            s.push(':');
            s.push_str(classifier);
        }
        if let Some(ext) = &self.ext {
            s.push('@');
            s.push_str(ext);
        }
        s
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Exclusion {
    pub group: Option<String>,
    pub module: Option<String>,
}

impl Exclusion {
    pub fn matches(&self, module: &ModuleId) -> bool {
        let group_ok = match &self.group {
            None => true,
            Some(g) => g == "*" || g == &module.group,
        };
        let module_ok = match &self.module {
            None => true,
            Some(m) => m == "*" || m == &module.name,
        };
        group_ok && module_ok
    }
}

#[derive(Clone, Debug)]
pub enum DepKind {
    Module(Coord),
    Project { path: String },
    Files(Vec<PathBuf>),
}

#[derive(Clone, Debug)]
pub struct DependencyEntry {
    pub config: String,
    pub kind: DepKind,
    pub exclusions: Vec<Exclusion>,
    pub transitive: bool,
    pub platform: bool,
    pub enforced_platform: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ConstraintEntry {
    pub config: String,
    pub module: ModuleId,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    pub url: String,
    pub name: Option<String>,
    pub local: bool,
    pub credentials: Option<(String, String)>,
}

impl Repository {
    pub fn remote(url: impl Into<String>) -> Self {
        Self {
            url: normalize_repo_url(&url.into()),
            name: None,
            local: false,
            credentials: None,
        }
    }

    pub fn local(path: &std::path::Path) -> Self {
        let url = path_to_file_url(path);
        Self {
            url: normalize_repo_url(&url),
            name: None,
            local: true,
            credentials: None,
        }
    }
}

pub fn normalize_repo_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("file://")
    {
        if trimmed.ends_with('/') {
            trimmed.to_string()
        } else {
            format!("{}/", trimmed)
        }
    } else {
        // A bare path in a build script repository URL.
        let path = std::path::Path::new(trimmed);
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        };
        let url = path_to_file_url(&abs);
        if url.ends_with('/') {
            url
        } else {
            format!("{}/", url)
        }
    }
}

pub fn path_to_file_url(path: &std::path::Path) -> String {
    format!("file://{}", path.to_string_lossy())
}

pub fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    // file://localhost/path and file:///path are both accepted.
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    Some(PathBuf::from(path))
}

#[derive(Clone, Debug)]
pub struct SourceSet {
    pub java_dirs: Vec<PathBuf>,
    pub resource_dirs: Vec<PathBuf>,
    pub resource_excludes: Vec<String>,
    pub resource_includes: Vec<String>,
}

impl SourceSet {
    pub fn new(java: &str, resources: &str) -> Self {
        Self {
            java_dirs: vec![PathBuf::from(java)],
            resource_dirs: vec![PathBuf::from(resources)],
            resource_excludes: Vec::new(),
            resource_includes: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SourceSets {
    pub main: SourceSet,
    pub test: SourceSet,
    pub extra: BTreeMap<String, SourceSet>,
}

impl Default for SourceSets {
    fn default() -> Self {
        Self {
            main: SourceSet::new("src/main/java", "src/main/resources"),
            test: SourceSet::new("src/test/java", "src/test/resources"),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct JavaOptions {
    pub source_compatibility: Option<u32>,
    pub target_compatibility: Option<u32>,
    pub toolchain: Option<u32>,
    pub with_sources_jar: bool,
}

#[derive(Clone, Debug, Default)]
pub struct CompileOptions {
    pub release: Option<u32>,
    pub encoding: Option<String>,
    /// JavaCompile.options.debug (defaults to true, matching Gradle, which
    /// passes `-g` so stack traces and debuggers get local variable tables).
    pub debug: Option<bool>,
    pub extra_args: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ApplicationOptions {
    pub main_class: Option<String>,
    pub application_name: Option<String>,
    pub default_jvm_args: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct JarOptions {
    pub base_name: Option<String>,
    pub version: Option<String>,
    pub file_name: Option<String>,
    pub destination_dir: Option<PathBuf>,
    pub manifest: BTreeMap<String, String>,
    /// Extra `from(...)` specs added inside the `jar { ... }` block.
    pub extra_sources: Vec<CopySourceSpec>,
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    pub duplicates_exclude: bool,
}

/// A model of Gradle's CopySpec / Zip `from(...) { ... }` mini DSL.
#[derive(Clone, Debug, Default)]
pub struct CopySpec {
    pub sources: Vec<CopySourceSpec>,
    pub into: Option<PathBuf>,
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    pub each_file: Vec<PathOp>,
    pub renames: Vec<RenameSpec>,
    pub expand: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default)]
pub struct CopySourceSpec {
    pub source: CopySource,
    pub into: Option<PathBuf>,
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    pub each_file: Vec<PathOp>,
    pub renames: Vec<RenameSpec>,
    pub expand: BTreeMap<String, String>,
}

impl Default for CopySource {
    fn default() -> Self {
        CopySource::Path(PathBuf::new())
    }
}

#[derive(Clone, Debug)]
pub enum CopySource {
    /// A file or directory on disk.
    Path(PathBuf),
    /// Contents of a zip/jar archive (`zipTree(archive)`).
    ZipTree(PathBuf),
    /// `configurations.<name>.collect { zipTree(it) }`: each resolved artifact
    /// of a custom configuration is expanded as a zip archive.
    ConfigZipTree(String),
    /// `configurations.<name>` / `configurations.<name>.files`: the resolved
    /// artifact files themselves (for example `from(configurations.builtinMod)`).
    ConfigFiles(String),
    /// `zipTree(tasks.named("jar").get().archiveFile...)`: archive produced by
    /// another task in this project.
    TaskArchive(String),
    /// A list of files/directories (`files(...)`).
    Files(Vec<PathBuf>),
}

#[derive(Clone, Debug)]
pub enum PathOp {
    /// `details.path = details.path.replaceFirst('^jni/', 'native/android/')`
    ReplaceFirst {
        pattern: String,
        replacement: String,
    },
    /// `details.path = details.path.replace('a', 'b')`
    Replace { from: String, to: String },
    /// `details.path = 'fixed/path'`
    Set(String),
}

#[derive(Clone, Debug)]
pub enum RenameSpec {
    /// `rename { 'LICENSE-crythst' }`
    Constant(String),
    /// `rename('pattern', 'replacement')` — literal first-occurrence replace.
    ReplaceFirst {
        pattern: String,
        replacement: String,
    },
}

#[derive(Clone, Debug, Default)]
pub struct ZipOptions {
    pub destination_dir: Option<PathBuf>,
    pub archive_file_name: Option<String>,
    pub base_name: Option<String>,
    pub version: Option<String>,
    pub classifier: Option<String>,
    pub extension: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CustomTaskKind {
    Copy,
    Zip,
    Exec,
    GradlePlugin,
    TextCopy,
    Noop,
}

#[derive(Clone, Debug, Default)]
pub struct GradleFromSpec {
    pub path: PathBuf,
    pub into: Option<PathBuf>,
    pub renames: Vec<RenameSpec>,
}

#[derive(Clone, Debug, Default)]
pub struct GradleTaskOptions {
    pub task_type: String,
    pub manifest: BTreeMap<String, String>,
    pub relocators: Vec<(String, String)>,
    pub from_specs: Vec<GradleFromSpec>,
    pub configurations: Vec<String>,
    pub proguard_injars: Option<PathBuf>,
    pub proguard_outjars: Option<PathBuf>,
    pub proguard_configuration: Option<PathBuf>,
    pub library_jars: Vec<PathBuf>,
    pub library_project: Option<String>,
    pub library_configuration: Option<String>,
    pub nest_configurations: Vec<String>,
    pub nest_archive: bool,
    pub text_copies: Vec<(PathBuf, PathBuf)>,
}

#[derive(Clone, Debug)]
pub struct ExecOptions {
    pub program: Option<String>,
    pub args: Vec<String>,
    pub working_dir: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            program: None,
            args: Vec::new(),
            working_dir: None,
            env: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CustomTask {
    pub kind: CustomTaskKind,
    pub depends_on: Vec<String>,
    pub group: Option<String>,
    pub description: Option<String>,
    pub copy_spec: CopySpec,
    pub zip: ZipOptions,
    pub duplicates_exclude: bool,
    pub exec: ExecOptions,
    pub gradle: GradleTaskOptions,
    pub enabled: bool,
}

impl CustomTask {
    pub fn is_zip(&self) -> bool {
        self.kind == CustomTaskKind::Zip
    }
}

#[derive(Clone, Debug, Default)]
pub struct FilesMatchingRule {
    pub patterns: Vec<String>,
    pub properties: BTreeMap<String, String>,
}

/// Configuration of the built-in `processResources` task (the commonly used
/// `dependsOn`, `expand`, `filesMatching { expand ... }` subset).
#[derive(Clone, Debug, Default)]
pub struct ProcessResourcesOptions {
    pub depends_on: Vec<String>,
    pub expand: BTreeMap<String, String>,
    pub files_matching: Vec<FilesMatchingRule>,
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    pub sources: Vec<CopySourceSpec>,
}

/// Configuration of the built-in `sourcesJar` task (enabled through
/// `java { withSourcesJar() }`).
#[derive(Clone, Debug, Default)]
pub struct SourcesJarOptions {
    pub depends_on: Vec<String>,
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LoomRunKind {
    #[default]
    Client,
    Server,
    Custom(String),
}

/// A Fabric Loom run configuration (`loom { runs { client { ... } } }`).
/// Stored under its task name, e.g. `runClient` / `runServer`.
#[derive(Clone, Debug, Default)]
pub struct LoomRunConfig {
    pub kind: LoomRunKind,
    pub name: Option<String>,
    pub run_dir: Option<String>,
    pub vm_args: Vec<String>,
    pub program_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub main_class: Option<String>,
    pub config_name: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TestFramework {
    #[default]
    Auto,
    JUnitPlatform,
    JUnit4,
}

#[derive(Clone, Debug, Default)]
pub struct TestOptions {
    pub framework: TestFramework,
    pub system_props: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
    pub jvm_args: Vec<String>,
    pub filters: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Project {
    pub path: String,
    pub name: String,
    pub dir: PathBuf,
    pub build_file: Option<PathBuf>,
    pub group: Option<String>,
    pub version: Option<String>,
    pub description: Option<String>,
    pub plugins: HashSet<String>,
    /// Plugin id -> requested version declared in the `plugins {}` block.
    pub plugin_versions: BTreeMap<String, String>,
    /// Coordinates from `buildscript { dependencies { classpath ... } }`.
    pub buildscript_dependencies: Vec<String>,
    /// Version of the Fabric Loom plugin when `net.fabricmc.fabric-loom` is applied.
    pub loom_version: Option<String>,
    pub repositories: Vec<Repository>,
    /// Custom configuration inheritance from `configurations { x { extendsFrom y } }`.
    pub configuration_extends: BTreeMap<String, Vec<String>>,
    /// `configurations { x { transitive = false } }`.
    pub configuration_transitive: BTreeMap<String, bool>,
    pub source_sets: SourceSets,
    pub dependencies: Vec<DependencyEntry>,
    pub constraints: Vec<ConstraintEntry>,
    pub java: JavaOptions,
    pub compile_main: CompileOptions,
    pub compile_test: CompileOptions,
    pub application: ApplicationOptions,
    pub jar: JarOptions,
    pub jar_enabled: bool,
    /// Extra `task.dependsOn(...)` relations added by build scripts.
    pub extra_task_deps: BTreeMap<String, Vec<String>>,
    pub test: TestOptions,
    pub process_resources: ProcessResourcesOptions,
    pub sources_jar: SourcesJarOptions,
    pub custom_tasks: BTreeMap<String, CustomTask>,
    pub loom_runs: BTreeMap<String, LoomRunConfig>,
    pub build_dir: Option<PathBuf>,
    pub extra: BTreeMap<String, crate::eval::Value>,
}

impl Project {
    pub fn new(path: impl Into<String>, name: impl Into<String>, dir: PathBuf) -> Self {
        Self {
            path: path.into(),
            name: name.into(),
            dir,
            build_file: None,
            group: None,
            version: None,
            description: None,
            plugins: HashSet::new(),
            plugin_versions: BTreeMap::new(),
            buildscript_dependencies: Vec::new(),
            loom_version: None,
            repositories: Vec::new(),
            configuration_extends: BTreeMap::new(),
            configuration_transitive: BTreeMap::new(),
            source_sets: SourceSets::default(),
            dependencies: Vec::new(),
            constraints: Vec::new(),
            java: JavaOptions::default(),
            compile_main: CompileOptions::default(),
            compile_test: CompileOptions::default(),
            application: ApplicationOptions::default(),
            jar: JarOptions::default(),
            jar_enabled: true,
            extra_task_deps: BTreeMap::new(),
            test: TestOptions::default(),
            process_resources: ProcessResourcesOptions::default(),
            sources_jar: SourcesJarOptions::default(),
            custom_tasks: BTreeMap::new(),
            loom_runs: BTreeMap::new(),
            build_dir: None,
            extra: BTreeMap::new(),
        }
    }

    pub fn is_java(&self) -> bool {
        self.plugins.contains("java")
            || self.plugins.contains("java-library")
            || self.plugins.contains("application")
    }

    pub fn is_application(&self) -> bool {
        self.plugins.contains("application")
    }

    pub fn is_root(&self) -> bool {
        self.path == ":"
    }

    pub fn build_dir(&self) -> PathBuf {
        match &self.build_dir {
            Some(dir) => self.abs_path(dir),
            None => self.dir.join("build"),
        }
    }

    pub fn classes_dir(&self, test: bool) -> PathBuf {
        if test {
            self.build_dir().join("classes/java/test")
        } else {
            self.build_dir().join("classes/java/main")
        }
    }

    pub fn resources_output_dir(&self, test: bool) -> PathBuf {
        if test {
            self.build_dir().join("resources/test")
        } else {
            self.build_dir().join("resources/main")
        }
    }

    pub fn extra_classes_dir(&self, name: &str) -> PathBuf {
        self.build_dir().join("classes/java").join(name)
    }

    pub fn extra_resources_dir(&self, name: &str) -> PathBuf {
        self.build_dir().join("resources").join(name)
    }

    pub fn state_dir(&self) -> PathBuf {
        self.build_dir().join(".glasew")
    }

    pub fn jar_path(&self) -> PathBuf {
        let dest = match &self.jar.destination_dir {
            Some(dir) => self.abs_path(dir),
            None => self.build_dir().join("libs"),
        };
        let file_name = match &self.jar.file_name {
            Some(name) => name.clone(),
            None => {
                let base = self
                    .jar
                    .base_name
                    .clone()
                    .unwrap_or_else(|| self.name.clone());
                let version = match &self.jar.version {
                    Some(v) => Some(v.clone()),
                    None => self.project_version(),
                };
                match version {
                    Some(v) if !v.is_empty() && v != "unspecified" => format!("{}-{}.jar", base, v),
                    _ => format!("{}.jar", base),
                }
            }
        };
        dest.join(file_name)
    }

    /// Output path of a custom Zip task.
    pub fn custom_zip_path(&self, task: &CustomTask) -> PathBuf {
        let dest = match &task.zip.destination_dir {
            Some(dir) => self.abs_path(dir),
            None => self.build_dir().join("distributions"),
        };
        let file_name = match &task.zip.archive_file_name {
            Some(name) => name.clone(),
            None => {
                let base = task
                    .zip
                    .base_name
                    .clone()
                    .unwrap_or_else(|| self.name.clone());
                let version = task.zip.version.clone().or_else(|| self.version.clone());
                let classifier = task.zip.classifier.clone().filter(|c| !c.is_empty());
                let ext = task
                    .zip
                    .extension
                    .clone()
                    .unwrap_or_else(|| "zip".to_string());
                let mut parts = vec![base];
                if let Some(v) = version.filter(|v| !v.is_empty() && v != "unspecified") {
                    parts.push(v);
                }
                if let Some(c) = classifier {
                    parts.push(c);
                }
                format!("{}.{}", parts.join("-"), ext)
            }
        };
        dest.join(file_name)
    }

    /// Output path of a Gradle plugin archive task (ShadowJar etc.).
    pub fn gradle_task_path(&self, task: &CustomTask) -> PathBuf {
        let dest = match &task.zip.destination_dir {
            Some(dir) => self.abs_path(dir),
            None => self.build_dir().join("libs"),
        };
        let file_name = match &task.zip.archive_file_name {
            Some(name) => name.clone(),
            None => {
                let base = task
                    .zip
                    .base_name
                    .clone()
                    .unwrap_or_else(|| self.name.clone());
                let version = task.zip.version.clone().or_else(|| self.version.clone());
                let classifier = task.zip.classifier.clone().filter(|c| !c.is_empty());
                let ext = task
                    .zip
                    .extension
                    .clone()
                    .unwrap_or_else(|| "jar".to_string());
                let mut parts = vec![base];
                if let Some(v) = version.filter(|v| !v.is_empty() && v != "unspecified") {
                    parts.push(v);
                }
                if let Some(c) = classifier {
                    parts.push(c);
                }
                format!("{}.{}", parts.join("-"), ext)
            }
        };
        dest.join(file_name)
    }

    /// Output path of the built-in `sourcesJar` task.
    pub fn sources_jar_path(&self) -> PathBuf {
        let jar = self.jar_path();
        let parent = jar
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.build_dir().join("libs"));
        let base = self
            .jar
            .base_name
            .clone()
            .unwrap_or_else(|| self.name.clone());
        let version = self
            .jar
            .version
            .clone()
            .or_else(|| self.version.clone())
            .filter(|v| !v.is_empty() && v != "unspecified");
        let file_name = match version {
            Some(v) => format!("{}-{}-sources.jar", base, v),
            None => format!("{}-sources.jar", base),
        };
        parent.join(file_name)
    }

    /// Explicitly configured version, or Gradle's default "unspecified".
    pub fn project_version(&self) -> Option<String> {
        self.version.clone()
    }

    pub fn version_string(&self) -> String {
        self.version
            .clone()
            .unwrap_or_else(|| "unspecified".to_string())
    }

    /// Resolve a path stored in the model. Absolute paths are kept, relative
    /// paths are relative to the project directory.
    pub fn abs_path(&self, path: &std::path::Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.dir.join(path)
        }
    }

    pub fn add_repository(&mut self, repo: Repository) {
        if !self.repositories.iter().any(|r| r.url == repo.url) {
            self.repositories.push(repo);
        }
    }
}
