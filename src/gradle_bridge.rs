//! Optional bridge to execute Gradle plugin tasks (ShadowJar, ProGuardTask)
//! through the local Gradle distribution and plugin jars.

use crate::classpath::CpKind;
use crate::eval::parse_module_notation;
use crate::jdk::{self, Jdk};
use crate::maven::cache::Fetcher;
use crate::maven::resolver::{ResolveRequest, ResolveRoot, Resolver, Usage};
use crate::model::{CustomTask, Project, Repository};
use crate::tasks::{TaskEnv, TaskExecution, TaskStatus};
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const HOST_SOURCE: &str = include_str!("gradle_helper/GlasewGradleHost.java");
const BRIDGE_SOURCE: &str = include_str!("gradle_helper/GlasewGradleBridge.java");
const HELPER_VERSION: u32 = 1;

fn gradle_host_jdk() -> Result<Jdk> {
    for major in [21u32, 17, 25] {
        if let Some(jdk) = jdk::find_installed_jdk(major) {
            return Ok(jdk);
        }
    }
    jdk::active_jdk()
}

fn gradle_lib_jars(gradle_home: &Path) -> Vec<PathBuf> {
    let mut jars = Vec::new();
    for dir in [
        gradle_home.join("lib"),
        gradle_home.join("lib").join("plugins"),
    ] {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jar") {
                jars.push(path);
            }
        }
    }
    jars.sort();
    jars
}

