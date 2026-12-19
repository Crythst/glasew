//! Individual build task implementations: clean, Java compilation, resource
//! processing, jar packaging, tests and application run.

use crate::classpath::{ClasspathManager, CpKind};
use crate::cli::Options;
use crate::jdk::{jdk_for_compile, jdk_for_runtime};
use crate::loader::Build;
use crate::maven::cache::Fetcher;
use crate::model::{
    CopySource, CopySourceSpec, CopySpec, CustomTaskKind, ExecOptions, ModuleId, PathOp, Project,
    RenameSpec,
};
use crate::util;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TaskKind {
    Clean,
    CompileJava,
    ProcessResources,
    Classes,
    CompileTestJava,
    ProcessTestResources,
    TestClasses,
    Jar,
    SourcesJar,
    Test,
    Run,
    Assemble,
    Check,
    Build,
    /// A Fabric Loom run configuration task (runClient, runServer, ...).
    LoomRun(String),
    /// Fabric Loom helper tasks.
    LoomDownloadAssets,
    LoomGenSources,
    LoomRemapJar,
    /// A task registered by the build script (`tasks.register('x', Copy|Zip)`).
    Custom(String),
}

impl TaskKind {
    pub fn name(&self) -> &str {
        match self {
            TaskKind::Clean => "clean",
            TaskKind::CompileJava => "compileJava",
            TaskKind::ProcessResources => "processResources",
            TaskKind::Classes => "classes",
            TaskKind::CompileTestJava => "compileTestJava",
            TaskKind::ProcessTestResources => "processTestResources",
            TaskKind::TestClasses => "testClasses",
            TaskKind::Jar => "jar",
            TaskKind::SourcesJar => "sourcesJar",
            TaskKind::Test => "test",
            TaskKind::Run => "run",
            TaskKind::Assemble => "assemble",
            TaskKind::Check => "check",
            TaskKind::Build => "build",
            TaskKind::LoomRun(name) => name.as_str(),
            TaskKind::LoomDownloadAssets => "downloadAssets",
            TaskKind::LoomGenSources => "genSources",
            TaskKind::LoomRemapJar => "remapJar",
            TaskKind::Custom(name) => name.as_str(),
        }
    }

    pub fn from_name(name: &str) -> Option<TaskKind> {
        Some(match name {
            "clean" => TaskKind::Clean,
            "compileJava" => TaskKind::CompileJava,
            "processResources" => TaskKind::ProcessResources,
            "classes" => TaskKind::Classes,
            "compileTestJava" => TaskKind::CompileTestJava,
            "processTestResources" => TaskKind::ProcessTestResources,
            "testClasses" => TaskKind::TestClasses,
            "jar" => TaskKind::Jar,
            "sourcesJar" => TaskKind::SourcesJar,
            "test" => TaskKind::Test,
            "run" => TaskKind::Run,
            "assemble" => TaskKind::Assemble,
            "check" => TaskKind::Check,
            "build" => TaskKind::Build,
            _ => return None,
        })
    }

    pub fn all_standard() -> Vec<TaskKind> {
        vec![
            TaskKind::Clean,
            TaskKind::CompileJava,
            TaskKind::ProcessResources,
            TaskKind::Classes,
            TaskKind::CompileTestJava,
            TaskKind::ProcessTestResources,
            TaskKind::TestClasses,
            TaskKind::Jar,
            TaskKind::SourcesJar,
            TaskKind::Test,
            TaskKind::Run,
            TaskKind::Assemble,
            TaskKind::Check,
            TaskKind::Build,
        ]
    }

    pub fn description(&self) -> &'static str {
        match self {
            TaskKind::Clean => "Deletes the build directory.",
            TaskKind::CompileJava => "Compiles main Java source files.",
            TaskKind::ProcessResources => "Processes main resources.",
            TaskKind::Classes => "Assembles main classes and resources.",
            TaskKind::CompileTestJava => "Compiles test Java source files.",
            TaskKind::ProcessTestResources => "Processes test resources.",
            TaskKind::TestClasses => "Assembles test classes and resources.",
            TaskKind::Jar => "Assembles a jar archive containing the main classes.",
            TaskKind::SourcesJar => "Assembles a jar archive containing the main sources.",
            TaskKind::Test => "Runs the unit tests.",
            TaskKind::Run => "Runs the application's main class.",
            TaskKind::Assemble => "Assembles the outputs of this project.",
            TaskKind::Check => "Runs all checks.",
            TaskKind::Build => "Assembles and tests this project.",
            TaskKind::LoomRun(_) => "Runs a Fabric Loom run configuration.",
            TaskKind::LoomDownloadAssets => "Downloads the Minecraft asset index and objects.",
            TaskKind::LoomGenSources => "Decompiles Minecraft sources with Vineflower.",
            TaskKind::LoomRemapJar => {
                "Builds the remapped mod jar (alias of jar without mappings)."
            }
            TaskKind::Custom(_) => "",
        }
    }

    pub fn is_actionable(&self) -> bool {
        !matches!(
            self,
            TaskKind::Classes
                | TaskKind::TestClasses
                | TaskKind::Assemble
                | TaskKind::Check
                | TaskKind::Build
        )
    }

    pub fn requires_java(&self) -> bool {
        matches!(
            self,
            TaskKind::CompileJava
                | TaskKind::ProcessResources
                | TaskKind::Classes
                | TaskKind::CompileTestJava
                | TaskKind::ProcessTestResources
                | TaskKind::TestClasses
                | TaskKind::Jar
                | TaskKind::SourcesJar
                | TaskKind::Test
                | TaskKind::Run
                | TaskKind::LoomRun(_)
                | TaskKind::LoomDownloadAssets
                | TaskKind::LoomGenSources
                | TaskKind::LoomRemapJar
        )
    }

    pub fn exists_for(&self, project: &Project) -> bool {
        if let TaskKind::Custom(name) = self {
            return project.custom_tasks.contains_key(name);
        }
        if let TaskKind::LoomRun(name) = self {
            return project.plugins.contains("fabric-loom") && project.loom_runs.contains_key(name);
        }
        if matches!(
            self,
            TaskKind::LoomDownloadAssets | TaskKind::LoomGenSources | TaskKind::LoomRemapJar
        ) {
            return project.plugins.contains("fabric-loom");
        }
        if self.requires_java() && !project.is_java() {
            return false;
        }
        if matches!(self, TaskKind::Run) && !project.is_application() {
            return false;
        }
        if matches!(self, TaskKind::SourcesJar) && !project.java.with_sources_jar {
            return false;
        }
        if matches!(self, TaskKind::Jar) && !project.jar_enabled {
            return false;
        }
        true
    }

    pub fn list_order(&self) -> u32 {
        match self {
            TaskKind::Clean => 10,
            TaskKind::CompileJava => 20,
            TaskKind::ProcessResources => 21,
            TaskKind::Classes => 22,
            TaskKind::CompileTestJava => 23,
            TaskKind::ProcessTestResources => 24,
            TaskKind::TestClasses => 25,
            TaskKind::Jar => 30,
            TaskKind::SourcesJar => 33,
            TaskKind::Test => 31,
            TaskKind::Run => 32,
            TaskKind::LoomDownloadAssets => 33,
            TaskKind::LoomGenSources => 34,
            TaskKind::LoomRun(_) => 36,
            TaskKind::LoomRemapJar => 37,
            TaskKind::Assemble => 40,
            TaskKind::Check => 41,
            TaskKind::Build => 42,
            TaskKind::Custom(_) => 100,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Executed,
    UpToDate,
    NoSource,
    Skipped,
    Lifecycle,
}

pub struct TaskExecution {
    pub status: TaskStatus,
    pub output: String,
}

impl TaskExecution {
    pub fn new(status: TaskStatus) -> Self {
        Self {
            status,
            output: String::new(),
        }
    }

    pub fn with_output(status: TaskStatus, output: impl Into<String>) -> Self {
        Self {
            status,
            output: output.into(),
        }
    }
}

pub struct TaskEnv<'a> {
    pub build: &'a Build,
    pub cp: &'a ClasspathManager,
    pub opts: &'a Options,
    pub project: &'a Project,
}

pub fn execute_task(env: &TaskEnv, kind: &TaskKind) -> Result<TaskExecution> {
    match kind {
        TaskKind::Clean => clean_task(env),
        TaskKind::CompileJava => compile_task(env, false),
        TaskKind::CompileTestJava => compile_task(env, true),
        TaskKind::ProcessResources => process_resources_task(env, false),
        TaskKind::ProcessTestResources => process_resources_task(env, true),
        TaskKind::Jar => jar_task(env),
        TaskKind::SourcesJar => sources_jar_task(env),
        TaskKind::Test => test_task(env),
        TaskKind::Run => run_task(env),
        TaskKind::LoomRun(name) => loom_run_task(env, name),
        TaskKind::LoomDownloadAssets => loom_download_assets_task(env),
        TaskKind::LoomGenSources => loom_gen_sources_task(env),
        TaskKind::LoomRemapJar => Ok(TaskExecution::new(TaskStatus::Lifecycle)),
        TaskKind::Custom(name) => custom_task(env, name),
        TaskKind::Classes
        | TaskKind::TestClasses
        | TaskKind::Assemble
        | TaskKind::Check
        | TaskKind::Build => Ok(TaskExecution::new(TaskStatus::Lifecycle)),
    }
}

#[derive(Serialize, Deserialize, Debug)]
struct TaskState {
    fingerprint: String,
}

fn state_file(project: &Project, task: &str) -> PathBuf {
    project.state_dir().join(format!("{}.json", task))
}

fn state_matches(project: &Project, task: &str, fingerprint: &str) -> bool {
    let Ok(text) = fs::read_to_string(state_file(project, task)) else {
        return false;
    };
    match serde_json::from_str::<TaskState>(&text) {
        Ok(state) => state.fingerprint == fingerprint,
        Err(_) => false,
    }
}

fn save_state(project: &Project, task: &str, fingerprint: &str) -> Result<()> {
    let state = TaskState {
        fingerprint: fingerprint.to_string(),
    };
    let json = serde_json::to_vec(&state)?;
    util::atomic_write(&state_file(project, task), &json)
}

fn hash_parts(parts: &[String]) -> String {
    let mut buf = String::new();
    for part in parts {
        buf.push_str(&part.len().to_string());
        buf.push(':');
        buf.push_str(part);
        buf.push('\n');
    }
    util::sha1_hex(buf.as_bytes())
}

fn clean_task(env: &TaskEnv) -> Result<TaskExecution> {
    let build_dir = env.project.build_dir();
    if build_dir.exists() {
        fs::remove_dir_all(&build_dir)
            .with_context(|| format!("failed to delete {}", build_dir.display()))?;
    }
    env.cp.clear();
    Ok(TaskExecution::new(TaskStatus::Executed))
}

// ---------------------------------------------------------------------------
// Java compilation
// ---------------------------------------------------------------------------

pub fn collect_java_sources(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut sources = Vec::new();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        util::collect_files(dir, &mut files);
        for file in files {
            if file.extension().and_then(|e| e.to_str()) == Some("java") {
                sources.push(file);
            }
        }
    }
    sources.sort();
    sources.dedup();
    sources
}

fn find_highest_cached_module(group: &str, artifact: &str) -> Option<PathBuf> {
    let root = util::gradle_user_home()
        .join("caches/modules-2/files-2.1")
        .join(group)
        .join(artifact);
    let entries = fs::read_dir(&root).ok()?;
    let mut versions: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    versions.sort_by(|a, b| crate::maven::version::compare_versions(a, b));
    for version in versions.iter().rev() {
        let filename = format!("{}-{}.jar", artifact, version);
        let version_dir = root.join(version);
        let mut stack = vec![version_dir];
        while let Some(dir) = stack.pop() {
            let Ok(files) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in files.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.file_name().and_then(|n| n.to_str()) == Some(filename.as_str()) {
                    return Some(path);
                }
            }
        }
    }
    None
}

fn find_loom_mappings_tiny(project: &Project) -> Option<PathBuf> {
    let mc_version = project.dependencies.iter().find_map(|entry| {
        if entry.config == "minecraft" {
            if let crate::model::DepKind::Module(coord) = &entry.kind {
                if coord.module.group == "com.mojang" && coord.module.name == "minecraft" {
                    return coord.version.clone();
                }
            }
        }
        None
    })?;
    let root = util::gradle_user_home()
        .join("caches/fabric-loom")
        .join(&mc_version);
    let mut candidates = Vec::new();
    let mut push_dir = |dir: &Path| {
        let tiny = dir.join("mappings.tiny");
        if tiny.is_file() {
            candidates.push(tiny);
        }
    };
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                push_dir(&entry.path());
            }
        }
    }
    let local = project.dir.join(".gradle/loom-cache");
    if let Ok(entries) = fs::read_dir(&local) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                push_dir(&entry.path());
            }
        }
    }
    candidates.sort_by_key(|p| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    });
    candidates.pop()
}

fn compile_task(env: &TaskEnv, test: bool) -> Result<TaskExecution> {
    let project = env.project;
    let task_name = if test {
        "compileTestJava"
    } else {
        "compileJava"
    };
    let set = if test {
        &project.source_sets.test
    } else {
        &project.source_sets.main
    };
    let source_dirs: Vec<PathBuf> = set.java_dirs.iter().map(|d| project.abs_path(d)).collect();
    let sources = collect_java_sources(&source_dirs);
    let classes_dir = project.classes_dir(test);

    if sources.is_empty() {
        // Keep an (empty) output directory so that downstream classpaths and
        // incremental fingerprints are stable, and drop stale classes from a
        // previous build.
        if classes_dir.exists() {
            fs::remove_dir_all(&classes_dir)?;
        }
        fs::create_dir_all(&classes_dir)?;
        let _ = fs::remove_file(state_file(project, task_name));
        return Ok(TaskExecution::new(TaskStatus::NoSource));
    }

    let cp = env.cp.resolve(
        env.build,
        &project.path,
        if test {
            CpKind::TestCompile
        } else {
            CpKind::MainCompile
        },
    )?;

    let compile_opts = if test {
        &project.compile_test
    } else {
        &project.compile_main
    };
    let (jdk, release_flag, source_target) = jdk_for_compile(
        project.java.toolchain,
        compile_opts.release,
        project.java.source_compatibility,
        project.java.target_compatibility,
    )
    .with_context(|| format!("failed to select a JDK for project {}", project.path))?;

    let encoding = compile_opts
        .encoding
        .clone()
        .unwrap_or_else(|| "UTF-8".to_string());

    // Build javac arguments (without sources first, which are appended after
    // the fingerprint is computed).
    let mut args: Vec<String> = Vec::new();
    if let Some(rel) = release_flag {
        args.push("--release".into());
        args.push(rel.to_string());
    } else if let Some((s, t)) = source_target {
        args.push("-source".into());
        args.push(s.to_string());
        args.push("-target".into());
        args.push(t.to_string());
    }
    args.push("-encoding".into());
    args.push(encoding.clone());
    // Gradle's JavaCompile defaults `options.debug = true` and passes `-g`.
    if compile_opts.debug.unwrap_or(true) {
        args.push("-g".into());
    } else {
        args.push("-g:none".into());
    }
    args.push("-d".into());
    args.push(classes_dir.to_string_lossy().to_string());
    if !cp.entries.is_empty() {
        args.push("-cp".into());
        args.push(join_paths(&cp.entries));
    }
    let mut ap_path = cp.ap_path.clone();
    if !ap_path.is_empty() && project.plugins.contains("fabric-loom") {
        for artifact in ["fabric-mixin-compile-extensions", "mapping-io"] {
            if let Some(jar) = find_highest_cached_module("net.fabricmc", artifact) {
                if !ap_path.contains(&jar) {
                    ap_path.push(jar);
                }
            }
        }
    }
    if !ap_path.is_empty() {
        args.push("-processorpath".into());
        args.push(join_paths(&ap_path));
    } else {
        // JDK 23+ (including JDK 27) disabled implicit annotation processing;
        // make that explicit so javac never scans the classpath for processors.
        args.push("-proc:none".into());
    }
    for extra in &compile_opts.extra_args {
        args.push(extra.clone());
    }
    // Fabric Loom configures the Mixin annotation processor with named ->
    // intermediary mappings. Replicate the essential compiler arguments using
    // the cached mappings file.
    if !ap_path.is_empty() && project.plugins.contains("fabric-loom") {
        if let Some(mappings) = find_loom_mappings_tiny(project) {
            let mixin_cache = project.build_dir().join("loom-cache").join("mixin");
            let _ = fs::create_dir_all(&mixin_cache);
            let out_map = mixin_cache.join(format!(
                "{}-{}.tiny",
                if test { "test" } else { "main" },
                project.name
            ));
            let refmap = classes_dir.join(format!("{}.refmap.json", project.name));
            args.push(format!(
                "-AinMapFileNamedIntermediary={}",
                mappings.to_string_lossy()
            ));
            args.push(format!(
                "-AoutMapFileNamedIntermediary={}",
                out_map.to_string_lossy()
            ));
            args.push(format!("-AoutRefMapFile={}", refmap.to_string_lossy()));
            args.push("-AdefaultObfuscationEnv=named:intermediary".to_string());
            args.push("-Aquiet=true".to_string());
        }
    }

    let extra_sources: Vec<(String, Vec<PathBuf>, PathBuf)> = if test {
        Vec::new()
    } else {
        project
            .source_sets
            .extra
            .iter()
            .filter_map(|(name, set)| {
                let dirs: Vec<PathBuf> =
                    set.java_dirs.iter().map(|d| project.abs_path(d)).collect();
                let sources = collect_java_sources(&dirs);
                if sources.is_empty() {
                    None
                } else {
                    Some((name.clone(), sources, project.extra_classes_dir(name)))
                }
            })
            .collect()
    };

    // Fingerprint: sources (content), classpath, processor path, compiler
    // options, javac version and output directory.
    let mut parts = vec![
        "compile-v2".to_string(),
        test.to_string(),
        jdk.version.to_string(),
        jdk.version_output.clone(),
        args.join("\u{1f}"),
    ];
    for src in &sources {
        let rel = src.strip_prefix(&project.dir).unwrap_or(src);
        parts.push(format!("src:{}:{}", rel.display(), util::hash_file(src)?));
    }
    for (name, extra_srcs, _) in &extra_sources {
        for src in extra_srcs {
            let rel = src.strip_prefix(&project.dir).unwrap_or(src);
            parts.push(format!(
                "extra:{}:{}:{}",
                name,
                rel.display(),
                util::hash_file(src)?
            ));
        }
    }
    for entry in &cp.entries {
        parts.push(format!(
            "cp:{}:{}",
            entry.display(),
            util::fingerprint_path(entry)
        ));
    }
    for entry in &cp.ap_path {
        parts.push(format!(
            "ap:{}:{}",
            entry.display(),
            util::fingerprint_path(entry)
        ));
    }
    let fingerprint = hash_parts(&parts);

    if classes_dir.is_dir() && state_matches(project, task_name, &fingerprint) {
        return Ok(TaskExecution::new(TaskStatus::UpToDate));
    }

    if let Some(parent) = classes_dir.parent() {
        fs::create_dir_all(parent)?;
    }
    // Compile into a clean classes directory so stale class files from removed
    // sources do not linger.
    if classes_dir.exists() {
        fs::remove_dir_all(&classes_dir)?;
    }
    fs::create_dir_all(&classes_dir)?;

    util::info(format!(
        "glasew: compiling {} Java source file(s) with {} ({}) for project {}",
        sources.len(),
        jdk.javac.display(),
        jdk.version_output,
        project.path
    ));

    // Prefer the persistent in-process compiler daemon (keeps javac classes
    // and JIT code warm between invocations). Fall back to a fresh javac
    // process when the daemon is disabled or unavailable.
    let (exit_code, mut combined, used_daemon) =
        match crate::javac_daemon::try_compile(&jdk, &args, &sources) {
            Some((code, output)) => (code, output, true),
            None => {
                let argfile = project
                    .build_dir()
                    .join("tmp")
                    .join(task_name)
                    .join("javac.args");
                if let Some(parent) = argfile.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut argfile_content = String::new();
                for arg in &args {
                    argfile_content.push_str(&quote_argfile_arg(arg));
                    argfile_content.push('\n');
                }
                for src in &sources {
                    argfile_content.push_str(&quote_argfile_arg(&src.to_string_lossy()));
                    argfile_content.push('\n');
                }
                fs::write(&argfile, argfile_content).with_context(|| {
                    format!("failed to write javac argfile {}", argfile.display())
                })?;
                let output = Command::new(&jdk.javac)
                    .arg(format!("@{}", argfile.display()))
                    .current_dir(&project.dir)
                    .output()
                    .with_context(|| format!("failed to start javac at {}", jdk.javac.display()))?;
                (
                    output.status.code().unwrap_or(-1),
                    combine_output(&output.stdout, &output.stderr),
                    false,
                )
            }
        };
    if used_daemon {
        util::info("glasew: compiled with the warm javac daemon");
    }
    if exit_code != 0 {
        bail!(
            "Execution failed for task '{}' in project {}.\n> Compilation failed (javac exit code {})\n{}",
            task_name,
            project.path,
            exit_code,
            combined.trim_end()
        );
    }

    // Compile additional source sets (for example `java17` used for
    // multi-release jars) after the main source set succeeds.
    for (set_name, extra_srcs, out_dir) in &extra_sources {
        if out_dir.exists() {
            fs::remove_dir_all(out_dir)?;
        }
        fs::create_dir_all(out_dir)?;
        let release = set_name
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse::<u32>()
            .unwrap_or(17);
        let mut extra_args = vec![
            "--release".to_string(),
            release.to_string(),
            "-encoding".to_string(),
            encoding.clone(),
            "-g".to_string(),
            "-proc:none".to_string(),
            "-d".to_string(),
            out_dir.to_string_lossy().to_string(),
        ];
        let mut extra_cp: Vec<PathBuf> = vec![classes_dir.clone()];
        for entry in &cp.entries {
            if !extra_cp.contains(entry) {
                extra_cp.push(entry.clone());
            }
        }
        extra_args.push("-cp".into());
        extra_args.push(join_paths(&extra_cp));
        let (extra_exit, extra_combined, _) =
            match crate::javac_daemon::try_compile(&jdk, &extra_args, extra_srcs) {
                Some(result) => (result.0, result.1, true),
                None => {
                    let argfile = project
                        .build_dir()
                        .join("tmp")
                        .join(format!("compile-{}", set_name))
                        .join("javac.args");
                    if let Some(parent) = argfile.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let mut content = String::new();
                    for arg in &extra_args {
                        content.push_str(&quote_argfile_arg(arg));
                        content.push('\n');
                    }
                    for src in extra_srcs {
                        content.push_str(&quote_argfile_arg(&src.to_string_lossy()));
                        content.push('\n');
                    }
                    fs::write(&argfile, content)?;
                    let output = Command::new(&jdk.javac)
                        .arg(format!("@{}", argfile.display()))
                        .current_dir(&project.dir)
                        .output()
                        .with_context(|| {
                            format!("failed to start javac at {}", jdk.javac.display())
                        })?;
                    (
                        output.status.code().unwrap_or(-1),
                        combine_output(&output.stdout, &output.stderr),
                        false,
                    )
                }
            };
        if !extra_combined.trim().is_empty() {
            combined.push_str(&extra_combined);
        }
        if extra_exit != 0 {
            bail!(
                "Execution failed for task 'compileJava' in project {}.\n> Compilation of source set '{}' failed (javac exit code {})\n{}",
                project.path,
                set_name,
                extra_exit,
                extra_combined.trim_end()
            );
        }
    }

    save_state(project, task_name, &fingerprint)?;
    let output_text = if combined.trim().is_empty() {
        String::new()
    } else {
        combined
    };
    Ok(TaskExecution::with_output(
        TaskStatus::Executed,
        output_text,
    ))
}