fn find_extracted_gradle(dir: &Path, version: Option<&str>, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let matches_version = |name: &str| match version {
        Some(v) => name == format!("gradle-{}", v),
        None => name.starts_with("gradle-") && !name.ends_with(".zip"),
    };
    if dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(matches_version)
        .unwrap_or(false)
        && dir.join("lib").is_dir()
    {
        return Some(dir.to_path_buf());
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return None;
    };
    let mut candidates: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    candidates.sort();
    for child in candidates {
        if child.is_dir() {
            if let Some(found) = find_extracted_gradle(&child, version, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

fn wrapper_gradle_version(project: &Project) -> Option<String> {
    let path = project.dir.join("gradle/wrapper/gradle-wrapper.properties");
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let Some(url) = line.strip_prefix("distributionUrl=") else {
            continue;
        };
        let Some(idx) = url.find("gradle-") else {
            continue;
        };
        let rest = &url[idx + "gradle-".len()..];
        let version: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        if !version.is_empty() {
            return Some(version);
        }
    }
    None
}

fn find_gradle_home(project: &Project) -> Result<PathBuf> {
    if let Ok(value) = std::env::var("GLASEW_GRADLE_HOME") {
        let path = PathBuf::from(value);
        if path.join("lib").is_dir() {
            return Ok(path);
        }
    }
    let dists = util::gradle_user_home().join("wrapper/dists");
    if let Some(version) = wrapper_gradle_version(project) {
        if let Some(found) = find_extracted_gradle(&dists, Some(&version), 4) {
            return Ok(found);
        }
    }
    // Fall back to any extracted Gradle distribution in the wrapper cache.
    let mut candidates = Vec::new();
    if let Ok(entries) = fs::read_dir(&dists) {
        for entry in entries.flatten() {
            if let Some(found) = find_extracted_gradle(&entry.path(), None, 4) {
                candidates.push(found);
            }
        }
    }
    candidates.sort();
    if let Some(found) = candidates.pop() {
        return Ok(found);
    }
    if let Ok(home) = std::env::var("GRADLE_HOME") {
        let path = PathBuf::from(home);
        if path.join("lib").is_dir() {
            return Ok(path);
        }
    }
    bail!(
        "Gradle distribution not found for plugin task execution. Run the project's Gradle wrapper once or set GLASEW_GRADLE_HOME to a Gradle installation."
    )
}

fn ensure_helper(env: &TaskEnv, gradle_home: &Path, gradle_libs: &[PathBuf]) -> Result<PathBuf> {
    let gradle_version = gradle_home
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");
    let key = format!(
        "{}:{}:{}:{}",
        HELPER_VERSION, gradle_version, HOST_SOURCE, BRIDGE_SOURCE
    );
    let digest = util::sha1_hex(key.as_bytes());
    let root = env.cp.cache_dir.join("gradle-host");
    let helper_dir = root.join(format!("helper-{}", &digest[..16]));
    let host_class = helper_dir.join("GlasewGradleHost.class");
    let bridge_class = helper_dir.join("GlasewGradleBridge.class");
    if host_class.is_file() && bridge_class.is_file() {
        return Ok(helper_dir);
    }
    fs::create_dir_all(&helper_dir)
        .with_context(|| format!("failed to create {}", helper_dir.display()))?;
    let host_src = helper_dir.join("GlasewGradleHost.java");
    let bridge_src = helper_dir.join("GlasewGradleBridge.java");
    fs::write(&host_src, HOST_SOURCE)?;
    fs::write(&bridge_src, BRIDGE_SOURCE)?;
    let jdk = gradle_host_jdk()?;
    let classpath = gradle_libs
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join(if cfg!(windows) { ";" } else { ":" });
    let output = Command::new(&jdk.javac)
        .arg("-proc:none")
        .arg("-encoding")
        .arg("UTF-8")
        .arg("-cp")
        .arg(&classpath)
        .arg("-d")
        .arg(&helper_dir)
        .arg(&host_src)
        .arg(&bridge_src)
        .output()
        .with_context(|| {
            format!(
                "failed to compile Gradle bridge with {}",
                jdk.javac.display()
            )
        })?;
    if !output.status.success() {
        let mut msg = String::from_utf8_lossy(&output.stdout).to_string();
        msg.push_str(&String::from_utf8_lossy(&output.stderr));
        bail!("failed to compile Gradle bridge helper:\n{}", msg.trim());
    }
    Ok(helper_dir)
}

fn plugin_repositories(project: &Project) -> Vec<Repository> {
    let mut repos = vec![
        Repository::remote("https://plugins.gradle.org/m2/"),
        Repository::remote("https://repo.maven.apache.org/maven2/"),
        Repository::remote("https://maven.fabricmc.net/"),
    ];
    for repo in &project.repositories {
        if repo.url.starts_with("http") && !repos.iter().any(|r| r.url == repo.url) {
            repos.push(repo.clone());
        }
    }
    repos
}

fn resolve_coordinate(env: &TaskEnv, project: &Project, notation: &str) -> Result<Vec<PathBuf>> {
    let coord = parse_module_notation(notation)?;
    let fetcher = Fetcher::new(
        env.cp.cache_dir.clone(),
        plugin_repositories(project),
        env.cp.offline,
        env.cp.refresh,
        env.cp.workers.max(2),
    );
    let mut resolver = Resolver::new(&fetcher, env.cp.workers.max(2));
    let request = ResolveRequest {
        roots: vec![ResolveRoot {
            coord,
            exclusions: Vec::new(),
            transitive: true,
        }],
        platforms: Vec::new(),
        constraints: Vec::new(),
        usage: Usage::Runtime,
    };
    let result = resolver
        .resolve(&request)
        .with_context(|| format!("failed to resolve Gradle plugin dependency '{}'", notation))?;
    Ok(result.artifacts.into_iter().map(|a| a.path).collect())
}

fn cached_module_jars(group: &str, artifact: &str, version: Option<&str>) -> Vec<PathBuf> {
    let root = util::gradle_user_home()
        .join("caches/modules-2/files-2.1")
        .join(group)
        .join(artifact);
    let version_dir = if let Some(version) = version {
        let dir = root.join(version);
        if dir.is_dir() {
            Some(dir)
        } else {
            None
        }
    } else {
        let Ok(entries) = fs::read_dir(&root) else {
            return Vec::new();
        };
        let mut versions: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        versions.sort_by(|a, b| crate::maven::version::compare_versions(a, b));
        versions.pop().map(|v| root.join(v))
    };
    let Some(version_dir) = version_dir else {
        return Vec::new();
    };
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("jar") {
                out.push(path);
            }
        }
    }
    let mut jars = Vec::new();
    walk(&version_dir, &mut jars);
    jars.sort();
    jars
}

fn resolve_loom_nest_fallback(version: &str) -> Vec<PathBuf> {
    let mut jars = cached_module_jars("net.fabricmc", "fabric-loom", Some(version));
    jars.extend(cached_module_jars("net.fabricmc", "tiny-remapper", None));
    jars.extend(cached_module_jars("net.fabricmc", "mapping-io", None));
    jars.extend(cached_module_jars("net.fabricmc", "class-tweaker", None));
    jars
}

fn resolve_plugin_classpath(
    env: &TaskEnv,
    task: &CustomTask,
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let project = env.project;
    match task.gradle.task_type.as_str() {
        "ShadowJar" => {
            let version = project
                .plugin_versions
                .get("com.gradleup.shadow")
                .cloned()
                .ok_or_else(|| {
                    anyhow!(
                        "ShadowJar requires plugin 'com.gradleup.shadow' with a version in project {}",
                        project.path
                    )
                })?;
            let mut jars = resolve_coordinate(
                env,
                project,
                &format!("com.gradleup.shadow:shadow-gradle-plugin:{}", version),
            )?;
            if task.gradle.nest_archive {
                let loom_version = project
                    .plugin_versions
                    .get("fabric-loom")
                    .or_else(|| project.plugin_versions.get("net.fabricmc.fabric-loom"))
                    .cloned();
                if let Some(loom_version) = loom_version {
                    let coord = format!("net.fabricmc:fabric-loom:{}", loom_version);
                    match resolve_coordinate(env, project, &coord) {
                        Ok(loom_jars) => {
                            for jar in loom_jars {
                                if !jars.contains(&jar) {
                                    jars.push(jar);
                                }
                            }
                        }
                        Err(err) => {
                            let fallback = resolve_loom_nest_fallback(&loom_version);
                            if fallback.is_empty() {
                                util::warn(format!(
                                    "failed to resolve Fabric Loom {} for JarNester: {}",
                                    loom_version, err
                                ));
                            } else {
                                util::info(format!(
                                    "glasew: using cached Fabric Loom {} jars for JarNester",
                                    loom_version
                                ));
                                for jar in fallback {
                                    if !jars.contains(&jar) {
                                        jars.push(jar);
                                    }
                                }
                            }
                        }
                    }
                } else {
                    util::warn(
                        "JarNester requested but no fabric-loom plugin version was declared",
                    );
                }
            }
            Ok((jars, vec!["com.gradleup.shadow".to_string()]))
        }
        "ProGuardTask" => {
            if project.buildscript_dependencies.is_empty() {
                bail!(
                    "ProGuardTask requires a buildscript classpath dependency such as 'com.guardsquare:proguard-gradle'"
                );
            }
            let mut deps: Vec<&String> = project
                .buildscript_dependencies
                .iter()
                .filter(|d| d.to_ascii_lowercase().contains("proguard"))
                .collect();
            if deps.is_empty() {
                deps = project.buildscript_dependencies.iter().collect();
            }
            let mut jars = Vec::new();
            for dep in deps {
                jars.extend(resolve_coordinate(env, project, dep)?);
            }
            Ok((jars, Vec::new()))
        }
        other => bail!("unsupported Gradle plugin task type '{}'", other),
    }
}

fn clean_field(value: &str) -> String {
    value.replace(['\t', '\r', '\n'], " ")
}

fn push_spec_line(spec: &mut String, key: &str, values: &[&str]) {
    spec.push_str(key);
    for value in values {
        spec.push('\t');
        spec.push_str(&clean_field(value));
    }
    spec.push('\n');
}

pub fn run_plugin_task(env: &TaskEnv, name: &str, task: &CustomTask) -> Result<TaskExecution> {
    let project = env.project;
    let gradle_home = find_gradle_home(project)?;
    let gradle_libs = gradle_lib_jars(&gradle_home);
    if gradle_libs.is_empty() {
        bail!(
            "Gradle installation {} has no jars under lib/",
            gradle_home.display()
        );
    }
    let (plugin_libs, apply_plugins) = resolve_plugin_classpath(env, task)?;
    let helper_dir = ensure_helper(env, &gradle_home, &gradle_libs)?;

    let mut libs: Vec<PathBuf> = gradle_libs;
    for jar in plugin_libs {
        if !libs.contains(&jar) {
            libs.push(jar);
        }
    }

    let mut configuration_files = Vec::new();
    for config in &task.gradle.configurations {
        for file in env
            .cp
            .resolve_named_configuration(env.build, &project.path, config)?
        {
            if !configuration_files.contains(&file) {
                configuration_files.push(file);
            }
        }
    }
    let mut nest_files = Vec::new();
    for config in &task.gradle.nest_configurations {
        for file in env
            .cp
            .resolve_named_configuration(env.build, &project.path, config)?
        {
            if !nest_files.contains(&file) {
                nest_files.push(file);
            }
        }
    }

    let mut spec = String::new();
    push_spec_line(&mut spec, "project_dir", &[&project.dir.to_string_lossy()]);
    push_spec_line(
        &mut spec,
        "gradle_user_home",
        &[&util::gradle_user_home().to_string_lossy()],
    );
    for plugin in &apply_plugins {
        push_spec_line(&mut spec, "apply_plugin", &[plugin]);
    }
    push_spec_line(&mut spec, "task_name", &[name]);
    push_spec_line(&mut spec, "task_type", &[&task.gradle.task_type]);
    let default_base = project
        .jar
        .base_name
        .clone()
        .unwrap_or_else(|| project.name.clone());
    let base_name = task.zip.base_name.as_deref().unwrap_or(&default_base);
    push_spec_line(&mut spec, "archive_base_name", &[base_name]);
    let version = task.zip.version.clone().or_else(|| project.version.clone());
    if let Some(v) = &version {
        push_spec_line(&mut spec, "archive_version", &[v]);
    }
    if let Some(v) = &task.zip.classifier {
        push_spec_line(&mut spec, "archive_classifier", &[v]);
    }
    if let Some(v) = &task.zip.extension {
        push_spec_line(&mut spec, "archive_extension", &[v]);
    }
    if let Some(v) = &task.zip.archive_file_name {
        push_spec_line(&mut spec, "archive_file_name", &[v]);
    }
    let destination = task
        .zip
        .destination_dir
        .as_ref()
        .map(|v| project.abs_path(v))
        .unwrap_or_else(|| project.build_dir().join("libs"));
    push_spec_line(
        &mut spec,
        "destination_dir",
        &[&destination.to_string_lossy()],
    );
    for (key, value) in &task.gradle.manifest {
        push_spec_line(&mut spec, "manifest", &[key, value]);
    }
    for from in &task.gradle.from_specs {
        if !from.path.exists() {
            continue;
        }
        let path_text = from.path.to_string_lossy().to_string();
        push_spec_line(&mut spec, "from", &[&path_text]);
        if let Some(into) = &from.into {
            let into_text = if into.is_absolute() {
                into.strip_prefix(&project.dir)
                    .unwrap_or(into)
                    .to_string_lossy()
                    .to_string()
            } else {
                into.to_string_lossy().to_string()
            };
            push_spec_line(&mut spec, "from_into", &[&path_text, &into_text]);
        }
        for rename in &from.renames {
            match rename {
                crate::model::RenameSpec::Constant(name) => {
                    push_spec_line(
                        &mut spec,
                        "from_rename",
                        &[&path_text, "constant", name, ""],
                    );
                }
                crate::model::RenameSpec::ReplaceFirst {
                    pattern,
                    replacement,
                } => {
                    push_spec_line(
                        &mut spec,
                        "from_rename",
                        &[&path_text, "replace", pattern, replacement],
                    );
                }
            }
        }
    }
    for pattern in &task.copy_spec.includes {
        push_spec_line(&mut spec, "include", &[pattern]);
    }
    for pattern in &task.copy_spec.excludes {
        push_spec_line(&mut spec, "exclude", &[pattern]);
    }
    for (from, to) in &task.gradle.relocators {
        push_spec_line(&mut spec, "relocate", &[from, to]);
    }
    for file in &configuration_files {
        push_spec_line(&mut spec, "configuration_file", &[&file.to_string_lossy()]);
    }
    if let Some(path) = &task.gradle.proguard_injars {
        push_spec_line(&mut spec, "proguard_injars", &[&path.to_string_lossy()]);
    }
    if let Some(path) = &task.gradle.proguard_outjars {
        push_spec_line(&mut spec, "proguard_outjars", &[&path.to_string_lossy()]);
    }
    if let Some(path) = &task.gradle.proguard_configuration {
        push_spec_line(
            &mut spec,
            "proguard_configuration",
            &[&path.to_string_lossy()],
        );
    }
    for path in &task.gradle.library_jars {
        push_spec_line(&mut spec, "library_jar", &[&path.to_string_lossy()]);
    }
    if let Some(project_path) = &task.gradle.library_project {
        if let Ok(cp) = env.cp.resolve(env.build, project_path, CpKind::MainCompile) {
            for path in &cp.entries {
                push_spec_line(&mut spec, "library_jar", &[&path.to_string_lossy()]);
            }
        }
    }
    if task.gradle.nest_archive {
        for file in &nest_files {
            push_spec_line(&mut spec, "nest_file", &[&file.to_string_lossy()]);
        }
    }

    let root = env.cp.cache_dir.join("gradle-host");
    fs::create_dir_all(&root)?;
    let stamp = format!(
        "{}-{}",
        std::process::id(),
        util::sha1_hex(spec.as_bytes())[..8].to_string()
    );
    let spec_file = root.join(format!("spec-{}.tsv", stamp));
    let libs_file = root.join(format!("libs-{}.txt", stamp));
    fs::write(&spec_file, spec.as_bytes())?;
    let libs_text = libs
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&libs_file, libs_text.as_bytes())?;

    util::info(format!(
        "glasew: task {} running {} via Gradle plugin bridge ({})",
        name,
        task.gradle.task_type,
        gradle_home.display()
    ));

    let jdk = gradle_host_jdk()?;
    let mut command = Command::new(&jdk.java);
    for opt in [
        "--add-opens=java.base/java.lang=ALL-UNNAMED",
        "--add-opens=java.base/java.lang.invoke=ALL-UNNAMED",
        "--add-opens=java.base/java.util=ALL-UNNAMED",
        "--add-opens=java.prefs/java.util.prefs=ALL-UNNAMED",
        "--add-opens=java.base/java.nio.charset=ALL-UNNAMED",
        "--add-opens=java.base/java.net=ALL-UNNAMED",
        "--add-opens=java.base/java.util.concurrent=ALL-UNNAMED",
        "--add-opens=java.base/java.util.concurrent.atomic=ALL-UNNAMED",
        "--add-opens=java.xml/javax.xml.namespace=ALL-UNNAMED",
        "--add-opens=java.base/java.time=ALL-UNNAMED",
    ] {
        command.arg(opt);
    }
    command
        .arg("-Xmx1g")
        .arg("-cp")
        .arg(&helper_dir)
        .arg("GlasewGradleHost")
        .arg(&spec_file)
        .arg(&libs_file)
        .arg(&helper_dir)
        .current_dir(&project.dir);
    let output = command.output().with_context(|| {
        format!(
            "failed to start Gradle plugin bridge with {}",
            jdk.java.display()
        )
    })?;
    let _ = fs::remove_file(&spec_file);
    let _ = fs::remove_file(&libs_file);
    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        bail!(
            "Execution failed for task '{}' in project {}.\n> Gradle plugin bridge failed (exit code {})\n{}",
            name,
            project.path,
            output.status.code().unwrap_or(-1),
            combined.trim_end()
        );
    }
    Ok(TaskExecution::with_output(TaskStatus::Executed, combined))
}