fn combine_output(stdout: &[u8], stderr: &[u8]) -> String {
    let mut out = String::new();
    let a = String::from_utf8_lossy(stdout);
    let b = String::from_utf8_lossy(stderr);
    out.push_str(&a);
    if !a.is_empty() && !b.is_empty() && !a.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&b);
    out
}

fn quote_argfile_arg(arg: &str) -> String {
    if arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || c == '"' || c == '\'' || c == '#' || c == '\\')
    {
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('"');
        for ch in arg.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    } else {
        arg.to_string()
    }
}

fn join_paths(paths: &[PathBuf]) -> String {
    let sep = if cfg!(windows) { ";" } else { ":" };
    paths
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join(sep)
}

// ---------------------------------------------------------------------------
// Resources
// ---------------------------------------------------------------------------

fn process_resources_task(env: &TaskEnv, test: bool) -> Result<TaskExecution> {
    let project = env.project;
    let task_name = if test {
        "processTestResources"
    } else {
        "processResources"
    };
    let set = if test {
        &project.source_sets.test
    } else {
        &project.source_sets.main
    };
    let output_dir = project.resources_output_dir(test);

    // rel path -> source file (later source dirs win)
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in &set.resource_dirs {
        let base = project.abs_path(dir);
        if !base.is_dir() {
            continue;
        }
        let mut found = Vec::new();
        util::collect_files(&base, &mut found);
        found.sort();
        for file in found {
            let Ok(rel) = file.strip_prefix(&base) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let included = set.resource_includes.is_empty()
                || set
                    .resource_includes
                    .iter()
                    .any(|p| util::glob_match(p, &rel_str));
            let excluded = set
                .resource_excludes
                .iter()
                .any(|p| util::glob_match(p, &rel_str));
            let task_opts = if test {
                None
            } else {
                Some(&project.process_resources)
            };
            let task_included = task_opts
                .map(|o| {
                    o.includes.is_empty()
                        || o.includes.iter().any(|p| util::glob_match(p, &rel_str))
                })
                .unwrap_or(true);
            let task_excluded = task_opts
                .map(|o| o.excludes.iter().any(|p| util::glob_match(p, &rel_str)))
                .unwrap_or(false);
            if included && !excluded && task_included && !task_excluded {
                files.insert(rel_str, file);
            }
        }
    }

    // Additional `processResources.from(...)` sources (including jars from
    // configurations with `into` / `rename`).
    let mut extra_entries: Vec<(String, SourceContent)> = Vec::new();
    if !test {
        let opts = &project.process_resources;
        if !opts.sources.is_empty() {
            let spec = CopySpec {
                sources: opts.sources.clone(),
                ..Default::default()
            };
            extra_entries = build_copy_entries(env, &spec, false)?;
        }
    }

    if files.is_empty() && extra_entries.is_empty() {
        if output_dir.exists() {
            fs::remove_dir_all(&output_dir)?;
        }
        fs::create_dir_all(&output_dir)?;
        let _ = fs::remove_file(state_file(project, task_name));
        return Ok(TaskExecution::new(TaskStatus::NoSource));
    }

    let mut entries: BTreeMap<String, SourceContent> = BTreeMap::new();
    for (rel, file) in &files {
        entries.insert(rel.clone(), SourceContent::File(file.clone()));
    }
    for (rel, content) in extra_entries {
        entries.insert(rel, content);
    }

    let mut parts = vec![
        "resources-v2".to_string(),
        test.to_string(),
        set.resource_includes.join(","),
        set.resource_excludes.join(","),
    ];
    if !test {
        let opts = &project.process_resources;
        parts.push(format!(
            "expand:{}",
            opts.expand
                .iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect::<Vec<_>>()
                .join("\u{1f}")
        ));
        for rule in &opts.files_matching {
            parts.push(format!(
                "filesMatching:{}:{}",
                rule.patterns.join(","),
                rule.properties
                    .iter()
                    .map(|(k, v)| format!("{}={}", k, v))
                    .collect::<Vec<_>>()
                    .join("\u{1f}")
            ));
        }
    }
    for (rel, content) in &entries {
        parts.push(format!("{}:{}", rel, content.fingerprint()?));
    }
    let fingerprint = hash_parts(&parts);

    if output_dir.is_dir() && state_matches(project, task_name, &fingerprint) {
        return Ok(TaskExecution::new(TaskStatus::UpToDate));
    }

    if output_dir.exists() {
        fs::remove_dir_all(&output_dir)?;
    }
    fs::create_dir_all(&output_dir)?;
    for (rel, content) in &entries {
        let dest = output_dir.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut properties = BTreeMap::new();
        if !test {
            properties.extend(project.process_resources.expand.clone());
            for rule in &project.process_resources.files_matching {
                if rule.patterns.iter().any(|p| util::glob_match(p, rel)) {
                    properties.extend(rule.properties.clone());
                }
            }
        }
        if properties.is_empty() {
            fs::write(&dest, &*content.bytes()?).with_context(|| {
                format!("failed to write resource {}", dest.display())
            })?;
        } else {
            let bytes = content.bytes()?;
            match String::from_utf8(bytes.into_owned()) {
                Ok(text) => {
                    let expanded = expand_placeholders(&text, &properties);
                    fs::write(&dest, expanded).with_context(|| {
                        format!("failed to write resource {}", dest.display())
                    })?;
                }
                Err(err) => {
                    // Binary files are copied untouched even if a matching
                    // expand rule was configured.
                    fs::write(&dest, err.into_bytes()).with_context(|| {
                        format!("failed to write resource {}", dest.display())
                    })?;
                }
            }
        }
    }
    save_state(project, task_name, &fingerprint)?;
    Ok(TaskExecution::new(TaskStatus::Executed))
}

/// Gradle's `expand` uses Groovy's SimpleTemplateEngine; the commonly used
/// `${property}` placeholders are replaced here. Unknown placeholders are
/// left untouched.
fn expand_placeholders(text: &str, properties: &BTreeMap<String, String>) -> String {
    let mut out = text.to_string();
    for (key, value) in properties {
        out = out.replace(&format!("${{{}}}", key), value);
    }
    out
}

// ---------------------------------------------------------------------------
// Shared CopySpec / Zip helpers (custom Copy & Zip tasks, jar extras, archives)
// ---------------------------------------------------------------------------

use std::borrow::Cow;

enum SourceContent {
    File(PathBuf),
    Bytes(Vec<u8>),
}

impl SourceContent {
    fn bytes(&self) -> Result<Cow<'_, [u8]>> {
        match self {
            SourceContent::File(path) => fs::read(path)
                .map(Cow::Owned)
                .with_context(|| format!("failed to read {}", path.display())),
            SourceContent::Bytes(bytes) => Ok(Cow::Borrowed(bytes)),
        }
    }

    fn fingerprint(&self) -> Result<String> {
        Ok(util::sha1_hex(&self.bytes()?))
    }
}

struct SourceEntry {
    rel: String,
    content: SourceContent,
}

fn expand_source_entries(env: &TaskEnv, source: &CopySource) -> Result<Vec<SourceEntry>> {
    match source {
        CopySource::Path(path) => collect_path_entries(path),
        CopySource::Files(paths) => {
            let mut out = Vec::new();
            for path in paths {
                out.extend(collect_path_entries(path)?);
            }
            Ok(out)
        }
        CopySource::ZipTree(archive) => collect_zip_entries(archive),
        CopySource::ConfigZipTree(config) => {
            let artifacts =
                env.cp
                    .resolve_named_configuration(env.build, &env.project.path, config)?;
            let mut out = Vec::new();
            for artifact in artifacts {
                let entries = collect_zip_entries(&artifact).with_context(|| {
                    format!(
                        "failed to unpack {} from configuration '{}'",
                        artifact.display(),
                        config
                    )
                })?;
                out.extend(entries);
            }
            Ok(out)
        }
        CopySource::ConfigFiles(config) => {
            let artifacts =
                env.cp
                    .resolve_named_configuration(env.build, &env.project.path, config)?;
            let mut out = Vec::new();
            for artifact in artifacts {
                let rel = artifact
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| artifact.to_string_lossy().to_string());
                out.push(SourceEntry {
                    rel,
                    content: SourceContent::File(artifact),
                });
            }
            Ok(out)
        }
        CopySource::TaskArchive(task) => {
            let archive = archive_for_task(env.project, task)?;
            collect_zip_entries(&archive)
        }
    }
}

pub fn archive_for_task(project: &Project, task: &str) -> Result<PathBuf> {
    if task == "jar" {
        return Ok(project.jar_path());
    }
    if task == "sourcesJar" {
        return Ok(project.sources_jar_path());
    }
    if let Some(custom) = project.custom_tasks.get(task) {
        if custom.is_zip() {
            return Ok(project.custom_zip_path(custom));
        }
        bail!("task '{}' is not a Zip task and produces no archive", task);
    }
    bail!("unknown archive-producing task '{}'", task)
}

fn collect_path_entries(path: &Path) -> Result<Vec<SourceEntry>> {
    let mut out = Vec::new();
    if path.is_dir() {
        let mut files = Vec::new();
        util::collect_files(path, &mut files);
        files.sort();
        for file in files {
            if let Ok(rel) = file.strip_prefix(path) {
                out.push(SourceEntry {
                    rel: rel.to_string_lossy().replace('\\', "/"),
                    content: SourceContent::File(file),
                });
            }
        }
    } else if path.is_file() {
        let rel = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        out.push(SourceEntry {
            rel,
            content: SourceContent::File(path.to_path_buf()),
        });
    } else {
        util::info(format!(
            "glasew: copy source does not exist, skipping: {}",
            path.display()
        ));
    }
    Ok(out)
}

fn collect_zip_entries(archive: &Path) -> Result<Vec<SourceEntry>> {
    let file = fs::File::open(archive)
        .with_context(|| format!("failed to open archive {}", archive.display()))?;
    let mut zip = ZipArchive::new(file)
        .with_context(|| format!("failed to read archive {}", archive.display()))?;
    let mut out = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).with_context(|| {
            format!(
                "failed to read archive entry {} in {}",
                i,
                archive.display()
            )
        })?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        if name.is_empty() || name.ends_with('/') {
            continue;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).with_context(|| {
            format!("failed to read entry '{}' from {}", name, archive.display())
        })?;
        out.push(SourceEntry {
            rel: name,
            content: SourceContent::Bytes(bytes),
        });
    }
    Ok(out)
}

fn matches_patterns(rel: &str, includes: &[String], excludes: &[String]) -> bool {
    let included = includes.is_empty() || includes.iter().any(|p| util::glob_match(p, rel));
    let excluded = excludes.iter().any(|p| util::glob_match(p, rel));
    included && !excluded
}

fn apply_literal_replace_first(text: &str, pattern: &str, replacement: &str) -> String {
    if let Some(prefix) = pattern.strip_prefix('^') {
        if let Some(rest) = text.strip_prefix(prefix) {
            return format!("{}{}", replacement, rest);
        }
        return text.to_string();
    }
    if pattern.is_empty() {
        return text.to_string();
    }
    if let Some(pos) = text.find(pattern) {
        format!(
            "{}{}{}",
            &text[..pos],
            replacement,
            &text[pos + pattern.len()..]
        )
    } else {
        text.to_string()
    }
}

fn apply_path_op(path: &str, op: &PathOp) -> String {
    match op {
        PathOp::ReplaceFirst {
            pattern,
            replacement,
        } => apply_literal_replace_first(path, pattern, replacement),
        PathOp::Replace { from, to } => path.replace(from, to),
        PathOp::Set(value) => value.clone(),
    }
}

fn apply_rename(rel: &str, rename: &RenameSpec) -> String {
    match rename {
        RenameSpec::Constant(name) => {
            if name.contains('/') {
                name.clone()
            } else if let Some((dir, _)) = rel.rsplit_once('/') {
                format!("{}/{}", dir, name)
            } else {
                name.clone()
            }
        }
        RenameSpec::ReplaceFirst {
            pattern,
            replacement,
        } => {
            if let Some((dir, file)) = rel.rsplit_once('/') {
                format!(
                    "{}/{}",
                    dir,
                    apply_literal_replace_first(file, pattern, replacement)
                )
            } else {
                apply_literal_replace_first(rel, pattern, replacement)
            }
        }
    }
}

fn relative_into_prefix(project: &Project, into: &Path) -> String {
    let relative = if into.is_absolute() {
        into.strip_prefix(&project.dir).unwrap_or(into)
    } else {
        into
    };
    relative.to_string_lossy().replace('\\', "/")
}

fn expand_content(content: SourceContent, properties: &BTreeMap<String, String>) -> SourceContent {
    let bytes = match &content {
        SourceContent::File(path) => match fs::read(path) {
            Ok(bytes) => bytes,
            Err(_) => return content,
        },
        SourceContent::Bytes(bytes) => bytes.clone(),
    };
    match String::from_utf8(bytes) {
        Ok(text) => SourceContent::Bytes(expand_placeholders(&text, properties).into_bytes()),
        Err(_) => content,
    }
}

fn transform_entry(
    env: &TaskEnv,
    root: &CopySpec,
    child: &CopySourceSpec,
    entry: SourceEntry,
) -> Result<Option<(String, SourceContent)>> {
    let mut rel = entry.rel;
    if !matches_patterns(&rel, &root.includes, &root.excludes)
        || !matches_patterns(&rel, &child.includes, &child.excludes)
    {
        return Ok(None);
    }
    for rename in &root.renames {
        rel = apply_rename(&rel, rename);
    }
    for rename in &child.renames {
        rel = apply_rename(&rel, rename);
    }
    for op in &root.each_file {
        rel = apply_path_op(&rel, op);
    }
    for op in &child.each_file {
        rel = apply_path_op(&rel, op);
    }
    if let Some(into) = &child.into {
        let prefix = relative_into_prefix(env.project, into);
        let prefix = prefix.trim_matches('/');
        if !prefix.is_empty() {
            rel = format!("{}/{}", prefix, rel.trim_start_matches('/'));
        }
    }
    let mut properties = root.expand.clone();
    properties.extend(child.expand.clone());
    let mut content = entry.content;
    if !properties.is_empty() {
        content = expand_content(content, &properties);
    }
    Ok(Some((rel, content)))
}

fn insert_ordered(
    out: &mut Vec<(String, SourceContent)>,
    index: &mut HashMap<String, usize>,
    rel: String,
    content: SourceContent,
    duplicates_exclude: bool,
) {
    if let Some(&existing) = index.get(&rel) {
        if duplicates_exclude {
            return;
        }
        out[existing].1 = content;
    } else {
        index.insert(rel.clone(), out.len());
        out.push((rel, content));
    }
}

fn build_copy_entries(
    env: &TaskEnv,
    spec: &CopySpec,
    duplicates_exclude: bool,
) -> Result<Vec<(String, SourceContent)>> {
    let mut out: Vec<(String, SourceContent)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for source_spec in &spec.sources {
        let entries = expand_source_entries(env, &source_spec.source)?;
        for entry in entries {
            if let Some((rel, content)) = transform_entry(env, spec, source_spec, entry)? {
                insert_ordered(&mut out, &mut index, rel, content, duplicates_exclude);
            }
        }
    }
    Ok(out)
}

fn write_copy_entries(dest: &Path, entries: &[(String, SourceContent)]) -> Result<()> {
    if dest.exists() {
        fs::remove_dir_all(dest).with_context(|| format!("failed to clean {}", dest.display()))?;
    }
    fs::create_dir_all(dest).with_context(|| format!("failed to create {}", dest.display()))?;
    for (rel, content) in entries {
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            bail!("refusing to copy unsafe relative path '{}'", rel);
        }
        let target = dest.join(rel_path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = content.bytes()?;
        fs::write(&target, &*bytes)
            .with_context(|| format!("failed to write {}", target.display()))?;
    }
    Ok(())
}

fn ensure_zip_parent_dirs(
    zip: &mut ZipWriter<fs::File>,
    dirs: &mut HashSet<String>,
    name: &str,
    options: SimpleFileOptions,
) -> Result<()> {
    let parts: Vec<&str> = name.split('/').collect();
    if parts.len() <= 1 {
        return Ok(());
    }
    let mut prefix = String::new();
    for part in &parts[..parts.len() - 1] {
        if part.is_empty() {
            continue;
        }
        prefix.push_str(part);
        prefix.push('/');
        if dirs.insert(prefix.clone()) {
            zip.add_directory(prefix.as_str(), options)
                .with_context(|| format!("failed to add directory entry {}", prefix))?;
        }
    }
    Ok(())
}

fn write_zip_archive(
    dest: &Path,
    entries: &[(String, SourceContent)],
    manifest: Option<&[u8]>,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = util::temp_sibling(dest);
    let result = (|| -> Result<()> {
        let file = fs::File::create(&tmp)
            .with_context(|| format!("failed to create {}", tmp.display()))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let mut dirs: HashSet<String> = HashSet::new();
        let mut wrote_manifest = false;
        if let Some(manifest_bytes) = manifest {
            ensure_zip_parent_dirs(&mut zip, &mut dirs, "META-INF/MANIFEST.MF", options)?;
            zip.start_file("META-INF/MANIFEST.MF", options)
                .context("failed to add manifest to archive")?;
            zip.write_all(manifest_bytes)?;
            wrote_manifest = true;
        }
        for (name, content) in entries {
            if wrote_manifest && name == "META-INF/MANIFEST.MF" {
                continue;
            }
            ensure_zip_parent_dirs(&mut zip, &mut dirs, name, options)?;
            let bytes = content.bytes()?;
            zip.start_file(name.as_str(), options)
                .with_context(|| format!("failed to add {} to archive", name))?;
            zip.write_all(&*bytes)?;
        }
        zip.finish().context("failed to finish archive")?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("failed to write {}", dest.display()));
    }
    Ok(())
}

fn exec_custom_task(
    env: &TaskEnv,
    name: &str,
    task: &crate::model::CustomTask,
) -> Result<TaskExecution> {
    let project = env.project;
    if !task.enabled {
        return Ok(TaskExecution::new(TaskStatus::Skipped));
    }
    let opts: &ExecOptions = &task.exec;
    let Some(program) = opts.program.as_deref() else {
        bail!(
            "Execution failed for task '{}': Exec task has no command line",
            name
        );
    };
    let working_dir = opts
        .working_dir
        .clone()
        .unwrap_or_else(|| project.dir.clone());
    util::info(format!(
        "glasew: task {} running `{} {}` in {}",
        name,
        program,
        opts.args.join(" "),
        working_dir.display()
    ));
    let status = Command::new(program)
        .args(&opts.args)
        .current_dir(&working_dir)
        .envs(&opts.env)
        .status()
        .with_context(|| {
            format!(
                "failed to start executable '{}' for task '{}'",
                program, name
            )
        })?;
    if !status.success() {
        bail!(
            "Execution failed for task '{}' in project {}: process '{}' finished with non-zero exit value {}",
            name,
            project.path,
            program,
            status.code().unwrap_or(-1)
        );
    }
    Ok(TaskExecution::new(TaskStatus::Executed))
}

fn custom_task(env: &TaskEnv, name: &str) -> Result<TaskExecution> {
    let project = env.project;
    let Some(task) = project.custom_tasks.get(name) else {
        bail!("Task '{}' not found in project '{}'.", name, project.path);
    };
    match task.kind {
        CustomTaskKind::Copy => {
            let Some(dest) = task.copy_spec.into.clone() else {
                bail!(
                    "Execution failed for task '{}': Copy task has no `into(...)` destination",
                    name
                );
            };
            let entries = build_copy_entries(env, &task.copy_spec, task.duplicates_exclude)?;
            write_copy_entries(&dest, &entries)?;
            util::info(format!(
                "glasew: task {} copied {} files to {}",
                name,
                entries.len(),
                dest.display()
            ));
            Ok(TaskExecution::new(TaskStatus::Executed))
        }
        CustomTaskKind::Zip => {
            let dest = project.custom_zip_path(task);
            let entries = build_copy_entries(env, &task.copy_spec, task.duplicates_exclude)?;
            write_zip_archive(&dest, &entries, None)?;
            util::info(format!(
                "glasew: task {} built {} ({} files)",
                name,
                dest.display(),
                entries.len()
            ));
            Ok(TaskExecution::new(TaskStatus::Executed))
        }
        CustomTaskKind::Exec => exec_custom_task(env, name, task),
        CustomTaskKind::GradlePlugin => crate::gradle_bridge::run_plugin_task(env, name, task),
        CustomTaskKind::Noop => Ok(TaskExecution::new(TaskStatus::Executed)),
        CustomTaskKind::TextCopy => {
            for (src, dst) in &task.gradle.text_copies {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(src, dst).with_context(|| {
                    format!(
                        "task '{}': failed to copy {} to {}",
                        name,
                        src.display(),
                        dst.display()
                    )
                })?;
            }
            Ok(TaskExecution::new(TaskStatus::Executed))
        }
    }
}

fn sources_jar_task(env: &TaskEnv) -> Result<TaskExecution> {
    let project = env.project;
    let dest = project.sources_jar_path();
    let opts = &project.sources_jar;
    let set = &project.source_sets.main;
    let mut out: Vec<(String, SourceContent)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    let mut add_dir = |dir: &Path| -> Result<()> {
        if !dir.is_dir() {
            return Ok(());
        }
        let mut files = Vec::new();
        util::collect_files(dir, &mut files);
        files.sort();
        for file in files {
            let Ok(rel) = file.strip_prefix(dir) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if !matches_patterns(&rel, &opts.includes, &opts.excludes) {
                continue;
            }
            insert_ordered(&mut out, &mut index, rel, SourceContent::File(file), true);
        }
        Ok(())
    };

    for dir in &set.java_dirs {
        add_dir(&project.abs_path(dir))?;
    }
    for dir in &set.resource_dirs {
        add_dir(&project.abs_path(dir))?;
    }
    let manifest = build_manifest(&BTreeMap::new());
    write_zip_archive(&dest, &out, Some(&manifest))?;
    util::info(format!(
        "glasew: built {} in project {}",
        dest.display(),
        project.path
    ));
    Ok(TaskExecution::new(TaskStatus::Executed))
}

// ---------------------------------------------------------------------------
// Jar packaging
// ---------------------------------------------------------------------------

fn collect_jar_entries(project: &Project) -> Vec<(String, PathBuf)> {
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    // Resources first, main classes second so classes win duplicates.
    let resources_dir = project.resources_output_dir(false);
    let classes_dir = project.classes_dir(false);
    for dir in [resources_dir, classes_dir] {
        if !dir.is_dir() {
            continue;
        }
        let mut found = Vec::new();
        util::collect_files(&dir, &mut found);
        found.sort();
        for file in found {
            if let Ok(rel) = file.strip_prefix(&dir) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                if rel == "META-INF/MANIFEST.MF" {
                    continue; // the real manifest is generated by glasew
                }
                if !matches_patterns(&rel, &project.jar.includes, &project.jar.excludes) {
                    continue;
                }
                files.insert(rel, file);
            }
        }
    }
    files.into_iter().collect()
}

// ---------------------------------------------------------------------------
// Fabric Loom metadata helpers (jar manifest, fabric.mod.json, include jars)
// ---------------------------------------------------------------------------

fn detect_gradle_version(project: &Project) -> String {
    let mut best: Option<String> = None;
    if let Ok(entries) = fs::read_dir(project.dir.join(".gradle")) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let looks_like_version = name.contains('.')
                && name
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
                && name
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.' || c == '-');
            if !looks_like_version {
                continue;
            }
            let replace = match &best {
                None => true,
                Some(current) => {
                    crate::maven::version::compare_versions(&name, current)
                        == std::cmp::Ordering::Greater
                }
            };
            if replace {
                best = Some(name);
            }
        }
    }
    if best.is_none() {
        // Fall back to the Gradle wrapper distribution version, which is
        // present even when the project-local `.gradle` directory has not been
        // copied (for example in a temporary build copy).
        let wrapper = project.dir.join("gradle/wrapper/gradle-wrapper.properties");
        if let Ok(text) = fs::read_to_string(wrapper) {
            for token in text.split("gradle-").skip(1) {
                let version: String = token
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '.')
                    .collect();
                if version.contains('.') {
                    best = Some(version);
                    break;
                }
            }
        }
    }
    best.unwrap_or_else(|| "unknown".to_string())
}

fn highest_cached_version(group: &str, artifact: &str) -> Option<String> {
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
    versions.pop()
}

fn dependency_version(project: &Project, group: &str, name: &str) -> Option<String> {
    project.dependencies.iter().find_map(|entry| {
        if let crate::model::DepKind::Module(coord) = &entry.kind {
            if coord.module.group == group && coord.module.name == name {
                return coord.version.clone();
            }
        }
        None
    })
}

/// Loom adds Fabric-* metadata attributes to the main jar manifest.
fn loom_manifest_attributes(project: &Project) -> BTreeMap<String, String> {
    let mut attrs = BTreeMap::new();
    attrs.insert(
        "Fabric-Mapping-Namespace".to_string(),
        "official".to_string(),
    );
    attrs.insert(
        "Fabric-Gradle-Version".to_string(),
        detect_gradle_version(project),
    );
    attrs.insert(
        "Fabric-Loom-Version".to_string(),
        project
            .loom_version
            .clone()
            .unwrap_or_else(|| "unknown".to_string()),
    );
    attrs.insert(
        "Fabric-Mixin-Compile-Extensions-Version".to_string(),
        "0.6.0".to_string(),
    );
    if let Some(mc) = dependency_version(project, "com.mojang", "minecraft") {
        attrs.insert("Fabric-Minecraft-Version".to_string(), mc);
    }
    attrs.insert(
        "Fabric-Tiny-Remapper-Version".to_string(),
        highest_cached_version("net.fabricmc", "tiny-remapper")
            .unwrap_or_else(|| "0.15.0".to_string()),
    );
    if let Some(loader) = dependency_version(project, "net.fabricmc", "fabric-loader") {
        attrs.insert("Fabric-Loader-Version".to_string(), loader);
    }
    attrs.insert(
        "Fabric-Mixin-Version".to_string(),
        highest_cached_version("net.fabricmc", "sponge-mixin")
            .unwrap_or_else(|| "0.17.5+mixin.0.8.7".to_string()),
    );
    attrs.insert("Fabric-Mixin-Group".to_string(), "net.fabricmc".to_string());
    attrs
}

/// Gson's HTML-safe escaping (used by Loom when writing fabric.mod.json):
/// `<`, `>`, `=`, `&`, `'` become unicode escapes.
fn gson_html_safe(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '=' => out.push_str("\\u003d"),
            '&' => out.push_str("\\u0026"),
            '\'' => out.push_str("\\u0027"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            other => out.push(other),
        }
    }
    out
}

/// Loom compacts fabric.mod.json while packaging the mod jar and appends the
/// embedded `include(...)` jars to its `jars` array.
fn loom_process_mod_json(bytes: &[u8], include_entries: &[String]) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return bytes.to_vec();
    };
    let Some(object) = value.as_object_mut() else {
        return bytes.to_vec();
    };
    if !include_entries.is_empty() {
        let jars = object
            .entry("jars".to_string())
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        if let Some(array) = jars.as_array_mut() {
            let existing: HashSet<String> = array
                .iter()
                .filter_map(|entry| entry.get("file").and_then(|v| v.as_str()))
                .map(|s| s.to_string())
                .collect();
            for path in include_entries {
                if existing.contains(path) {
                    continue;
                }
                let mut entry = serde_json::Map::new();
                entry.insert("file".to_string(), serde_json::Value::String(path.clone()));
                array.push(serde_json::Value::Object(entry));
            }
        }
    }
    let Ok(compact) = serde_json::to_string(&value) else {
        return bytes.to_vec();
    };
    gson_html_safe(&compact).into_bytes()
}

fn loom_generated_mod_id(group: &str, artifact: &str) -> String {
    let group = group.replace('.', "_").to_ascii_lowercase();
    let artifact = artifact.to_ascii_lowercase();
    if group.is_empty() {
        artifact
    } else {
        format!("{}_{}", group, artifact)
    }
}

/// Loom adds a generated fabric.mod.json to embedded library jars that do not
/// already provide one. Version remapping of embedded mod jars is intentionally
/// not performed (new Minecraft versions use a single official namespace).
fn loom_inject_generated_mod_json(
    raw: &[u8],
    group: &str,
    artifact: &str,
    version: &str,
) -> Result<Vec<u8>> {
    let mut archive = ZipArchive::new(std::io::Cursor::new(raw))
        .context("failed to read embedded jar archive")?;
    if archive.by_name("fabric.mod.json").is_ok() {
        // Already a Fabric mod jar: keep as-is (no mapping/remap step needed).
        return Ok(raw.to_vec());
    }
    let id = loom_generated_mod_id(group, artifact);
    let mod_json = format!(
        "{{\n  \"schemaVersion\": 1,\n  \"id\": \"{}\",\n  \"version\": \"{}\",\n  \"name\": \"{}\",\n  \"custom\": {{\n    \"fabric-loom:generated\": true\n  }}\n}}",
        id, version, artifact
    );
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let cursor = std::io::Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .with_context(|| format!("failed to read embedded jar entry {}", i))?;
        let name = entry.name().to_string();
        if entry.is_dir() {
            writer.add_directory(name.as_str(), options)?;
        } else {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            writer.start_file(name.as_str(), options)?;
            writer.write_all(&bytes)?;
        }
    }
    writer.start_file("fabric.mod.json", options)?;
    writer.write_all(mod_json.as_bytes())?;
    let cursor = writer.finish().context("failed to finish embedded jar")?;
    Ok(cursor.into_inner())
}

fn included_jar_filename(artifact: &str, version: &str, classifier: Option<&str>) -> String {
    match classifier {
        Some(c) if !c.is_empty() => format!("{}-{}-{}.jar", artifact, version, c),
        _ => format!("{}-{}.jar", artifact, version),
    }
}

fn jar_task(env: &TaskEnv) -> Result<TaskExecution> {
    let project = env.project;
    let jar_path = project.jar_path();
    let mut manifest_attrs = project.jar.manifest.clone();
    if project.plugins.contains("fabric-loom") {
        for (key, value) in loom_manifest_attributes(project) {
            manifest_attrs.entry(key).or_insert(value);
        }
    }
    let manifest = build_manifest(&manifest_attrs);

    let mut entries: Vec<(String, SourceContent)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (name, path) in collect_jar_entries(project) {
        insert_ordered(
            &mut entries,
            &mut index,
            name,
            SourceContent::File(path),
            false,
        );
    }
    // Fabric Loom's `include(...)` configuration embeds jars into
    // META-INF/jars inside the mod jar (jar-in-jar), adding a generated
    // fabric.mod.json to plain library jars that do not have one.
    let mut loom_include_entries: Vec<String> = Vec::new();
    if project.plugins.contains("fabric-loom") {
        let included_jars =
            env.cp
                .resolve_named_configuration(env.build, &project.path, "include")?;
        let include_coords: Vec<(String, String, String, Option<String>)> = project
            .dependencies
            .iter()
            .filter(|entry| entry.config == "include")
            .filter_map(|entry| match &entry.kind {
                crate::model::DepKind::Module(coord) => Some((
                    coord.module.group.clone(),
                    coord.module.name.clone(),
                    coord.version.clone().unwrap_or_default(),
                    coord.classifier.clone(),
                )),
                _ => None,
            })
            .collect();
        for included in included_jars {
            if !included.is_file() {
                continue;
            }
            let Some(file_name) = included.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let raw = fs::read(&included)
                .with_context(|| format!("failed to read included jar {}", included.display()))?;
            let coord = include_coords
                .iter()
                .find(|(_, artifact, version, classifier)| {
                    included_jar_filename(artifact, version, classifier.as_deref()) == file_name
                });
            let bytes = match coord {
                Some((group, artifact, version, _)) => {
                    loom_inject_generated_mod_json(&raw, group, artifact, version)
                        .unwrap_or_else(|_| raw.clone())
                }
                None => raw,
            };
            let entry = format!("META-INF/jars/{}", file_name);
            loom_include_entries.push(entry.clone());
            insert_ordered(
                &mut entries,
                &mut index,
                entry,
                SourceContent::Bytes(bytes),
                true,
            );
        }
    }
    // Extra files added with `jar { from('LICENSE') { rename { ... } } }`.
    let root_spec = CopySpec {
        includes: project.jar.includes.clone(),
        excludes: project.jar.excludes.clone(),
        ..Default::default()
    };
    for extra in &project.jar.extra_sources {
        let base = expand_source_entries(env, &extra.source)?;
        for entry in base {
            if let Some((rel, content)) = transform_entry(env, &root_spec, extra, entry)? {
                insert_ordered(
                    &mut entries,
                    &mut index,
                    rel,
                    content,
                    project.jar.duplicates_exclude,
                );
            }
        }
    }

    // Loom injects the `jars` list into fabric.mod.json when include(...) jars
    // are embedded. Without embedded jars, leave the processResources output
    // untouched so it matches a plain Gradle jar byte-for-byte.
    if project.plugins.contains("fabric-loom") && !loom_include_entries.is_empty() {
        if let Some(pos) = entries
            .iter()
            .position(|(name, _)| name == "fabric.mod.json")
        {
            let processed = match entries[pos].1.bytes() {
                Ok(bytes) => Some(loom_process_mod_json(&bytes, &loom_include_entries)),
                Err(_) => None,
            };
            if let Some(processed) = processed {
                entries[pos].1 = SourceContent::Bytes(processed);
            }
        }
    }

    let mut parts = vec![
        "jar-v2".to_string(),
        jar_path.to_string_lossy().to_string(),
        util::sha1_hex(&manifest),
    ];
    for (name, content) in &entries {
        parts.push(format!("{}:{}", name, content.fingerprint()?));
    }
    let fingerprint = hash_parts(&parts);

    if jar_path.is_file() && state_matches(project, "jar", &fingerprint) {
        return Ok(TaskExecution::new(TaskStatus::UpToDate));
    }

    write_zip_archive(&jar_path, &entries, Some(&manifest))?;
    save_state(project, "jar", &fingerprint)?;
    util::info(format!(
        "glasew: built {} in project {} ({} files)",
        jar_path.display(),
        project.path,
        entries.len()
    ));
    Ok(TaskExecution::new(TaskStatus::Executed))
}

fn sanitize_manifest_value(value: &str) -> String {
    value.replace(['\r', '\n'], " ")
}

fn split_utf8_bytes(s: &str, max_bytes: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < s.len() {
        let mut end = (start + max_bytes).min(s.len());
        while end > start && !s.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = (start + 1).min(s.len());
            while end < s.len() && !s.is_char_boundary(end) {
                end += 1;
            }
        }
        chunks.push(&s[start..end]);
        start = end;
    }
    if chunks.is_empty() {
        chunks.push("");
    }
    chunks
}

fn append_manifest_line(out: &mut Vec<u8>, name: &str, value: &str) {
    let line = format!("{}: {}", name, sanitize_manifest_value(value));
    let mut first = true;
    let mut rest = line.as_str();
    while !rest.is_empty() {
        // The 72-byte line limit includes CRLF. First line: 70 bytes of
        // payload. Continuation lines: one leading space + up to 69 bytes.
        let max_bytes = if first { 70 } else { 69 };
        let chunks = split_utf8_bytes(rest, max_bytes);
        let chunk = chunks[0];
        if !first {
            out.push(b' ');
        }
        out.extend_from_slice(chunk.as_bytes());
        out.extend_from_slice(b"\r\n");
        rest = &rest[chunk.len()..];
        first = false;
    }
    if line.is_empty() {
        out.extend_from_slice(b"\r\n");
    }
}

fn build_manifest(attrs: &BTreeMap<String, String>) -> Vec<u8> {
    let mut out = Vec::new();
    let version = attrs
        .get("Manifest-Version")
        .map(|s| s.as_str())
        .unwrap_or("1.0");
    append_manifest_line(&mut out, "Manifest-Version", version);
    // Fabric Loom writes its metadata attributes in this order; keep the same
    // order for closer jar parity.
    const LOOM_ORDER: &[&str] = &[
        "Fabric-Mapping-Namespace",
        "Fabric-Gradle-Version",
        "Fabric-Loom-Version",
        "Fabric-Mixin-Compile-Extensions-Version",
        "Fabric-Minecraft-Version",
        "Fabric-Tiny-Remapper-Version",
        "Fabric-Loader-Version",
        "Fabric-Mixin-Version",
        "Fabric-Mixin-Group",
    ];
    let mut written: HashSet<&str> = HashSet::new();
    written.insert("Manifest-Version");
    for key in LOOM_ORDER {
        if let Some(value) = attrs.get(*key) {
            append_manifest_line(&mut out, key, value);
            written.insert(*key);
        }
    }
    for (key, value) in attrs {
        if written.contains(key.as_str()) {
            continue;
        }
        append_manifest_line(&mut out, key, value);
    }
    // End with a blank line as required by the jar specification.
    out.extend_from_slice(b"\r\n");
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

fn glob_to_regex(pattern: &str) -> String {
    let mut out = String::from(".*");
    let mut chars = pattern.chars().peekable();
    // Gradle test filters usually omit the implicit leading wildcard when they
    // are fully qualified. Build an anchored regex that matches either the
    // exact name or the pattern as a suffix, matching `*` to any characters.
    out.clear();
    out.push('(');
    for ch in chars.by_ref() {
        match ch {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            c => {
                if ".+()^$|{}[]\\".contains(c) {
                    out.push('\\');
                }
                out.push(c);
            }
        }
    }
    out.push(')');
    // If the pattern has no wildcard and no package separator, allow any
    // package; otherwise match the fully qualified pattern.
    if !pattern.contains('*') && !pattern.contains('?') && !pattern.contains('.') {
        format!("(?:.*\\.)?{}", out)
    } else {
        out
    }
}

fn test_class_candidates(classes_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();
    util::collect_files(classes_dir, &mut files);
    let mut out = Vec::new();
    for file in files {
        if file.extension().and_then(|e| e.to_str()) != Some("class") {
            continue;
        }
        let Ok(rel) = file.strip_prefix(classes_dir) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let class_name = rel_str.trim_end_matches(".class").replace('/', ".");
        if class_name.ends_with("module-info") || class_name.ends_with("package-info") {
            continue;
        }
        out.push((class_name, file));
    }
    out.sort();
    out
}

fn select_junit4_classes(candidates: &[(String, PathBuf)], filters: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for (name, _) in candidates {
        if name.contains('$') {
            continue;
        }
        let simple = name.rsplit('.').next().unwrap_or(name);
        let by_name =
            simple.ends_with("Test") || simple.ends_with("Tests") || simple.ends_with("TestCase");
        let by_filter = !filters.is_empty()
            && filters
                .iter()
                .any(|f| util::glob_match(f, &name.replace('.', "/")) || util::glob_match(f, name));
        if by_name || by_filter {
            out.push(name.clone());
        }
    }
    out
}

fn junit_platform_version(modules: &BTreeMap<ModuleId, String>) -> String {
    for (module, version) in modules {
        if module.group == "org.junit.platform" && module.name == "junit-platform-engine" {
            return version.clone();
        }
    }
    for (module, version) in modules {
        if module.group == "org.junit.platform"
            && module.name == "junit-platform-console-standalone"
        {
            return version.clone();
        }
    }
    for (module, version) in modules {
        if module.group == "org.junit.jupiter"
            && (module.name == "junit-jupiter-engine" || module.name == "junit-jupiter-api")
        {
            // JUnit 5.x pairs with platform 1.x, JUnit 6.x with platform 6.x.
            if let Some(major) = version
                .split('.')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
            {
                if major == 5 {
                    let rest = version.strip_prefix("5.").unwrap_or(version);
                    return format!("1.{}", rest);
                }
                return version.clone();
            }
        }
    }
    "1.11.4".to_string()
}

fn console_supports_execute(version: &str) -> bool {
    let mut parts = version.split('.');
    let major = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    major >= 2 || (major == 1 && minor >= 10)
}

fn concise_test_output(output: &str, framework: &str) -> String {
    if framework == "junit-platform" {
        let mut lines = output.lines();
        while let Some(line) = lines.next() {
            if line.contains("Test run finished after") {
                let mut out = String::new();
                out.push_str(line);
                out.push('\n');
                for line in lines {
                    if line.trim_start().starts_with('[') {
                        out.push_str(line);
                        out.push('\n');
                    } else {
                        break;
                    }
                }
                return out;
            }
        }
        String::new()
    } else {
        let kept: Vec<&str> = output
            .lines()
            .map(str::trim)
            .filter(|line| {
                line.starts_with("Time:")
                    || line.starts_with("OK (")
                    || line.starts_with("Tests run:")
                    || line.starts_with("FAILURES")
            })
            .collect();
        if kept.is_empty() {
            String::new()
        } else {
            format!("{}\n", kept.join("\n"))
        }
    }
}

fn test_task(env: &TaskEnv) -> Result<TaskExecution> {
    let project = env.project;
    let test_classes_dir = project.classes_dir(true);
    let candidates = if test_classes_dir.is_dir() {
        test_class_candidates(&test_classes_dir)
    } else {
        Vec::new()
    };
    if candidates.is_empty() {
        return Ok(TaskExecution::new(TaskStatus::NoSource));
    }

    let cp = env
        .cp
        .resolve(env.build, &project.path, CpKind::TestRuntime)?;
    let test_resources_dir = project.resources_output_dir(true);
    let main_resources_dir = project.resources_output_dir(false);
    let main_classes_dir = project.classes_dir(false);

    let framework = match project.test.framework {
        crate::model::TestFramework::JUnitPlatform => "junit-platform",
        crate::model::TestFramework::JUnit4 => "junit4",
        crate::model::TestFramework::Auto => {
            let has_jupiter = cp
                .modules
                .keys()
                .any(|m| m.group == "org.junit.jupiter" || m.group == "org.junit.platform");
            let has_junit4 = cp
                .modules
                .keys()
                .any(|m| m.group == "junit" && m.name == "junit");
            if has_jupiter {
                "junit-platform"
            } else if has_junit4 {
                "junit4"
            } else {
                "junit-platform"
            }
        }
    };

    let console_version = if framework == "junit-platform" {
        junit_platform_version(&cp.modules)
    } else {
        String::new()
    };
    let runtime = jdk_for_runtime(project.java.toolchain).with_context(|| {
        format!(
            "failed to select a runtime JDK for project {}",
            project.path
        )
    })?;

    // Effective filters: build-script filters plus CLI `--tests` patterns.
    let filters: Vec<String> = {
        let mut all = project.test.filters.clone();
        all.extend(env.opts.tests.clone());
        all
    };

    // Fingerprint before launching the test JVM.
    let mut parts = vec![
        "test-v2".to_string(),
        framework.to_string(),
        console_version.clone(),
        runtime.version.to_string(),
        runtime.version_output.clone(),
        project.test.jvm_args.join("\u{1f}"),
        project
            .test
            .system_props
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("\u{1f}"),
        project
            .test
            .env
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("\u{1f}"),
        filters.join("\u{1f}"),
    ];
    parts.push(format!(
        "testclasses:{}",
        util::fingerprint_path(&test_classes_dir)
    ));
    parts.push(format!(
        "testresources:{}",
        util::fingerprint_path(&test_resources_dir)
    ));
    for entry in &cp.entries {
        parts.push(format!(
            "cp:{}:{}",
            entry.display(),
            util::fingerprint_path(entry)
        ));
    }
    let fingerprint = hash_parts(&parts);
    if state_matches(project, "test", &fingerprint) {
        return Ok(TaskExecution::new(TaskStatus::UpToDate));
    }

    let mut classpath: Vec<PathBuf> = Vec::new();
    for p in [
        &test_classes_dir,
        &test_resources_dir,
        &main_classes_dir,
        &main_resources_dir,
    ] {
        if p.exists() && !classpath.contains(p) {
            classpath.push(p.clone());
        }
    }
    for entry in &cp.entries {
        if !classpath.contains(entry) {
            classpath.push(entry.clone());
        }
    }

    let mut command = Command::new(&runtime.java);
    command.current_dir(&project.dir);
    for arg in &project.test.jvm_args {
        command.arg(arg);
    }
    for (key, value) in &project.test.system_props {
        command.arg(format!("-D{}={}", key, value));
    }
    for (key, value) in &project.test.env {
        command.env(key, value);
    }
    if project.plugins.contains("fabric-loom") {
        if let Some(mappings) = find_loom_mappings_tiny(project) {
            command.arg(format!("-Dfabric.mappingPath={}", mappings.display()));
        }
    }

    if framework == "junit-platform" {
        let console_module =
            ModuleId::new("org.junit.platform", "junit-platform-console-standalone");
        let mut repos = project.repositories.clone();
        let central = crate::model::Repository::remote("https://repo.maven.apache.org/maven2/");
        if !repos.iter().any(|r| r.url == central.url) {
            repos.push(central);
        }
        let fetcher = Fetcher::new(
            env.cp.cache_dir.clone(),
            repos,
            env.cp.offline,
            env.cp.refresh,
            env.cp.workers,
        );
        let console_jar = fetcher
            .get_artifact(&console_module, &console_version, None, Some("jar"))
            .with_context(|| {
                format!(
                    "failed to obtain JUnit Platform Console Standalone {} to run tests in project {}",
                    console_version, project.path
                )
            })?;
        // The console standalone jar already bundles the JUnit Platform,
        // Jupiter engine and API. Leaving separate JUnit jars on the
        // classpath can cause duplicate class identities (especially under
        // Fabric Loader's Knot class loader), making discovery find 0 tests.
        let is_junit_jar = |path: &Path| -> bool {
            let text = path.to_string_lossy().replace('\\', "/");
            text.contains("/org/junit/")
                || text.contains("/org/opentest4j/")
                || text.contains("/org/apiguardian/")
        };
        classpath.retain(|path| *path == console_jar || !is_junit_jar(path));
        if !classpath.contains(&console_jar) {
            classpath.push(console_jar);
        }
        if runtime.version >= 27 {
            // JDK 27 warns when the console's shaded picocli mutates a final
            // field; this opt-in keeps test output clean.
            command.arg("--enable-final-field-mutation=ALL-UNNAMED");
        }
        command.arg("-cp");
        command.arg(join_paths(&classpath));
        command.arg("org.junit.platform.console.ConsoleLauncher");
        if console_supports_execute(&console_version) {
            command.arg("execute");
        }
        command.arg(format!(
            "--scan-class-path={}",
            test_classes_dir.to_string_lossy()
        ));
        command.arg(if env.opts.info {
            "--details=tree"
        } else {
            "--details=summary"
        });
        command.arg("--disable-banner");
        command.arg("--disable-ansi-colors");
        for filter in &filters {
            command.arg(format!("--include-classname={}", glob_to_regex(filter)));
        }
    } else {
        let selected = select_junit4_classes(&candidates, &filters);
        if selected.is_empty() {
            save_state(project, "test", &fingerprint)?;
            return Ok(TaskExecution::with_output(
                TaskStatus::Executed,
                "No JUnit 4 test classes matched.\n".to_string(),
            ));
        }
        command.arg("-cp");
        command.arg(join_paths(&classpath));
        command.arg("org.junit.runner.JUnitCore");
        for class_name in selected {
            command.arg(class_name);
        }
    }

    util::info(format!(
        "glasew: running tests in project {} with {} ({} framework)",
        project.path,
        runtime.java.display(),
        framework
    ));

    let output = command.output().with_context(|| {
        format!(
            "failed to start test JVM at {} for project {}",
            runtime.java.display(),
            project.path
        )
    })?;
    let combined = combine_output(&output.stdout, &output.stderr);
    if !output.status.success() {
        bail!(
            "Execution failed for task 'test' in project {}.\n> Tests failed{}\n{}",
            project.path,
            output
                .status
                .code()
                .map(|c| format!(" (exit code {})", c))
                .unwrap_or_default(),
            combined.trim_end()
        );
    }
    save_state(project, "test", &fingerprint)?;
    // Keep normal builds concise: test stdout/stderr is hidden on success
    // (matching Gradle) and shown for failures or with `--info`.
    let displayed = if env.opts.info {
        combined
    } else {
        concise_test_output(&combined, framework)
    };
    Ok(TaskExecution::with_output(TaskStatus::Executed, displayed))
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

fn run_task(env: &TaskEnv) -> Result<TaskExecution> {
    let project = env.project;
    let Some(main_class) = project.application.main_class.clone() else {
        bail!(
            "No main class configured for project {}.\nAdd `application {{ mainClass = 'com.example.Main' }}` to the build script.",
            project.path
        );
    };
    let cp = env
        .cp
        .resolve(env.build, &project.path, CpKind::MainRuntime)?;
    let runtime = jdk_for_runtime(project.java.toolchain).with_context(|| {
        format!(
            "failed to select a runtime JDK for project {}",
            project.path
        )
    })?;

    let mut classpath: Vec<PathBuf> = Vec::new();
    for p in [
        project.classes_dir(false),
        project.resources_output_dir(false),
    ] {
        if !classpath.contains(&p) {
            classpath.push(p);
        }
    }
    for entry in &cp.entries {
        if !classpath.contains(entry) {
            classpath.push(entry.clone());
        }
    }

    let mut command = Command::new(&runtime.java);
    command.current_dir(&project.dir);
    for arg in &project.application.default_jvm_args {
        command.arg(arg);
    }
    command.arg("-cp");
    command.arg(join_paths(&classpath));
    command.arg(&main_class);
    if let Some(args) = &env.opts.args {
        for arg in util::split_args(args) {
            command.arg(arg);
        }
    }

    util::info(format!(
        "glasew: running {} with {} in {}",
        main_class,
        runtime.java.display(),
        project.dir.display()
    ));

    let status = command.status().with_context(|| {
        format!(
            "failed to start application JVM at {}",
            runtime.java.display()
        )
    })?;
    if !status.success() {
        bail!(
            "Execution failed for task 'run' in project {}: process '{}' finished with non-zero exit value {}",
            project.path,
            main_class,
            status.code().unwrap_or(-1)
        );
    }
    Ok(TaskExecution::new(TaskStatus::Executed))
}

// ---------------------------------------------------------------------------
// Fabric Loom run tasks (runClient / runServer / custom loom runs)
// ---------------------------------------------------------------------------

fn loom_rule_matches(rule: &serde_json::Value) -> bool {
    if let Some(os) = rule.get("os") {
        let expected_name = if cfg!(target_os = "linux") {
            "linux"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else {
            "osx"
        };
        if let Some(name) = os.get("name").and_then(|v| v.as_str()) {
            if name != expected_name {
                return false;
            }
        }
        if let Some(arch) = os.get("arch").and_then(|v| v.as_str()) {
            let actual = if cfg!(target_arch = "x86") {
                "x86"
            } else if cfg!(target_arch = "x86_64") {
                "x86_64"
            } else if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "unknown"
            };
            // Mojang's "x86" rule targets 32-bit x86 only.
            if arch != actual {
                return false;
            }
        }
    }
    if let Some(features) = rule.get("features") {
        // Optional launch features (demo user, custom resolution, quick play)
        // are not enabled by default.
        if features.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
            return false;
        }
    }
    true
}

fn loom_entry_values(entry: &serde_json::Value) -> Vec<String> {
    let value = if let Some(value) = entry.get("value") {
        let rules = entry.get("rules").and_then(|v| v.as_array());
        if let Some(rules) = rules {
            let mut allowed = false;
            for rule in rules {
                if loom_rule_matches(rule) {
                    allowed = rule.get("action").and_then(|v| v.as_str()) == Some("allow");
                }
            }
            if !allowed {
                return Vec::new();
            }
        }
        value
    } else if entry.is_string() || entry.is_array() {
        entry
    } else {
        return Vec::new();
    };
    match value {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

fn loom_replace_placeholders(input: &str, placeholders: &BTreeMap<String, String>) -> String {
    let mut out = input.to_string();
    for (key, value) in placeholders {
        out = out.replace(&format!("${{{}}}", key), value);
    }
    out
}

fn loom_evaluate_args(
    entries: Option<&serde_json::Value>,
    placeholders: &BTreeMap<String, String>,
    skip_classpath: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    let Some(array) = entries.and_then(|v| v.as_array()) else {
        return out;
    };
    for entry in array {
        let values = loom_entry_values(entry);
        if skip_classpath {
            let mut i = 0usize;
            while i < values.len() {
                if values[i] == "-cp" || values[i] == "-classpath" {
                    i += 2;
                    continue;
                }
                if values[i].contains("${classpath}") {
                    i += 1;
                    continue;
                }
                out.push(loom_replace_placeholders(&values[i], placeholders));
                i += 1;
            }
        } else {
            for value in values {
                out.push(loom_replace_placeholders(&value, placeholders));
            }
        }
    }
    out
}

fn extract_native_jars(jars: &[PathBuf], natives_root: &Path) -> Result<()> {
    let java_dir = natives_root.join("java");
    for dir in [
        java_dir.clone(),
        natives_root.join("jna"),
        natives_root.join("lwjgl"),
        natives_root.join("netty"),
    ] {
        fs::create_dir_all(&dir)?;
    }
    for jar in jars {
        let file = fs::File::open(jar)
            .with_context(|| format!("failed to open native jar {}", jar.display()))?;
        let mut archive = ZipArchive::new(file)
            .with_context(|| format!("failed to read native jar {}", jar.display()))?;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().to_string();
            if name.starts_with("META-INF/") || name.ends_with(".class") {
                continue;
            }
            let Some(base) = name.rsplit('/').next() else {
                continue;
            };
            if base.is_empty() || base.starts_with('.') {
                continue;
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            fs::write(java_dir.join(base), &bytes)
                .with_context(|| format!("failed to extract native library {}", base))?;
        }
    }
    Ok(())
}

fn loom_run_task(env: &TaskEnv, task_name: &str) -> Result<TaskExecution> {
    let project = env.project;
    let Some(config) = project.loom_runs.get(task_name) else {
        bail!(
            "Loom run task '{}' not found in project {}",
            task_name,
            project.path
        );
    };
    let is_client = !matches!(config.kind, crate::model::LoomRunKind::Server);
    let runtime = crate::loom::ensure_runtime(
        project,
        env.opts.offline,
        env.opts.refresh,
        env.opts.workers,
    )
    .with_context(|| {
        format!(
            "failed to prepare Fabric Loom runtime for task '{}'",
            task_name
        )
    })?;

    let cp = env
        .cp
        .resolve(env.build, &project.path, CpKind::MainRuntime)?;
    let runtime_java = jdk_for_runtime(project.java.toolchain).with_context(|| {
        format!(
            "failed to select a runtime JDK for Loom task '{}'",
            task_name
        )
    })?;

    let run_dir = {
        let raw = config.run_dir.clone().unwrap_or_else(|| {
            if is_client {
                "runs/client".to_string()
            } else {
                "runs/server".to_string()
            }
        });
        let path = Path::new(&raw);
        let dir = if path.is_absolute() {
            path.to_path_buf()
        } else {
            project.dir.join(path)
        };
        fs::create_dir_all(&dir)?;
        dir
    };

    // Native libraries for the current OS.
    let native_jars = crate::loom::ensure_native_jars(project, env.opts.offline, env.opts.workers)?;
    let natives_root = run_dir.join("natives");
    extract_native_jars(&native_jars, &natives_root)?;

    // Minecraft assets (index + objects) are required by the client; the
    // server does not need them.
    let (assets_dir, asset_index) = if is_client {
        crate::loom::ensure_assets(project, &runtime, true, env.opts.offline)?
    } else {
        (runtime.assets_dir.clone(), runtime.asset_index.clone())
    };

    let classes_dir = project.classes_dir(false);
    let resources_dir = project.resources_output_dir(false);

    let mut classpath: Vec<PathBuf> = Vec::new();
    for path in [&classes_dir, &resources_dir] {
        if !classpath.contains(path) {
            classpath.push(path.clone());
        }
    }
    for entry in &cp.entries {
        if !classpath.contains(entry) {
            classpath.push(entry.clone());
        }
    }
    for jar in &native_jars {
        if !classpath.contains(jar) {
            classpath.push(jar.clone());
        }
    }

    let metadata_text = fs::read_to_string(&runtime.version_json).with_context(|| {
        format!(
            "failed to read Minecraft metadata {}",
            runtime.version_json.display()
        )
    })?;
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_text).context("invalid Mojang version JSON")?;

    let mut placeholders: BTreeMap<String, String> = BTreeMap::new();
    placeholders.insert(
        "natives_directory".to_string(),
        natives_root.to_string_lossy().to_string(),
    );
    placeholders.insert("launcher_name".to_string(), "glasew".to_string());
    placeholders.insert(
        "launcher_version".to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
    );
    placeholders.insert("classpath".to_string(), join_paths(&classpath));
    placeholders.insert("auth_player_name".to_string(), "Player".to_string());
    placeholders.insert(
        "version_name".to_string(),
        format!(
            "fabric-loader-{}-{}",
            runtime.loader_version, runtime.mc_version
        ),
    );
    placeholders.insert(
        "game_directory".to_string(),
        run_dir.to_string_lossy().to_string(),
    );
    placeholders.insert(
        "assets_root".to_string(),
        assets_dir.to_string_lossy().to_string(),
    );
    placeholders.insert("assets_index_name".to_string(), asset_index);
    placeholders.insert(
        "auth_uuid".to_string(),
        "00000000000000000000000000000000".to_string(),
    );
    placeholders.insert("auth_access_token".to_string(), "0".to_string());
    placeholders.insert("clientid".to_string(), "0".to_string());
    placeholders.insert("auth_xuid".to_string(), "0".to_string());
    placeholders.insert("user_type".to_string(), "legacy".to_string());
    placeholders.insert("version_type".to_string(), "release".to_string());

    let mut command = Command::new(&runtime_java.java);
    command.current_dir(&run_dir);

    // JVM arguments from the Mojang version JSON (natives paths, module
    // opens, etc.), skipping its classpath entries because glasew supplies
    // the complete runtime classpath itself.
    for arg in loom_evaluate_args(metadata.pointer("/arguments/jvm"), &placeholders, true) {
        command.arg(arg);
    }
    for arg in &config.vm_args {
        command.arg(arg);
    }
    // Fabric Loader development launch properties (mirrors Loom's launch.cfg).
    command.arg("-Dfabric.development=true");
    command.arg(format!(
        "-Dfabric.classPathGroups={}",
        join_paths(&[classes_dir.clone(), resources_dir.clone()])
    ));
    command.arg("-Dfabric.defaultModDistributionNamespace=official");
    command.arg("-Dfabric.defaultMixinRemapType=static");
    command.arg("-Dfabric.log.disableAnsi=true");
    command.arg("-Dlog4j2.formatMsgNoLookups=true");
    for (key, value) in &config.env {
        command.env(key, value);
    }
    command.arg("-cp");
    command.arg(join_paths(&classpath));

    let main_class = config.main_class.clone().unwrap_or_else(|| {
        if is_client {
            "net.fabricmc.loader.launch.knot.KnotClient".to_string()
        } else {
            "net.fabricmc.loader.launch.knot.KnotServer".to_string()
        }
    });
    command.arg(&main_class);

    let cli_args: Vec<String> = env
        .opts
        .args
        .as_deref()
        .map(util::split_args)
        .unwrap_or_default();
    if is_client {
        for arg in loom_evaluate_args(metadata.pointer("/arguments/game"), &placeholders, false) {
            command.arg(arg);
        }
        for arg in &config.program_args {
            command.arg(arg);
        }
        for arg in &cli_args {
            command.arg(arg);
        }
    } else {
        // Headless server console by default; extra program args are appended.
        command.arg("nogui");
        for arg in &config.program_args {
            command.arg(arg);
        }
        for arg in &cli_args {
            command.arg(arg);
        }
    }

    util::info(format!(
        "glasew: running Loom task {} ({}) with {} in {}",
        task_name,
        main_class,
        runtime_java.java.display(),
        run_dir.display()
    ));

    let status = command.status().with_context(|| {
        format!(
            "failed to start Loom task '{}' with {}",
            task_name,
            runtime_java.java.display()
        )
    })?;
    if !status.success() {
        bail!(
            "Execution failed for task '{}': process '{}' finished with non-zero exit value {}",
            task_name,
            main_class,
            status.code().unwrap_or(-1)
        );
    }
    Ok(TaskExecution::new(TaskStatus::Executed))
}

fn find_loom_sources_jar(project: &Project, mc_version: &str) -> Option<PathBuf> {
    let maven_root = project
        .dir
        .join(".gradle/loom-cache/minecraftMaven/net/minecraft");
    let entries = fs::read_dir(&maven_root).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let artifact_dir = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("minecraft-merged-") {
            continue;
        }
        let version_dir = artifact_dir.join(mc_version);
        let Ok(files) = fs::read_dir(&version_dir) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let file_name = file.file_name().to_string_lossy().to_string();
            if !file_name.ends_with("-sources.jar") {
                continue;
            }
            let modified = file
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

fn loom_download_assets_task(env: &TaskEnv) -> Result<TaskExecution> {
    let project = env.project;
    let runtime = crate::loom::ensure_runtime(
        project,
        env.opts.offline,
        env.opts.refresh,
        env.opts.workers,
    )?;
    let (assets_dir, index) =
        crate::loom::ensure_assets(project, &runtime, true, env.opts.offline)?;
    util::info(format!(
        "glasew: Minecraft assets ready in {} (asset index {})",
        assets_dir.display(),
        index
    ));
    Ok(TaskExecution::new(TaskStatus::Executed))
}

fn loom_gen_sources_task(env: &TaskEnv) -> Result<TaskExecution> {
    let project = env.project;
    let runtime = crate::loom::ensure_runtime(
        project,
        env.opts.offline,
        env.opts.refresh,
        env.opts.workers,
    )?;
    let dest = project
        .build_dir()
        .join("loom-cache")
        .join(format!("minecraft-{}-sources.jar", runtime.mc_version));
    let vineflower = crate::loom::ensure_vineflower(env.opts.offline)?;
    let fingerprint = hash_parts(&[
        "genSources-v1".to_string(),
        runtime.mc_version.clone(),
        util::fingerprint_path(&runtime.minecraft_jar),
        util::fingerprint_path(&vineflower),
    ]);
    if dest.is_file() && state_matches(project, "genSources", &fingerprint) {
        return Ok(TaskExecution::new(TaskStatus::UpToDate));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Some(cached) = find_loom_sources_jar(project, &runtime.mc_version) {
        fs::copy(&cached, &dest).with_context(|| {
            format!(
                "failed to copy cached Minecraft sources {} to {}",
                cached.display(),
                dest.display()
            )
        })?;
        save_state(project, "genSources", &fingerprint)?;
        util::info(format!(
            "glasew: genSources reused cached Minecraft sources -> {}",
            dest.display()
        ));
        return Ok(TaskExecution::new(TaskStatus::Executed));
    }
    let tmp = {
        let base = util::temp_sibling(&dest);
        PathBuf::from(format!("{}.jar", base.display()))
    };
    let jdk = jdk_for_runtime(project.java.toolchain)?;
    util::info(format!(
        "glasew: genSources: decompiling Minecraft {} with Vineflower (this may take a few minutes)",
        runtime.mc_version
    ));
    let output = Command::new(&jdk.java)
        .arg("-Xmx2G")
        .arg("-jar")
        .arg(&vineflower)
        .arg("-dgs=1")
        .arg("-hdc=0")
        .arg("-fr=0")
        .arg("-log=WARN")
        .arg(&runtime.minecraft_jar)
        .arg(&tmp)
        .output()
        .with_context(|| format!("failed to start Vineflower with {}", jdk.java.display()))?;
    if !output.status.success() {
        let _ = fs::remove_file(&tmp);
        let combined = combine_output(&output.stdout, &output.stderr);
        bail!(
            "Vineflower decompilation failed (exit code {})\n{}",
            output.status.code().unwrap_or(-1),
            combined.trim_end()
        );
    }
    if !tmp.is_file() {
        bail!(
            "Vineflower did not produce an output sources jar at {}",
            tmp.display()
        );
    }
    fs::rename(&tmp, &dest).with_context(|| format!("failed to write {}", dest.display()))?;
    save_state(project, "genSources", &fingerprint)?;
    util::info(format!(
        "glasew: genSources built Minecraft sources -> {}",
        dest.display()
    ));
    Ok(TaskExecution::new(TaskStatus::Executed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concise_junit_summary_output() {
        let noisy = "STDOUT-LOG hi\n\nTest run finished after 83 ms\n[         4 containers found      ]\n[         1 tests successful      ]\n[         0 tests failed          ]\n\nSTDERR-LOG err\n";
        let summary = concise_test_output(noisy, "junit-platform");
        assert!(summary.contains("Test run finished after 83 ms"));
        assert!(summary.contains("[         1 tests successful      ]"));
        assert!(!summary.contains("STDOUT-LOG"));
        assert!(!summary.contains("STDERR-LOG"));

        let junit4 = "noisy log\nOK (2 tests)\nTime: 0.01\n";
        let summary = concise_test_output(junit4, "junit4");
        assert!(summary.contains("OK (2 tests)"));
        assert!(summary.contains("Time: 0.01"));
        assert!(!summary.contains("noisy log"));
    }

    #[test]
    fn manifest_wrapping() {
        let mut attrs = BTreeMap::new();
        attrs.insert("Main-Class".to_string(), "com.example.Main".to_string());
        attrs.insert("Long".to_string(), "a".repeat(150));
        let bytes = build_manifest(&attrs);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("Manifest-Version: 1.0\r\n"));
        assert!(text.contains("Main-Class: com.example.Main\r\n"));
        for line in text.trim_end().split("\r\n") {
            assert!(
                line.len() <= 72,
                "manifest line too long: {} bytes",
                line.len()
            );
        }
        assert!(text.contains("\r\n "));
    }

    #[test]
    fn loom_manifest_and_json_processing() {
        let mut attrs = BTreeMap::new();
        attrs.insert("Main-Class".to_string(), "demo.Main".to_string());
        attrs.insert("Fabric-Mixin-Group".to_string(), "net.fabricmc".to_string());
        attrs.insert(
            "Fabric-Mapping-Namespace".to_string(),
            "official".to_string(),
        );
        let manifest = String::from_utf8(build_manifest(&attrs)).unwrap();
        let loom_pos = manifest.find("Fabric-Mapping-Namespace").unwrap();
        let main_pos = manifest.find("Main-Class").unwrap();
        assert!(
            loom_pos < main_pos,
            "Loom attributes should be written first"
        );

        let source = br#"{
  "schemaVersion": 1,
  "id": "demo",
  "depends": {"fabricloader": ">=0.20.1"}
}
"#;
        let processed = loom_process_mod_json(source, &["META-INF/jars/lib-1.0.jar".to_string()]);
        let text = String::from_utf8(processed).unwrap();
        assert_eq!(
            text,
            r#"{"schemaVersion":1,"id":"demo","depends":{"fabricloader":"\u003e\u003d0.20.1"},"jars":[{"file":"META-INF/jars/lib-1.0.jar"}]}"#
        );
        // Existing fabric.mod.json is not duplicated when processing again.
        let again =
            loom_process_mod_json(text.as_bytes(), &["META-INF/jars/lib-1.0.jar".to_string()]);
        assert_eq!(String::from_utf8(again).unwrap(), text);
    }

    #[test]
    fn loom_injects_generated_mod_json_into_library_jar() {
        let cursor = std::io::Cursor::new(Vec::new());
        let mut writer = ZipWriter::new(cursor);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        writer.start_file("com/example/Lib.class", options).unwrap();
        writer.write_all(b"fake-class").unwrap();
        let raw = writer.finish().unwrap().into_inner();
        let processed =
            loom_inject_generated_mod_json(&raw, "com.github.example", "Lib-1.0", "2.3.4").unwrap();
        let mut archive = ZipArchive::new(std::io::Cursor::new(processed.clone())).unwrap();
        assert!(archive.by_name("com/example/Lib.class").is_ok());
        let mut mod_json = String::new();
        archive
            .by_name("fabric.mod.json")
            .unwrap()
            .read_to_string(&mut mod_json)
            .unwrap();
        assert!(mod_json.contains(r#""id": "com_github_example_lib-1.0""#));
        assert!(mod_json.contains(r#""version": "2.3.4""#));
        assert!(mod_json.contains(r#""name": "Lib-1.0""#));
        assert!(mod_json.contains(r#""fabric-loom:generated": true"#));
        assert!(!mod_json.ends_with('\n'));
        // A jar that already has fabric.mod.json is left byte-for-byte unchanged.
        let again =
            loom_inject_generated_mod_json(&processed, "com.github.example", "Lib-1.0", "2.3.4")
                .unwrap();
        assert_eq!(again, processed);
    }

    #[test]
    fn loom_run_args_rules_and_placeholders() {
        let json: serde_json::Value = serde_json::from_str(
            r#"[
                "-cp", "${classpath}",
                "-Djava.library.path=${natives_directory}/java",
                {"rules": [{"action": "allow", "os": {"name": "linux"}}, {"action": "allow", "os": {"name": "osx"}}, {"action": "allow", "os": {"name": "windows"}}], "value": ["-Xss1M"]},
                {"rules": [{"action": "allow", "features": {"is_demo_user": true}}], "value": "--demo"},
                "--username", "${auth_player_name}"
            ]"#,
        )
        .unwrap();
        let mut placeholders = BTreeMap::new();
        placeholders.insert("natives_directory".to_string(), "/natives".to_string());
        placeholders.insert("auth_player_name".to_string(), "Player".to_string());
        placeholders.insert("classpath".to_string(), "CLASSPATH".to_string());
        let args = loom_evaluate_args(Some(&json), &placeholders, true);
        assert_eq!(
            args,
            vec![
                "-Djava.library.path=/natives/java",
                "-Xss1M",
                "--username",
                "Player"
            ]
        );
    }

    #[test]
    fn placeholder_expansion() {
        let mut props = BTreeMap::new();
        props.insert("version".to_string(), "1.2.3".to_string());
        props.insert("mod_id".to_string(), "demo".to_string());
        let text = r#"{"id":"${mod_id}","version":"${version}","unknown":"${missing}"}"#;
        assert_eq!(
            expand_placeholders(text, &props),
            r#"{"id":"demo","version":"1.2.3","unknown":"${missing}"}"#
        );
    }

    #[test]
    fn copy_path_ops_and_renames() {
        assert_eq!(
            apply_path_op(
                "jni/arm64-v8a/lib.so",
                &PathOp::ReplaceFirst {
                    pattern: "^jni/".into(),
                    replacement: "native/android/".into(),
                }
            ),
            "native/android/arm64-v8a/lib.so"
        );
        assert_eq!(
            apply_path_op(
                "a/b/c.txt",
                &PathOp::Replace {
                    from: "b".into(),
                    to: "B".into(),
                }
            ),
            "a/B/c.txt"
        );
        assert_eq!(
            apply_rename("LICENSE", &RenameSpec::Constant("LICENSE-crythst".into())),
            "LICENSE-crythst"
        );
        assert_eq!(
            apply_rename(
                "docs/LICENSE",
                &RenameSpec::Constant("LICENSE-crythst".into())
            ),
            "docs/LICENSE-crythst"
        );
        assert!(matches_patterns(
            "native/linux/x86_64/lib.so",
            &["native/**".into()],
            &[]
        ));
        assert!(!matches_patterns(
            "assets/x/test/a.png",
            &[],
            &["assets/*/test/**".into()]
        ));
    }

    #[test]
    fn test_filter_regex() {
        assert_eq!(glob_to_regex("*Test"), "(.*Test)");
        assert_eq!(
            glob_to_regex("com.example.FooTest"),
            "(com\\.example\\.FooTest)"
        );
    }
}
