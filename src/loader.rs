//! Loads Gradle settings/build scripts into the lightweight build model.

use crate::catalog::VersionCatalog;
use crate::eval::{flatten_strings, normalize_project_path, parse_module_notation, EvalCtx, Value};
use crate::model::*;
use crate::script::{self, AssignOp, Block, Expr, Stmt};
use crate::util;
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Build {
    pub root_name: String,
    pub projects: BTreeMap<String, Project>,
    pub project_order: Vec<String>,
}

impl Build {
    pub fn load(
        start_dir: &Path,
        cli_props: &BTreeMap<String, String>,
        system_props: &BTreeMap<String, String>,
    ) -> Result<Build> {
        let start = std::fs::canonicalize(start_dir)
            .with_context(|| format!("cannot open project directory {}", start_dir.display()))?;
        if !start.is_dir() {
            bail!("project path {} is not a directory", start.display());
        }

        // Gradle looks for a settings file in the current directory and then
        // walks up through parent directories.
        let mut root_dir = start.clone();
        let mut settings_file = None;
        let mut cursor: Option<&Path> = Some(&start);
        while let Some(dir) = cursor {
            let kts = dir.join("settings.gradle.kts");
            let groovy = dir.join("settings.gradle");
            if groovy.is_file() {
                root_dir = dir.to_path_buf();
                settings_file = Some(groovy);
                break;
            }
            if kts.is_file() {
                root_dir = dir.to_path_buf();
                settings_file = Some(kts);
                break;
            }
            cursor = dir.parent();
        }

        let gradle_props = load_gradle_properties(&root_dir, cli_props);
        let catalog = VersionCatalog::load(&root_dir)?;

        let default_name = root_dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "root".to_string());

        let mut settings = SettingsData {
            root_name: default_name.clone(),
            includes: Vec::new(),
            project_dirs: BTreeMap::new(),
            repositories: Vec::new(),
        };
        if let Some(file) = &settings_file {
            let text = std::fs::read_to_string(file)
                .with_context(|| format!("failed to read {}", file.display()))?;
            let script = script::parse_script(&text)
                .with_context(|| format!("failed to parse {}", file.display()))?;
            parse_settings(
                &root_dir,
                &default_name,
                &script,
                &catalog,
                &gradle_props,
                system_props,
                &mut settings,
            )
            .with_context(|| format!("failed to evaluate {}", file.display()))?;
        }

        let mut loader = Loader {
            root_name: settings.root_name.clone(),
            catalog,
            gradle_props,
            system_props: system_props.clone(),
            projects: BTreeMap::new(),
            project_order: Vec::new(),
            settings_repos: settings.repositories,
            m2_repo: util::maven_local_repo(),
        };

        // Root project.
        let mut root = Project::new(":", &settings.root_name, root_dir.clone());
        root.build_file = find_build_file(&root_dir);
        apply_property_defaults(&mut root, &loader.gradle_props);
        for repo in &loader.settings_repos {
            root.add_repository(repo.clone());
        }
        loader.projects.insert(":".into(), root);
        loader.project_order.push(":".into());

        // Included projects.
        let mut seen: BTreeSet<String> = BTreeSet::new();
        seen.insert(":".into());
        for raw in &settings.includes {
            let path = normalize_project_path(raw);
            if path == ":" || seen.contains(&path) {
                continue;
            }
            seen.insert(path.clone());
            let name = path.rsplit(':').next().unwrap_or("project").to_string();
            let dir = if let Some(configured) = settings.project_dirs.get(&path) {
                if configured.is_absolute() {
                    configured.clone()
                } else {
                    root_dir.join(configured)
                }
            } else {
                let rel: Vec<&str> = path
                    .trim_start_matches(':')
                    .split(':')
                    .filter(|s| !s.is_empty())
                    .collect();
                let mut dir = root_dir.clone();
                for part in rel {
                    dir.push(part);
                }
                dir
            };
            let mut project = Project::new(path.clone(), name, dir.clone());
            project.build_file = find_build_file(&dir);
            apply_property_defaults(&mut project, &loader.gradle_props);
            for repo in &loader.settings_repos {
                project.add_repository(repo.clone());
            }
            loader.projects.insert(path.clone(), project);
            loader.project_order.push(path);
        }

        // Evaluate build scripts in a stable order, draining deferred
        // configuration blocks (`allprojects`, `subprojects`, `project(...)`)
        // after each script.
        let order = loader.project_order.clone();
        for path in order {
            let build_file = loader
                .projects
                .get(&path)
                .and_then(|p| p.build_file.clone());
            let Some(build_file) = build_file else {
                continue;
            };
            let text = std::fs::read_to_string(&build_file)
                .with_context(|| format!("failed to read {}", build_file.display()))?;
            reject_android_project(&build_file, &text)?;
            let script = script::parse_script(&text)
                .with_context(|| format!("failed to parse {}", build_file.display()))?;
            let mut queue: VecDeque<PendingConfig> = VecDeque::new();
            {
                let root_extras = loader
                    .projects
                    .get(":")
                    .map(|p| p.extra.clone())
                    .unwrap_or_default();
                let mut env = ApplyEnv {
                    catalog: &loader.catalog,
                    gradle_props: &loader.gradle_props,
                    system_props: &loader.system_props,
                    root_name: &loader.root_name,
                    origin_path: path.clone(),
                    m2_repo: loader.m2_repo.clone(),
                    pending: Vec::new(),
                    root_extras: Some(&root_extras),
                    script_depth: 0,
                };
                let project = loader.projects.get_mut(&path).expect("project exists");
                apply_block_to_project(
                    project,
                    &Block {
                        stmts: script.stmts,
                    },
                    &mut env,
                )
                .with_context(|| format!("failed to evaluate {}", build_file.display()))?;
                queue.extend(env.pending);
            }
            loader.drain_pending(&mut queue).with_context(|| {
                format!(
                    "failed to evaluate deferred configuration from {}",
                    build_file.display()
                )
            })?;
        }

        // Anything deferred from settings-like repositories that did not get a
        // chance to apply? Nothing left here; build the final immutable view.
        let project_order = loader.project_order;
        let _ = &root_dir;
        let _ = &settings_file;
        Ok(Build {
            root_name: loader.root_name,
            projects: loader.projects,
            project_order,
        })
    }

    pub fn root(&self) -> &Project {
        self.projects.get(":").expect("root project always exists")
    }

    pub fn project(&self, path: &str) -> Option<&Project> {
        self.projects.get(path)
    }

    pub fn ordered_projects(&self) -> impl Iterator<Item = &Project> {
        self.project_order
            .iter()
            .filter_map(|p| self.projects.get(p))
    }
}

struct SettingsData {
    root_name: String,
    includes: Vec<String>,
    project_dirs: BTreeMap<String, PathBuf>,
    repositories: Vec<Repository>,
}

/// Android projects are explicitly unsupported. Detect the Android Gradle
/// plugin before parsing so the error is always clear and actionable.
fn reject_android_project(path: &Path, text: &str) -> Result<()> {
    for (idx, line) in text.lines().enumerate() {
        let code = line.split("//").next().unwrap_or(line);
        if code.contains("com.android.") {
            bail!(
                "Android project builds are explicitly not supported by glasew (found in {}:{}).\nOnly Java/JVM and Minecraft/Fabric Loom projects are supported.",
                path.display(),
                idx + 1
            );
        }
    }
    Ok(())
}

/// Gradle exposes `gradle.properties` entries as project properties. Values
/// for `version`, `group` and `description` act as defaults for the project
/// model unless the build script assigns them explicitly.
fn apply_property_defaults(project: &mut Project, props: &BTreeMap<String, String>) {
    if project.version.is_none() {
        if let Some(v) = props.get("version") {
            project.version = Some(v.clone());
        }
    }
    if project.group.is_none() {
        if let Some(v) = props.get("group") {
            project.group = Some(v.clone());
        }
    }
    if project.description.is_none() {
        if let Some(v) = props.get("description") {
            project.description = Some(v.clone());
        }
    }
}

fn find_build_file(dir: &Path) -> Option<PathBuf> {
    for name in ["build.gradle", "build.gradle.kts"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn load_gradle_properties(
    root_dir: &Path,
    cli_props: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut props = BTreeMap::new();
    // Lowest precedence first: user-home gradle.properties, project
    // gradle.properties, ORG_GRADLE_PROJECT_* env, -P command line.
    let user_home = util::gradle_user_home().join("gradle.properties");
    load_properties_file(&user_home, &mut props);
    load_properties_file(&root_dir.join("gradle.properties"), &mut props);
    for (key, value) in std::env::vars() {
        if let Some(name) = key.strip_prefix("ORG_GRADLE_PROJECT_") {
            if !name.is_empty() {
                props.insert(name.to_string(), value);
            }
        }
    }
    for (key, value) in cli_props {
        props.insert(key.clone(), value.clone());
    }
    props
}

fn load_properties_file(path: &Path, out: &mut BTreeMap<String, String>) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let mut line = lines[i].trim().to_string();
        while line.ends_with('\\') && i + 1 < lines.len() {
            line.pop();
            i += 1;
            line.push_str(lines[i].trim_start());
        }
        i += 1;
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        let split = line
            .char_indices()
            .find(|(_, c)| *c == '=' || *c == ':')
            .map(|(idx, _)| idx);
        let (key, value) = match split {
            Some(idx) => (line[..idx].trim(), line[idx + 1..].trim()),
            None => (line.as_str(), ""),
        };
        if key.is_empty() {
            continue;
        }
        out.insert(unescape_property(key), unescape_property(value));
    }
}

fn unescape_property(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn throw_message<F>(expr: &Expr, mut eval: F) -> Result<String>
where
    F: FnMut(&Expr) -> Result<Value>,
{
    let message = match expr {
        Expr::Call { args, .. } if !args.is_empty() => eval(&args[0])?.stringify(),
        Expr::Call { callee, .. } => {
            format!("{} thrown in build script", script::expr_label(callee))
        }
        other => eval(other)?.stringify(),
    };
    if message.trim().is_empty() {
        Ok("build script threw an exception".to_string())
    } else {
        Ok(message)
    }
}

// ---------------------------------------------------------------------------
// Settings evaluation
// ---------------------------------------------------------------------------

fn parse_settings(
    root_dir: &Path,
    default_name: &str,
    script: &script::Script,
    catalog: &VersionCatalog,
    gradle_props: &BTreeMap<String, String>,
    system_props: &BTreeMap<String, String>,
    out: &mut SettingsData,
) -> Result<()> {
    let mut temp = Project::new(":", default_name, root_dir.to_path_buf());
    for stmt in &script.stmts {
        match stmt {
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    if path == ["rootProject", "name"] {
                        let root_name = out.root_name.clone();
                        let mut ctx = EvalCtx::new(
                            &mut temp,
                            catalog,
                            gradle_props,
                            system_props,
                            &root_name,
                        );
                        out.root_name = ctx.eval(value)?.stringify();
                    } else {
                        // project(":app").projectDir = file("...")
                        if let Some(project_path) = project_call_path(target) {
                            let root_name = out.root_name.clone();
                            let mut ctx = EvalCtx::new(
                                &mut temp,
                                catalog,
                                gradle_props,
                                system_props,
                                &root_name,
                            );
                            let v = ctx.eval(value)?;
                            if path.ends_with(&["projectDir".to_string()]) {
                                out.project_dirs.insert(project_path, value_to_path(&v));
                            }
                        }
                    }
                } else if let Some(project_path) = project_call_path(target) {
                    let root_name = out.root_name.clone();
                    let mut ctx =
                        EvalCtx::new(&mut temp, catalog, gradle_props, system_props, &root_name);
                    let v = ctx.eval(value)?;
                    out.project_dirs.insert(project_path, value_to_path(&v));
                }
            }
            Stmt::Expr(expr) => {
                let Expr::Call {
                    callee,
                    args,
                    block,
                } = expr
                else {
                    continue;
                };
                let Some(path) = callee.static_path() else {
                    continue;
                };
                match path.join(".").as_str() {
                    "include" => {
                        let root_name = out.root_name.clone();
                        let mut ctx = EvalCtx::new(
                            &mut temp,
                            catalog,
                            gradle_props,
                            system_props,
                            &root_name,
                        );
                        let mut values = Vec::new();
                        for arg in args {
                            flatten_strings(ctx.eval(arg)?, &mut values);
                        }
                        for raw in values {
                            let p = normalize_project_path(&raw);
                            if p != ":" && !out.includes.contains(&p) {
                                out.includes.push(p);
                            }
                        }
                    }
                    "includeBuild" => {
                        util::warn("includeBuild(...) is not supported and will be ignored");
                    }
                    "project" => {
                        if let Some(block) = block {
                            let Some(project_path) = eval_project_arg(
                                &mut temp,
                                args,
                                catalog,
                                gradle_props,
                                system_props,
                                &out.root_name,
                            )?
                            else {
                                continue;
                            };
                            let mut env = ApplyEnv {
                                catalog,
                                gradle_props,
                                system_props,
                                root_name: &out.root_name,
                                origin_path: project_path.clone(),
                                m2_repo: util::maven_local_repo(),
                                pending: Vec::new(),
                                root_extras: None,
                                script_depth: 0,
                            };
                            for stmt in &block.stmts {
                                if let Stmt::Assign { target, value, .. } = stmt {
                                    if target.static_path().as_deref()
                                        == Some(&["projectDir".to_string()])
                                    {
                                        let v = eval_in(&mut temp, &env, value)?;
                                        out.project_dirs
                                            .insert(project_path.clone(), value_to_path(&v));
                                    }
                                }
                            }
                            let _ = &mut env;
                        }
                    }
                    "dependencyResolutionManagement" => {
                        if let Some(block) = block {
                            for stmt in &block.stmts {
                                if let Stmt::Expr(Expr::Call {
                                    callee: inner_callee,
                                    block: Some(repo_block),
                                    ..
                                }) = stmt
                                {
                                    if inner_callee.static_path().as_deref()
                                        == Some(&["repositories".to_string()])
                                    {
                                        let mut env = ApplyEnv {
                                            catalog,
                                            gradle_props,
                                            system_props,
                                            root_name: &out.root_name,
                                            origin_path: ":".into(),
                                            m2_repo: util::maven_local_repo(),
                                            pending: Vec::new(),
                                            root_extras: None,
                                            script_depth: 0,
                                        };
                                        let repos = parse_repositories_block(
                                            &mut temp, repo_block, &mut env,
                                        )?;
                                        for repo in repos {
                                            if !out.repositories.iter().any(|r| r.url == repo.url) {
                                                out.repositories.push(repo);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Stmt::If { .. } => {
                // Conditional settings blocks are uncommon; ignore them.
            }
            Stmt::Throw(expr) => {
                let root_name = out.root_name.clone();
                let mut ctx =
                    EvalCtx::new(&mut temp, catalog, gradle_props, system_props, &root_name);
                let message = throw_message(expr, |e| ctx.eval(e))?;
                bail!("{}", message);
            }
        }
    }
    Ok(())
}

fn project_call_path(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Member { object, name } if name == "projectDir" => {
            if let Expr::Call { callee, args, .. } = object.as_ref() {
                if callee.static_path().as_deref() == Some(&["project".to_string()]) {
                    return eval_simple_project_arg(args);
                }
            }
            None
        }
        _ => None,
    }
}

fn eval_simple_project_arg(args: &[Expr]) -> Option<String> {
    let first = args.first()?;
    match first {
        Expr::Str { value, .. } => Some(normalize_project_path(value)),
        Expr::Map(entries) => {
            for (k, v) in entries {
                if let (Expr::Str { value: key, .. }, Expr::Str { value, .. }) = (k, v) {
                    if key == "path" {
                        return Some(normalize_project_path(value));
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn eval_project_arg(
    project: &mut Project,
    args: &[Expr],
    catalog: &VersionCatalog,
    gradle_props: &BTreeMap<String, String>,
    system_props: &BTreeMap<String, String>,
    root_name: &str,
) -> Result<Option<String>> {
    let mut ctx = EvalCtx::new(project, catalog, gradle_props, system_props, root_name);
    for arg in args {
        let value = ctx.eval(arg)?;
        match value {
            Value::ProjectRef(p) => return Ok(Some(p)),
            Value::Map(_) => {
                if let Some(p) = value.map_get("path") {
                    return Ok(Some(normalize_project_path(&p.stringify())));
                }
            }
            Value::Str(s) => return Ok(Some(normalize_project_path(&s))),
            _ => {}
        }
    }
    Ok(None)
}

fn value_to_path(value: &Value) -> PathBuf {
    match value {
        Value::File(p) => p.clone(),
        Value::Str(s) | Value::Unknown(s) => PathBuf::from(s),
        other => PathBuf::from(other.stringify()),
    }
}

// ---------------------------------------------------------------------------
// Script application
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum PendingSelector {
    All,
    Subprojects,
    Specific(String),
}

#[derive(Clone)]
struct PendingConfig {
    selector: PendingSelector,
    block: Block,
    origin: String,
}

struct ApplyEnv<'a> {
    catalog: &'a VersionCatalog,
    gradle_props: &'a BTreeMap<String, String>,
    system_props: &'a BTreeMap<String, String>,
    root_name: &'a str,
    origin_path: String,
    m2_repo: PathBuf,
    pending: Vec<PendingConfig>,
    root_extras: Option<&'a BTreeMap<String, Value>>,
    script_depth: usize,
}

struct Loader {
    root_name: String,
    catalog: VersionCatalog,
    gradle_props: BTreeMap<String, String>,
    system_props: BTreeMap<String, String>,
    projects: BTreeMap<String, Project>,
    project_order: Vec<String>,
    settings_repos: Vec<Repository>,
    m2_repo: PathBuf,
}

impl Loader {
    fn drain_pending(&mut self, queue: &mut VecDeque<PendingConfig>) -> Result<()> {
        let mut guard = 0usize;
        while let Some(pending) = queue.pop_front() {
            guard += 1;
            if guard > 500 {
                bail!("deferred configuration blocks did not converge");
            }
            let targets: Vec<String> = match &pending.selector {
                PendingSelector::All => self.project_order.clone(),
                PendingSelector::Subprojects => self
                    .project_order
                    .iter()
                    .filter(|p| p.as_str() != ":")
                    .cloned()
                    .collect(),
                PendingSelector::Specific(path) => {
                    if self.projects.contains_key(path) {
                        vec![path.clone()]
                    } else {
                        util::warn(format!(
                            "project '{}' configured in {} was not found",
                            path, pending.origin
                        ));
                        Vec::new()
                    }
                }
            };
            for target in targets {
                let root_extras = self
                    .projects
                    .get(":")
                    .map(|p| p.extra.clone())
                    .unwrap_or_default();
                let mut env = ApplyEnv {
                    catalog: &self.catalog,
                    gradle_props: &self.gradle_props,
                    system_props: &self.system_props,
                    root_name: &self.root_name,
                    origin_path: target.clone(),
                    m2_repo: self.m2_repo.clone(),
                    pending: Vec::new(),
                    root_extras: Some(&root_extras),
                    script_depth: 0,
                };
                {
                    let project = self
                        .projects
                        .get_mut(&target)
                        .expect("target project exists");
                    apply_block_to_project(project, &pending.block, &mut env)?;
                }
                queue.extend(env.pending);
            }
        }
        Ok(())
    }
}

fn eval_in(project: &mut Project, env: &ApplyEnv, expr: &Expr) -> Result<Value> {
    let mut ctx = EvalCtx::new(
        project,
        env.catalog,
        env.gradle_props,
        env.system_props,
        env.root_name,
    );
    if let Some(extras) = env.root_extras {
        ctx = ctx.with_root_extras(extras);
    }
    ctx.eval(expr)
}

fn apply_block_to_project(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        apply_stmt(project, stmt, env)?;
    }
    Ok(())
}

fn apply_stmt(project: &mut Project, stmt: &Stmt, env: &mut ApplyEnv) -> Result<()> {
    match stmt {
        Stmt::Assign { target, op, value } => apply_assignment(project, target, *op, value, env),
        Stmt::Expr(expr) => apply_expr(project, expr, env),
        Stmt::If {
            cond,
            then_block,
            else_block,
        } => {
            let value = eval_in(project, env, cond)?;
            if value.truthy() {
                apply_block_to_project(project, then_block, env)
            } else if let Some(else_block) = else_block {
                apply_block_to_project(project, else_block, env)
            } else {
                Ok(())
            }
        }
        Stmt::Throw(expr) => {
            let message = throw_message(expr, |e| eval_in(project, env, e))?;
            bail!("{}", message)
        }
    }
}

fn combine_values(old: Option<Value>, op: AssignOp, new: Value) -> Value {
    match op {
        AssignOp::Assign => new,
        AssignOp::Add => match old {
            Some(Value::Num(a)) => Value::Num(a + new.as_num().unwrap_or(0)),
            Some(Value::List(mut list)) => {
                list.push(new);
                Value::List(list)
            }
            Some(Value::Str(s)) => Value::Str(format!("{}{}", s, new.stringify())),
            Some(other) => Value::Str(format!("{}{}", other.stringify(), new.stringify())),
            None => new,
        },
        AssignOp::Sub => match old {
            Some(Value::Num(a)) => Value::Num(a - new.as_num().unwrap_or(0)),
            _ => new,
        },
    }
}

fn apply_assignment(
    project: &mut Project,
    target: &Expr,
    op: AssignOp,
    value_expr: &Expr,
    env: &mut ApplyEnv,
) -> Result<()> {
    let Some(path) = target.static_path() else {
        // project(":app").projectDir = ... inside a build script (rare)
        return Ok(());
    };
    let value = eval_in(project, env, value_expr)?;
    let first = path.first().map(|s| s.as_str()).unwrap_or("");
    match first {
        "archivesBaseName" if path.len() == 1 => {
            let v = value.stringify();
            if !v.is_empty() {
                project.jar.base_name = Some(v);
            }
        }
        "base" if path.get(1).map(|s| s == "archivesName").unwrap_or(false) => {
            let v = value.stringify();
            if !v.is_empty() {
                project.jar.base_name = Some(v);
            }
        }
        "group" if path.len() == 1 => {
            project.group =
                Some(combine_values(project.group.clone().map(Value::Str), op, value).stringify());
        }
        "version" if path.len() == 1 => {
            let combined = combine_values(project.version.clone().map(Value::Str), op, value);
            let s = combined.stringify();
            project.version = if s.is_empty() { None } else { Some(s) };
        }
        "description" if path.len() == 1 => {
            project.description = Some(value.stringify());
        }
        "buildDir" => {
            project.build_dir = Some(value_to_path(&value));
        }
        "layout" | "project" if path.iter().any(|s| s == "buildDirectory") => {
            project.build_dir = Some(value_to_path(&value));
        }
        "java" => {
            set_java_property(project, &path[1..], &value);
        }
        "sourceCompatibility" if path.len() == 1 => {
            project.java.source_compatibility = parse_java_version(&value);
        }
        "targetCompatibility" if path.len() == 1 => {
            project.java.target_compatibility = parse_java_version(&value);
        }
        "toolchain" => {
            if path.last().map(|s| s == "languageVersion").unwrap_or(false) {
                project.java.toolchain = parse_java_version(&value);
            }
        }
        "application" => {
            apply_application_property(project, &path[1..], value);
        }
        "mainClassName" => {
            let s = value.stringify();
            project.application.main_class = if s.is_empty() { None } else { Some(s) };
        }
        "jar" => {
            apply_jar_property(project, &path[1..], value);
        }
        "tasks" => {
            if path.len() >= 3 && path[1] == "jar" {
                apply_jar_property(project, &path[2..], value);
            } else if path.len() >= 3 && path[1] == "compileJava" {
                apply_compile_property(&mut project.compile_main, &path[2..], value);
            } else if path.len() >= 3 && path[1] == "compileTestJava" {
                apply_compile_property(&mut project.compile_test, &path[2..], value);
            } else if path.get(1).map(|s| s == "test").unwrap_or(false) {
                apply_test_property(project, &path[2..], value);
            }
        }
        "compileJava" => {
            apply_compile_property(&mut project.compile_main, &path[1..], value);
        }
        "compileTestJava" => {
            apply_compile_property(&mut project.compile_test, &path[1..], value);
        }
        "test" => {
            apply_test_property(project, &path[1..], value);
        }
        "sourceSets" => {
            apply_source_sets_assignment(project, &path[1..], op, value);
        }
        "ext" | "extra" => {
            if path.len() >= 2 {
                let key = path[1..].join(".");
                let old = project.extra.get(&key).cloned();
                project.extra.insert(key, combine_values(old, op, value));
            }
        }
        "project" | "rootProject" if path.get(1).map(|s| s == "ext").unwrap_or(false) => {
            if path.len() >= 3 {
                let key = path[2..].join(".");
                let old = project.extra.get(&key).cloned();
                project.extra.insert(key, combine_values(old, op, value));
            }
        }
        _ => {
            if path.len() == 1 {
                // A plain script variable (Groovy `def foo = ...` or Kotlin
                // `val foo = ...` without type): keep it as an extra property.
                let key = &path[0];
                let old = project.extra.get(key).cloned();
                project
                    .extra
                    .insert(key.clone(), combine_values(old, op, value));
            } else {
                util::info(format!(
                    "glasew: ignoring assignment to '{}' in project {}",
                    path.join("."),
                    project.path
                ));
            }
        }
    }
    Ok(())
}

fn parse_java_version(value: &Value) -> Option<u32> {
    match value {
        Value::Num(n) if *n > 0 => Some(*n as u32),
        Value::Null => None,
        other => {
            let s = other.stringify();
            let s = s.trim().trim_matches('"');
            let s = s.strip_prefix("JavaVersion.").unwrap_or(s);
            let s = s.strip_prefix("VERSION_").unwrap_or(s);
            if let Some(minor) = s.strip_prefix("1_") {
                return minor.parse::<u32>().ok();
            }
            let s = s.trim_start_matches("1.");
            s.split(['.', '_', '-'])
                .next()
                .and_then(|x| x.parse::<u32>().ok())
        }
    }
}

fn apply_expr(project: &mut Project, expr: &Expr, env: &mut ApplyEnv) -> Result<()> {
    match expr {
        Expr::Call {
            callee,
            args,
            block,
        } => apply_call(project, callee, args, block.as_ref(), env),
        _ => Ok(()),
    }
}

fn apply_call(
    project: &mut Project,
    callee: &Expr,
    args: &[Expr],
    block: Option<&Block>,
    env: &mut ApplyEnv,
) -> Result<()> {
    let label = script::expr_label(callee);

    // `build.dependsOn finalJar` / `tasks.build.dependsOn "copyJson"`.
    if let Expr::Member { object, name } = callee {
        if name == "dependsOn" {
            if let Some(path) = object.static_path() {
                let task_name = if path.len() == 1 {
                    Some(path[0].clone())
                } else if path.len() == 2 && path[0] == "tasks" {
                    Some(path[1].clone())
                } else {
                    None
                };
                if let Some(task_name) = task_name {
                    let deps = extract_task_dependency_names(project, env, args)?;
                    let entry = project.extra_task_deps.entry(task_name).or_default();
                    for dep in deps {
                        if !entry.contains(&dep) {
                            entry.push(dep);
                        }
                    }
                    return Ok(());
                }
            }
        }
    }

    // Task configuration: tasks.test { }, tasks.jar { }, tasks.named("test")
    // { }, tasks.withType(JavaCompile).configureEach { }, ...
    if let Some(rest) = label.strip_prefix("tasks.") {
        if let Some(block) = block {
            if dispatch_task_config(project, callee, args, block, env, rest)? {
                return Ok(());
            }
        }
    }

    // layout.buildDirectory.set(layout.projectDirectory.dir("out"))
    if matches!(
        label.as_str(),
        "layout.buildDirectory.set" | "project.layout.buildDirectory.set"
    ) {
        if let Some(v) = eval_first_value(project, env, args)? {
            project.build_dir = Some(value_to_path(&v));
        }
        return Ok(());
    }

    match label.as_str() {
        "plugins" => {
            if let Some(block) = block {
                apply_plugins_block(project, block, env)?;
            }
        }
        "buildscript" => {
            if let Some(block) = block {
                apply_buildscript_block(project, block, env)?;
            }
        }
        "configurations" => {
            if let Some(block) = block {
                apply_configurations_block(project, block, env)?;
            }
        }
        "repositories" => {
            if let Some(block) = block {
                let repos = parse_repositories_block(project, block, env)?;
                for repo in repos {
                    project.add_repository(repo);
                }
            }
        }
        "dependencies" => {
            if let Some(block) = block {
                apply_dependencies_block(project, block, env)?;
            }
        }
        "constraints" => {
            if let Some(block) = block {
                apply_constraints_block(project, block, env)?;
            }
        }
        "java" => {
            if let Some(block) = block {
                for stmt in &block.stmts {
                    apply_java_stmt(project, stmt, env)?;
                }
            }
        }
        "application" => {
            if let Some(block) = block {
                apply_application_block(project, block, env)?;
            }
        }
        "jar" => {
            if let Some(block) = block {
                apply_jar_block(project, block, env)?;
            }
        }
        "test" => {
            if let Some(block) = block {
                apply_test_block(project, block, env)?;
            }
        }
        "compileJava" => {
            if let Some(block) = block {
                apply_compile_block(project, false, block, env)?;
            }
        }
        "compileTestJava" => {
            if let Some(block) = block {
                apply_compile_block(project, true, block, env)?;
            }
        }
        "processResources" => {
            if let Some(block) = block {
                apply_process_resources_block(project, block, env)?;
            }
        }
        "sourcesJar" => {
            if let Some(block) = block {
                apply_sources_jar_block(project, block, env)?;
            }
        }
        "sourceSets" => {
            if let Some(block) = block {
                apply_source_sets_block(project, block, env)?;
            }
        }
        "allprojects" => {
            if let Some(block) = block {
                if project.path == ":" {
                    // Gradle applies `allprojects` to the root project during
                    // root script evaluation, so later statements (for example
                    // a path built from `version`) see the configured values.
                    apply_block_to_project(project, block, env)?;
                    env.pending.push(PendingConfig {
                        selector: PendingSelector::Subprojects,
                        block: block.clone(),
                        origin: env.origin_path.clone(),
                    });
                } else {
                    env.pending.push(PendingConfig {
                        selector: PendingSelector::All,
                        block: block.clone(),
                        origin: env.origin_path.clone(),
                    });
                }
            }
        }
        "subprojects" => {
            if let Some(block) = block {
                env.pending.push(PendingConfig {
                    selector: PendingSelector::Subprojects,
                    block: block.clone(),
                    origin: env.origin_path.clone(),
                });
            }
        }
        "project" => {
            if let Some(block) = block {
                if let Some(path) = eval_project_arg(
                    project,
                    args,
                    env.catalog,
                    env.gradle_props,
                    env.system_props,
                    env.root_name,
                )? {
                    env.pending.push(PendingConfig {
                        selector: PendingSelector::Specific(path),
                        block: block.clone(),
                        origin: env.origin_path.clone(),
                    });
                }
            }
        }
        "apply" => {
            if let Some(block) = block {
                // apply { plugin 'java' } / apply { from('other.gradle') }
                for stmt in &block.stmts {
                    if let Stmt::Expr(Expr::Call { callee, args, .. }) = stmt {
                        match callee.static_path().as_deref() {
                            Some([one]) if one == "plugin" => {
                                if let Some(name) = eval_first_string(project, env, args)? {
                                    apply_plugin(project, &name, None, true, env)?;
                                }
                            }
                            Some([one]) if one == "from" => {
                                for arg in args {
                                    let value = eval_in(project, env, arg)?;
                                    let mut files = Vec::new();
                                    flatten_strings(value, &mut files);
                                    for file in files {
                                        apply_external_script(project, &file, env)?;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            apply_legacy_apply(project, args, env)?;
        }
        "ext" => {
            if let Some(block) = block {
                apply_block_to_project(project, block, env)?;
            }
        }
        "group" | "version" | "description" => {
            let value = eval_first_value(project, env, args)?.unwrap_or(Value::Str(String::new()));
            let v = value.stringify();
            match label.as_str() {
                "group" => project.group = Some(v),
                "version" => project.version = if v.is_empty() { None } else { Some(v) },
                _ => project.description = Some(v),
            }
        }
        "mainClassName" => {
            if let Some(v) = eval_first_value(project, env, args)? {
                let s = v.stringify();
                project.application.main_class = if s.is_empty() { None } else { Some(s) };
            }
        }
        "tasks" => {
            if let Some(block) = block {
                let rest = if label == "tasks" {
                    ""
                } else {
                    label.trim_start_matches("tasks.")
                };
                let mut dispatch_callee = callee.clone();
                if rest.is_empty() {
                    apply_tasks_block(project, block, env)?;
                    return Ok(());
                }
                let _ = &mut dispatch_callee;
            }
        }
        "javadoc" => {
            if block.is_some() && !project.custom_tasks.contains_key("javadoc") {
                project.custom_tasks.insert(
                    "javadoc".to_string(),
                    CustomTask {
                        kind: CustomTaskKind::Noop,
                        description: Some("Generates javadoc (not generated by glasew).".into()),
                        ..empty_custom_task(CustomTaskKind::Noop)
                    },
                );
            }
        }
        "loom" => {
            if let Some(block) = block {
                apply_loom_block(project, block, env)?;
            }
        }
        "base" => {
            if let Some(block) = block {
                for stmt in &block.stmts {
                    if let Stmt::Assign { target, value, .. } = stmt {
                        if let Some(p) = target.static_path() {
                            if p == ["archivesName"] {
                                let v = eval_in(project, env, value)?.stringify();
                                if !v.is_empty() {
                                    project.jar.base_name = Some(v);
                                }
                            }
                        }
                    }
                }
            }
        }
        _ => {
            if let Some(rest) = label.strip_prefix("sourceSets.") {
                let segments: Vec<String> = rest.split('.').map(|s| s.to_string()).collect();
                apply_source_sets_path_call(project, &segments, args, block, env)?;
            } else if let Some(block) = block {
                util::info(format!(
                    "glasew: ignoring unsupported block '{}' in project {}",
                    label, project.path
                ));
                let _ = block;
            }
        }
    }
    Ok(())
}

fn eval_first_value(project: &mut Project, env: &ApplyEnv, args: &[Expr]) -> Result<Option<Value>> {
    match args.first() {
        Some(arg) => Ok(Some(eval_in(project, env, arg)?)),
        None => Ok(None),
    }
}

fn eval_first_string(
    project: &mut Project,
    env: &ApplyEnv,
    args: &[Expr],
) -> Result<Option<String>> {
    Ok(eval_first_value(project, env, args)?.map(|v| v.stringify()))
}

// ---------------------------------------------------------------------------
// Plugins
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct PluginDecl {
    id: String,
    version: Option<String>,
    apply: bool,
}

fn apply_configurations_block(
    project: &mut Project,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<()> {
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call {
            callee,
            block: Some(inner),
            ..
        }) = stmt
        else {
            continue;
        };
        let Some(path) = callee.static_path() else {
            continue;
        };
        if path.len() != 1 {
            continue;
        }
        let config_name = path[0].clone();
        for inner_stmt in &inner.stmts {
            match inner_stmt {
                Stmt::Assign { target, value, .. } => {
                    if target.static_path().as_deref() == Some(&["transitive".to_string()]) {
                        let v = eval_in(project, env, value)?;
                        let transitive = v.as_bool().unwrap_or_else(|| v.truthy());
                        project
                            .configuration_transitive
                            .insert(config_name.clone(), transitive);
                    }
                }
                Stmt::Expr(Expr::Call { callee, args, .. }) => {
                    let Some(path) = callee.static_path() else {
                        continue;
                    };
                    if path.last().map(|s| s == "extendsFrom").unwrap_or(false) {
                        let mut parents = Vec::new();
                        for arg in args {
                            collect_expr_names(project, env, arg, &mut parents)?;
                        }
                        for parent in parents {
                            let entry = project
                                .configuration_extends
                                .entry(config_name.clone())
                                .or_default();
                            if !entry.contains(&parent) {
                                entry.push(parent);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn collect_expr_names(
    project: &mut Project,
    env: &ApplyEnv,
    expr: &Expr,
    out: &mut Vec<String>,
) -> Result<()> {
    match expr {
        Expr::Ident(name) => out.push(name.clone()),
        Expr::Str { value, .. } => out.push(value.clone()),
        Expr::List(items) => {
            for item in items {
                collect_expr_names(project, env, item, out)?;
            }
        }
        _ => {
            let value = eval_in(project, env, expr)?;
            flatten_strings(value, out);
        }
    }
    Ok(())
}

fn apply_buildscript_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call {
            callee,
            block: Some(inner),
            ..
        }) = stmt
        else {
            continue;
        };
        if callee.static_path().as_deref() != Some(&["dependencies".to_string()]) {
            continue;
        }
        for dep_stmt in &inner.stmts {
            let Stmt::Expr(Expr::Call { callee, args, .. }) = dep_stmt else {
                continue;
            };
            let Some(path) = callee.static_path() else {
                continue;
            };
            if path.last().map(|s| s == "classpath").unwrap_or(false) {
                for arg in args {
                    let mut values = Vec::new();
                    flatten_strings(eval_in(project, env, arg)?, &mut values);
                    for value in values {
                        if !value.trim().is_empty()
                            && !project.buildscript_dependencies.contains(&value)
                        {
                            project.buildscript_dependencies.push(value);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn apply_plugins_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    let mut decls: Vec<PluginDecl> = Vec::new();
    for stmt in &block.stmts {
        let Stmt::Expr(expr) = stmt else {
            continue;
        };
        // Support `id 'x'` followed by a separate `version '1.0'` statement.
        if let Expr::Call { callee, args, .. } = expr {
            if callee.static_path().as_deref() == Some(&["version".to_string()]) {
                if let Some(last) = decls.last_mut() {
                    if let Some(v) = eval_first_value(project, env, args)? {
                        last.version = Some(v.stringify());
                    }
                }
                continue;
            }
        }
        if let Some(decl) = extract_plugin_decl(project, env, expr)? {
            decls.push(decl);
        }
    }
    for decl in decls {
        apply_plugin(project, &decl.id, decl.version.as_deref(), decl.apply, env)?;
    }
    Ok(())
}

fn extract_plugin_decl(
    project: &mut Project,
    env: &ApplyEnv,
    expr: &Expr,
) -> Result<Option<PluginDecl>> {
    match expr {
        Expr::Ident(name) => {
            if name == "version" || name == "apply" {
                Ok(None)
            } else {
                Ok(Some(PluginDecl {
                    id: name.clone(),
                    version: None,
                    apply: true,
                }))
            }
        }
        Expr::Call { callee, args, .. } => {
            let Some(path) = callee.static_path() else {
                return Ok(None);
            };
            match path.join(".").as_str() {
                "id" => {
                    let Some(id) = eval_first_string(project, env, args)? else {
                        return Ok(None);
                    };
                    Ok(Some(PluginDecl {
                        id,
                        version: None,
                        apply: true,
                    }))
                }
                "kotlin" => {
                    let Some(arg) = eval_first_string(project, env, args)? else {
                        return Ok(None);
                    };
                    let id = if arg.starts_with("org.jetbrains.kotlin.") {
                        arg
                    } else {
                        format!("org.jetbrains.kotlin.{}", arg)
                    };
                    Ok(Some(PluginDecl {
                        id,
                        version: None,
                        apply: true,
                    }))
                }
                "alias" => {
                    let Some(value) = eval_first_value(project, env, args)? else {
                        return Ok(None);
                    };
                    match value {
                        Value::Plugin { id, version, apply } => {
                            Ok(Some(PluginDecl { id, version, apply }))
                        }
                        other => bail!(
                            "alias(...) expects a version catalog plugin alias, got '{}'",
                            other.stringify()
                        ),
                    }
                }
                _ => Ok(None),
            }
        }
        Expr::Keyword {
            receiver,
            keyword,
            args,
        } => {
            let mut decl = match extract_plugin_decl(project, env, receiver)? {
                Some(d) => d,
                None => return Ok(None),
            };
            match keyword.as_str() {
                "version" => {
                    if let Some(v) = eval_first_value(project, env, args)? {
                        decl.version = Some(v.stringify());
                    }
                }
                "apply" => {
                    if let Some(v) = eval_first_value(project, env, args)? {
                        decl.apply = v.as_bool().unwrap_or(true);
                    }
                }
                _ => {}
            }
            Ok(Some(decl))
        }
        _ => Ok(None),
    }
}

fn apply_plugin(
    project: &mut Project,
    raw_id: &str,
    version: Option<&str>,
    apply: bool,
    _env: &ApplyEnv,
) -> Result<()> {
    let id = raw_id.trim();
    if let Some(version) = version {
        project
            .plugin_versions
            .entry(id.to_string())
            .or_insert_with(|| version.to_string());
    }
    if !apply {
        return Ok(());
    }
    if id.starts_with("com.android.") {
        bail!(
            "Android project builds are explicitly not supported by glasew (plugin '{}').\nOnly Java/JVM and Minecraft/Fabric Loom projects are supported.",
            id
        );
    }
    let unsupported = |msg: String| -> Result<()> { bail!("{}", msg) };
    match id {
        "fabric-loom" | "net.fabricmc.fabric-loom" => {
            project.plugins.insert("fabric-loom".to_string());
            project.plugins.insert("java".to_string());
            if let Some(version) = version {
                project.loom_version = Some(version.to_string());
            }
            project
                .loom_runs
                .entry("runClient".to_string())
                .or_insert_with(|| LoomRunConfig {
                    kind: LoomRunKind::Client,
                    run_dir: Some("runs/client".to_string()),
                    ..Default::default()
                });
            project
                .loom_runs
                .entry("runServer".to_string())
                .or_insert_with(|| LoomRunConfig {
                    kind: LoomRunKind::Server,
                    run_dir: Some("runs/server".to_string()),
                    ..Default::default()
                });
        }
        "java"
        | "java-library"
        | "application"
        | "base"
        | "java-base"
        | "java-platform"
        | "maven-publish"
        | "idea"
        | "eclipse"
        | "signing"
        | "project-report"
        | "build-dashboard"
        | "help-tasks"
        | "jacoco"
        | "checkstyle"
        | "pmd"
        | "antlr"
        | "com.gradleup.shadow" => {
            project.plugins.insert(id.to_string());
            if id == "application" {
                project.plugins.insert("java".to_string());
            }
            if id == "java-library" {
                project.plugins.insert("java".to_string());
            }
        }
        "kotlin"
        | "kotlin-jvm"
        | "org.jetbrains.kotlin.jvm"
        | "org.jetbrains.kotlin.multiplatform"
        | "org.jetbrains.kotlin.android"
        | "org.jetbrains.kotlin.plugin.spring"
        | "org.jetbrains.kotlin.plugin.jpa"
        | "org.jetbrains.kotlin.plugin.serialization"
        | "scala"
        | "groovy"
        | "war"
        | "com.android.application"
        | "com.android.library"
        | "com.android.base" => {
            return unsupported(format!(
                "plugin '{}' is not supported by glasew: only Java/JVM and Minecraft/Fabric Loom projects are supported",
                id
            ));
        }
        other => {
            if other.starts_with("org.jetbrains.kotlin") || other.starts_with("com.android.") {
                return unsupported(format!(
                    "plugin '{}' is not supported by glasew: only Java/JVM and Minecraft/Fabric Loom projects are supported",
                    other
                ));
            }
            util::warn(format!(
                "plugin '{}' is not supported by glasew and will be ignored",
                other
            ));
        }
    }
    Ok(())
}

fn apply_legacy_apply(project: &mut Project, args: &[Expr], env: &mut ApplyEnv) -> Result<()> {
    for arg in args {
        let value = eval_in(project, env, arg)?;
        let maps: Vec<&Value> = match &value {
            Value::Map(_) => vec![&value],
            Value::List(items) => items
                .iter()
                .filter(|v| matches!(v, Value::Map(_)))
                .collect(),
            _ => Vec::new(),
        };
        for map in maps {
            if let Some(v) = map.map_get("plugin") {
                apply_plugin(project, &v.stringify(), None, true, env)?;
            }
            if let Some(v) = map.map_get("from") {
                let mut files = Vec::new();
                flatten_strings(v.clone(), &mut files);
                for file in files {
                    apply_external_script(project, &file, env)?;
                }
            }
        }
    }
    Ok(())
}

/// Handle Gradle's `apply from: 'other.gradle'` (and Kotlin's
/// `apply(from = "other.gradle.kts")`).
fn apply_external_script(project: &mut Project, raw: &str, env: &mut ApplyEnv) -> Result<()> {
    if env.script_depth >= 8 {
        bail!("too many nested apply(from:) scripts (limit 8)");
    }
    let path = project.abs_path(Path::new(raw.trim()));
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read applied script {}", path.display()))?;
    let script = script::parse_script(&text)
        .with_context(|| format!("failed to parse applied script {}", path.display()))?;
    env.script_depth += 1;
    let result = apply_block_to_project(
        project,
        &Block {
            stmts: script.stmts,
        },
        env,
    );
    env.script_depth -= 1;
    result.with_context(|| format!("failed to evaluate applied script {}", path.display()))
}

// ---------------------------------------------------------------------------
// Repositories
// ---------------------------------------------------------------------------

fn parse_repositories_block(
    project: &mut Project,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<Vec<Repository>> {
    let mut repos: Vec<Repository> = Vec::new();
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call {
            callee,
            args,
            block,
        }) = stmt
        else {
            continue;
        };
        let Some(path) = callee.static_path() else {
            continue;
        };
        if path.len() != 1 {
            continue;
        }
        let name = path[0].as_str();
        let repo = match name {
            "mavenCentral" => Some(Repository::remote("https://repo.maven.apache.org/maven2/")),
            "google" => Some(Repository::remote(
                "https://dl.google.com/dl/android/maven2/",
            )),
            "gradlePluginPortal" => Some(Repository::remote("https://plugins.gradle.org/m2/")),
            "jitpack" => Some(Repository::remote("https://jitpack.io/")),
            "mavenLocal" => Some(Repository::local(&env.m2_repo)),
            "maven" => parse_maven_repo(project, args, block.as_ref(), env)?,
            "flatDir" => {
                util::warn("flatDir repositories are not supported and will be ignored");
                None
            }
            "ivy" => {
                util::warn("ivy repositories are not supported and will be ignored");
                None
            }
            _ => None,
        };
        if let Some(repo) = repo {
            if !repos.iter().any(|r| r.url == repo.url) {
                repos.push(repo);
            }
        }
    }
    Ok(repos)
}

fn parse_maven_repo(
    project: &mut Project,
    args: &[Expr],
    block: Option<&Block>,
    env: &mut ApplyEnv,
) -> Result<Option<Repository>> {
    let mut url_value: Option<Value> = None;
    let mut credentials: Option<(String, String)> = None;
    let mut repo_name: Option<String> = None;

    for arg in args {
        let value = eval_in(project, env, arg)?;
        match value {
            Value::Map(_) => {
                if let Some(v) = value.map_get("url") {
                    url_value = Some(v.clone());
                }
                if let Some(v) = value.map_get("name") {
                    repo_name = Some(v.stringify());
                }
            }
            Value::Null => {}
            other => url_value = Some(other),
        }
    }

    if let Some(block) = block {
        for stmt in &block.stmts {
            match stmt {
                Stmt::Assign { target, value, .. } => {
                    if let Some(p) = target.static_path() {
                        match p.last().map(|s| s.as_str()) {
                            Some("url") => url_value = Some(eval_in(project, env, value)?),
                            Some("name") => {
                                repo_name = Some(eval_in(project, env, value)?.stringify())
                            }
                            _ => {}
                        }
                    }
                }
                Stmt::Expr(Expr::Call {
                    callee,
                    args,
                    block,
                }) => {
                    let Some(p) = callee.static_path() else {
                        continue;
                    };
                    match p.join(".").as_str() {
                        "url" | "setUrl" => {
                            if let Some(v) = eval_first_value(project, env, args)? {
                                url_value = Some(v);
                            }
                        }
                        "name" | "setName" => {
                            if let Some(v) = eval_first_value(project, env, args)? {
                                repo_name = Some(v.stringify());
                            }
                        }
                        "credentials" => {
                            if let Some(b) = block {
                                credentials = parse_credentials_block(project, b, env)?;
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    let Some(url_value) = url_value else {
        util::warn(format!(
            "maven repository without a url in project {} will be ignored",
            project.path
        ));
        return Ok(None);
    };
    let mut repo = match &url_value {
        Value::File(path) => Repository::local(path),
        other => {
            let raw = other.stringify();
            let raw = raw.trim();
            if raw.starts_with("http://")
                || raw.starts_with("https://")
                || raw.starts_with("file://")
            {
                if raw.starts_with("file://") {
                    let path = file_url_to_path(raw).unwrap_or_else(|| PathBuf::from(raw));
                    Repository::local(&path)
                } else {
                    Repository::remote(raw)
                }
            } else if raw.is_empty() {
                util::warn("maven repository with an empty url will be ignored");
                return Ok(None);
            } else {
                let path = project.abs_path(Path::new(raw));
                Repository::local(&path)
            }
        }
    };
    repo.name = repo_name;
    repo.credentials = credentials;
    Ok(Some(repo))
}

fn parse_credentials_block(
    project: &mut Project,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<Option<(String, String)>> {
    let mut username: Option<String> = None;
    let mut password: Option<String> = None;
    for stmt in &block.stmts {
        if let Stmt::Assign { target, value, .. } = stmt {
            if let Some(path) = target.static_path() {
                match path.last().map(|s| s.as_str()) {
                    Some("username") => username = Some(eval_in(project, env, value)?.stringify()),
                    Some("password") => password = Some(eval_in(project, env, value)?.stringify()),
                    _ => {}
                }
            }
        }
    }
    match (username, password) {
        (Some(u), Some(p)) => Ok(Some((u, p))),
        _ => {
            util::warn(format!(
                "repository credentials in project {} need both username and password",
                project.path
            ));
            Ok(None)
        }
    }
}

// ---------------------------------------------------------------------------
// Dependencies and constraints
// ---------------------------------------------------------------------------

fn apply_dependencies_block(
    project: &mut Project,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<()> {
    for stmt in &block.stmts {
        if let Stmt::Assign { target, op, value } = stmt {
            apply_assignment(project, target, *op, value, env)?;
            continue;
        }
        if let Stmt::Throw(expr) = stmt {
            let message = throw_message(expr, |e| eval_in(project, env, e))?;
            bail!("{}", message);
        }
        // Conditional dependencies (`if (file(jar).isFile()) { compileOnly ... }`)
        // are evaluated recursively inside the dependencies block.
        if let Stmt::If {
            cond,
            then_block,
            else_block,
        } = stmt
        {
            let condition = eval_in(project, env, cond)?;
            if condition.truthy() {
                apply_dependencies_block(project, then_block, env)?;
            } else if let Some(else_block) = else_block {
                apply_dependencies_block(project, else_block, env)?;
            }
            continue;
        }
        let Stmt::Expr(Expr::Call {
            callee,
            args,
            block: dep_block,
        }) = stmt
        else {
            continue;
        };
        let Some(path) = callee.static_path() else {
            continue;
        };
        if path.as_slice() == ["constraints"] {
            if let Some(block) = dep_block {
                apply_constraints_block(project, block, env)?;
            }
            continue;
        }
        let (config, value_args): (String, &[Expr]) = if path.join(".") == "add" {
            let Some(first) = args.first() else {
                continue;
            };
            let config = eval_in(project, env, first)?.stringify();
            (config, &args[1..])
        } else if path.len() == 1 {
            (path[0].clone(), args.as_slice())
        } else {
            continue;
        };
        if config.is_empty() {
            continue;
        }
        let mut values = Vec::new();
        for arg in value_args {
            values.push(eval_in(project, env, arg)?);
        }
        let (exclusions, transitive) = match dep_block {
            Some(b) => parse_dependency_block(project, b, env)?,
            None => (Vec::new(), true),
        };
        let mut entries = Vec::new();
        for value in values {
            collect_dependency_entries(value, &config, &mut entries)?;
        }
        for mut entry in entries {
            entry.exclusions = exclusions.clone();
            entry.transitive = transitive && entry.transitive;
            project.dependencies.push(entry);
        }
    }
    Ok(())
}

fn collect_dependency_entries(
    value: Value,
    config: &str,
    out: &mut Vec<DependencyEntry>,
) -> Result<()> {
    match value {
        Value::Null => {}
        Value::Str(notation) => {
            let notation = notation.trim();
            if notation.is_empty() {
                return Ok(());
            }
            let coord = parse_module_notation(notation)?;
            out.push(DependencyEntry {
                config: config.to_string(),
                kind: DepKind::Module(coord),
                exclusions: Vec::new(),
                transitive: true,
                platform: false,
                enforced_platform: false,
                reason: None,
            });
        }
        Value::Platform { notation, enforced } => {
            let coord = parse_module_notation(&notation)?;
            out.push(DependencyEntry {
                config: config.to_string(),
                kind: DepKind::Module(coord),
                exclusions: Vec::new(),
                transitive: true,
                platform: true,
                enforced_platform: enforced,
                reason: None,
            });
        }
        Value::ProjectRef(path) => {
            out.push(DependencyEntry {
                config: config.to_string(),
                kind: DepKind::Project { path },
                exclusions: Vec::new(),
                transitive: true,
                platform: false,
                enforced_platform: false,
                reason: None,
            });
        }
        Value::File(path) => {
            out.push(DependencyEntry {
                config: config.to_string(),
                kind: DepKind::Files(vec![path]),
                exclusions: Vec::new(),
                transitive: true,
                platform: false,
                enforced_platform: false,
                reason: None,
            });
        }
        Value::Files(paths) => {
            out.push(DependencyEntry {
                config: config.to_string(),
                kind: DepKind::Files(paths),
                exclusions: Vec::new(),
                transitive: true,
                platform: false,
                enforced_platform: false,
                reason: None,
            });
        }
        Value::List(items) => {
            for item in items {
                collect_dependency_entries(item, config, out)?;
            }
        }
        Value::Map(_) => {
            let map = value;
            if let Some(path) = map.map_get("path") {
                out.push(DependencyEntry {
                    config: config.to_string(),
                    kind: DepKind::Project {
                        path: normalize_project_path(&path.stringify()),
                    },
                    exclusions: Vec::new(),
                    transitive: true,
                    platform: false,
                    enforced_platform: false,
                    reason: None,
                });
                return Ok(());
            }
            let module_part = map.map_get("module").map(|v| v.stringify());
            let (group, name) = if let Some(module) = module_part {
                let Some((g, a)) = module.split_once(':') else {
                    bail!("invalid dependency module '{}'", module);
                };
                (g.to_string(), a.to_string())
            } else {
                let group = map.map_get("group").map(|v| v.stringify());
                let name = map.map_get("name").map(|v| v.stringify());
                match (group, name) {
                    (Some(g), Some(n)) if !g.is_empty() && !n.is_empty() => (g, n),
                    _ => bail!("unsupported dependency map '{}'", map.stringify()),
                }
            };
            let version = map
                .map_get("version")
                .map(|v| v.stringify())
                .filter(|s| !s.is_empty());
            let classifier = map
                .map_get("classifier")
                .map(|v| v.stringify())
                .filter(|s| !s.is_empty());
            let ext = map
                .map_get("ext")
                .or_else(|| map.map_get("type"))
                .map(|v| v.stringify())
                .filter(|s| !s.is_empty());
            let enforced = map
                .map_get("enforcedPlatform")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let platform = map
                .map_get("platform")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || enforced;
            let mut entry = DependencyEntry {
                config: config.to_string(),
                kind: DepKind::Module(Coord {
                    module: ModuleId::new(group, name),
                    version,
                    classifier,
                    ext,
                }),
                exclusions: Vec::new(),
                transitive: true,
                platform,
                enforced_platform: enforced,
                reason: None,
            };
            if let Some(reason) = map.map_get("because") {
                entry.reason = Some(reason.stringify());
            }
            out.push(entry);
        }
        Value::Plugin { .. } => {
            bail!("a version catalog plugin alias cannot be used as a dependency");
        }
        Value::Bool(_) | Value::Num(_) | Value::Unknown(_) | Value::Regex(_) | Value::Match(_) => {
            // An unresolved expression is usually an ignored Gradle feature;
            // fail loudly because silently dropping a dependency is dangerous.
            let s = value.stringify();
            bail!("could not understand dependency expression '{}'", s);
        }
    }
    Ok(())
}

fn parse_dependency_block(
    project: &mut Project,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<(Vec<Exclusion>, bool)> {
    let mut exclusions = Vec::new();
    let mut transitive = true;
    for stmt in &block.stmts {
        match stmt {
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    if path == ["transitive"] || path == ["isTransitive"] {
                        if let Some(b) = eval_in(project, env, value)?.as_bool() {
                            transitive = b;
                        }
                    }
                }
            }
            Stmt::Expr(Expr::Call { callee, args, .. }) => {
                let Some(path) = callee.static_path() else {
                    continue;
                };
                if path.len() != 1 || path[0] != "exclude" {
                    continue;
                }
                for arg in args {
                    let value = eval_in(project, env, arg)?;
                    collect_exclusions(&value, &mut exclusions);
                }
            }
            _ => {}
        }
    }
    Ok((exclusions, transitive))
}

fn collect_exclusions(value: &Value, out: &mut Vec<Exclusion>) {
    match value {
        Value::Map(_) => {
            let group = value
                .map_get("group")
                .map(|v| v.stringify())
                .filter(|s| !s.is_empty());
            let module = value
                .map_get("module")
                .map(|v| v.stringify())
                .filter(|s| !s.is_empty());
            if group.is_some() || module.is_some() {
                out.push(Exclusion { group, module });
            }
        }
        Value::List(items) => {
            for item in items {
                collect_exclusions(item, out);
            }
        }
        Value::Str(s) => {
            let s = s.trim();
            if s.is_empty() {
                return;
            }
            if let Some((g, m)) = s.split_once(':') {
                out.push(Exclusion {
                    group: if g.is_empty() {
                        None
                    } else {
                        Some(g.to_string())
                    },
                    module: if m.is_empty() {
                        None
                    } else {
                        Some(m.to_string())
                    },
                });
            } else {
                out.push(Exclusion {
                    group: None,
                    module: Some(s.to_string()),
                });
            }
        }
        _ => {}
    }
}

fn apply_constraints_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call { callee, args, .. }) = stmt else {
            continue;
        };
        let Some(path) = callee.static_path() else {
            continue;
        };
        let (config, value_args): (String, &[Expr]) = if path.join(".") == "add" {
            let Some(first) = args.first() else {
                continue;
            };
            (eval_in(project, env, first)?.stringify(), &args[1..])
        } else if path.len() == 1 {
            (path[0].clone(), args.as_slice())
        } else {
            continue;
        };
        for arg in value_args {
            let value = eval_in(project, env, arg)?;
            let mut strings = Vec::new();
            flatten_strings(value, &mut strings);
            for s in strings {
                let coord = parse_module_notation(&s)
                    .with_context(|| format!("invalid dependency constraint '{}'", s))?;
                let Some(version) = coord.version else {
                    continue;
                };
                project.constraints.push(ConstraintEntry {
                    config: config.clone(),
                    module: coord.module,
                    version,
                });
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Java, application, jar, test and compiler configuration
// ---------------------------------------------------------------------------

fn set_java_property(project: &mut Project, rest: &[String], value: &Value) {
    match rest {
        [prop] if prop == "sourceCompatibility" => {
            project.java.source_compatibility = parse_java_version(value);
        }
        [prop] if prop == "targetCompatibility" => {
            project.java.target_compatibility = parse_java_version(value);
        }
        [a, b] if a == "toolchain" && b == "languageVersion" => {
            project.java.toolchain = parse_java_version(value);
        }
        _ => {}
    }
}

fn apply_java_stmt(project: &mut Project, stmt: &Stmt, env: &mut ApplyEnv) -> Result<()> {
    match stmt {
        Stmt::Assign { target, value, .. } => {
            if let Some(path) = target.static_path() {
                let value = eval_in(project, env, value)?;
                set_java_property(project, &path, &value);
            }
        }
        Stmt::Expr(Expr::Call {
            callee,
            args,
            block,
        }) => {
            let Some(path) = callee.static_path() else {
                return Ok(());
            };
            match path.join(".").as_str() {
                "toolchain" => {
                    if let Some(block) = block {
                        for stmt in &block.stmts {
                            match stmt {
                                Stmt::Assign { target, value, .. } => {
                                    if let Some(p) = target.static_path() {
                                        if p == ["languageVersion"] {
                                            let v = eval_in(project, env, value)?;
                                            project.java.toolchain = parse_java_version(&v);
                                        }
                                    }
                                }
                                Stmt::Expr(Expr::Call { callee, args, .. }) => {
                                    if let Some(p) = callee.static_path() {
                                        if p == ["languageVersion", "set"] {
                                            if let Some(v) = eval_first_value(project, env, args)? {
                                                project.java.toolchain = parse_java_version(&v);
                                            }
                                        } else if p == ["languageVersion"] {
                                            if let Some(v) = eval_first_value(project, env, args)? {
                                                project.java.toolchain = parse_java_version(&v);
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                "sourceCompatibility" => {
                    if let Some(v) = eval_first_value(project, env, args)? {
                        project.java.source_compatibility = parse_java_version(&v);
                    }
                }
                "targetCompatibility" => {
                    if let Some(v) = eval_first_value(project, env, args)? {
                        project.java.target_compatibility = parse_java_version(&v);
                    }
                }
                "toolchain.languageVersion.set" => {
                    if let Some(v) = eval_first_value(project, env, args)? {
                        project.java.toolchain = parse_java_version(&v);
                    }
                }
                "withSourcesJar" => {
                    project.java.with_sources_jar = true;
                }
                _ => {}
            }
        }
        _ => {}
    }
    Ok(())
}

fn apply_application_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    let value = eval_in(project, env, value)?;
                    apply_application_property(project, &path, value);
                }
            }
            Stmt::Expr(Expr::Call { callee, args, .. }) => {
                if let Some(path) = callee.static_path() {
                    if let Some(v) = eval_first_value(project, env, args)? {
                        let prop = match path.join(".").as_str() {
                            "mainClass.set" => vec!["mainClass".to_string()],
                            "applicationName.set" => vec!["applicationName".to_string()],
                            "applicationDefaultJvmArgs.set" | "applicationDefaultJvmArgs" => {
                                vec!["applicationDefaultJvmArgs".to_string()]
                            }
                            _ => path,
                        };
                        apply_application_property(project, &prop, v);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn apply_application_property(project: &mut Project, path: &[String], value: Value) {
    match path {
        [prop] if prop == "mainClass" || prop == "mainClassName" => {
            let s = value.stringify();
            project.application.main_class = if s.is_empty() { None } else { Some(s) };
        }
        [prop] if prop == "applicationName" => {
            let s = value.stringify();
            project.application.application_name = if s.is_empty() { None } else { Some(s) };
        }
        [prop] if prop == "applicationDefaultJvmArgs" => {
            let mut args = Vec::new();
            flatten_strings(value, &mut args);
            project.application.default_jvm_args = args;
        }
        _ => {}
    }
}

fn apply_jar_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    if path == ["duplicatesStrategy"] {
                        let v = eval_in(project, env, value)?.stringify();
                        if v.to_ascii_uppercase().contains("EXCLUDE") {
                            project.jar.duplicates_exclude = true;
                        }
                        continue;
                    }
                    let value = eval_in(project, env, value)?;
                    if path.as_slice() == ["enabled"] {
                        project.jar_enabled = value.truthy();
                    } else {
                        apply_jar_property(project, &path, value);
                    }
                }
            }
            Stmt::Expr(Expr::Call {
                callee,
                args,
                block,
            }) => {
                let Some(path) = callee.static_path() else {
                    continue;
                };
                let joined = path.join(".");
                match joined.as_str() {
                    "manifest" => {
                        if let Some(block) = block {
                            apply_manifest_block(project, block, env)?;
                        }
                    }
                    "manifest.attributes" | "attributes" => {
                        for arg in args {
                            let value = eval_in(project, env, arg)?;
                            collect_manifest_attributes(&value, &mut project.jar.manifest);
                        }
                    }
                    "from" => {
                        let mut deps = Vec::new();
                        if let Some(spec) =
                            parse_copy_source_spec(project, env, args, block.as_ref(), &mut deps)?
                        {
                            project.jar.extra_sources.push(spec);
                        }
                    }
                    "include" => {
                        let mut patterns = Vec::new();
                        for arg in args {
                            flatten_strings(eval_in(project, env, arg)?, &mut patterns);
                        }
                        project.jar.includes.extend(patterns);
                    }
                    "exclude" => {
                        let mut patterns = Vec::new();
                        for arg in args {
                            flatten_strings(eval_in(project, env, arg)?, &mut patterns);
                        }
                        project.jar.excludes.extend(patterns);
                    }
                    "duplicatesStrategy" => {
                        if let Some(v) = eval_first_value(project, env, args)? {
                            if v.stringify().to_ascii_uppercase().contains("EXCLUDE") {
                                project.jar.duplicates_exclude = true;
                            }
                        }
                    }
                    _ => {
                        if args.len() == 1 {
                            if let Some(v) = eval_first_value(project, env, args)? {
                                let prop = match joined.as_str() {
                                    "archiveBaseName.set" => vec!["archiveBaseName".to_string()],
                                    "archiveVersion.set" => vec!["archiveVersion".to_string()],
                                    "archiveFileName.set" => vec!["archiveFileName".to_string()],
                                    "destinationDirectory.set" => {
                                        vec!["destinationDirectory".to_string()]
                                    }
                                    _ => path,
                                };
                                apply_jar_property(project, &prop, v);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn apply_jar_property(project: &mut Project, path: &[String], value: Value) {
    match path.first().map(|s| s.as_str()) {
        Some("archiveBaseName") => {
            let s = value.stringify();
            project.jar.base_name = if s.is_empty() { None } else { Some(s) };
        }
        Some("archiveVersion") => {
            let s = value.stringify();
            project.jar.version = if s.is_empty() { None } else { Some(s) };
        }
        Some("archiveFileName") => {
            let s = value.stringify();
            project.jar.file_name = if s.is_empty() { None } else { Some(s) };
        }
        Some("destinationDirectory") => match value {
            Value::Null => {}
            Value::File(p) => project.jar.destination_dir = Some(p),
            other => {
                let s = other.stringify();
                if !s.is_empty() {
                    project.jar.destination_dir = Some(PathBuf::from(s));
                }
            }
        },
        _ => {}
    }
}

fn apply_manifest_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Expr(Expr::Call { callee, args, .. }) => {
                if let Some(path) = callee.static_path() {
                    let joined = path.join(".");
                    if joined == "attributes" || joined == "manifest.attributes" {
                        for arg in args {
                            let value = eval_in(project, env, arg)?;
                            collect_manifest_attributes(&value, &mut project.jar.manifest);
                        }
                    }
                }
            }
            // Kotlin DSL: manifest { attributes["Main-Class"] = mainClass }
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    let attr_key = if path.first().map(|s| s == "attributes").unwrap_or(false)
                        && path.len() >= 2
                    {
                        Some(path[1..].join("."))
                    } else if path.len() >= 3 && path[0] == "manifest" && path[1] == "attributes" {
                        Some(path[2..].join("."))
                    } else {
                        None
                    };
                    if let Some(key) = attr_key {
                        let v = eval_in(project, env, value)?;
                        project.jar.manifest.insert(key, v.stringify());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn collect_manifest_attributes(value: &Value, out: &mut BTreeMap<String, String>) {
    match value {
        Value::Map(items) => {
            for (k, v) in items {
                out.insert(k.clone(), v.stringify());
            }
        }
        Value::List(items) => {
            for item in items {
                collect_manifest_attributes(item, out);
            }
        }
        _ => {}
    }
}

fn apply_compile_block(
    project: &mut Project,
    test: bool,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<()> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    let value = eval_in(project, env, value)?;
                    let target_opts = if test {
                        &mut project.compile_test
                    } else {
                        &mut project.compile_main
                    };
                    apply_compile_property(target_opts, &path, value);
                }
            }
            Stmt::Expr(Expr::Call {
                callee,
                args,
                block,
            }) => {
                let Some(path) = callee.static_path() else {
                    continue;
                };
                let joined = path.join(".");
                if joined == "options" {
                    if let Some(block) = block {
                        // options { release = 17; encoding = 'UTF-8' }
                        for inner in &block.stmts {
                            match inner {
                                Stmt::Assign { target, value, .. } => {
                                    if let Some(p) = target.static_path() {
                                        let v = eval_in(project, env, value)?;
                                        let target_opts = if test {
                                            &mut project.compile_test
                                        } else {
                                            &mut project.compile_main
                                        };
                                        apply_compile_property(target_opts, &p, v);
                                    }
                                }
                                Stmt::Expr(Expr::Call { callee, args, .. }) => {
                                    if let Some(p) = callee.static_path() {
                                        let mut full = vec!["options".to_string()];
                                        full.extend(p);
                                        if let Some(v) = eval_first_value(project, env, args)? {
                                            let target_opts = if test {
                                                &mut project.compile_test
                                            } else {
                                                &mut project.compile_main
                                            };
                                            apply_compile_property(target_opts, &full, v);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    continue;
                }
                let mut full = path.clone();
                if args.len() == 1
                    && (joined.ends_with(".set")
                        || joined.ends_with(".add")
                        || joined.ends_with(".addAll"))
                {
                    if joined.ends_with(".set") {
                        full.pop();
                    } else if joined.ends_with(".add") || joined.ends_with(".addAll") {
                        full.pop();
                    }
                    if let Some(v) = eval_first_value(project, env, args)? {
                        let target_opts = if test {
                            &mut project.compile_test
                        } else {
                            &mut project.compile_main
                        };
                        apply_compile_property(target_opts, &full, v);
                    }
                } else if !args.is_empty()
                    && (joined == "options.compilerArgs" || joined == "compilerArgs")
                {
                    let mut values = Vec::new();
                    for arg in args {
                        flatten_strings(eval_in(project, env, arg)?, &mut values);
                    }
                    let target_opts = if test {
                        &mut project.compile_test
                    } else {
                        &mut project.compile_main
                    };
                    target_opts.extra_args.extend(values);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn apply_compile_property(opts: &mut CompileOptions, path: &[String], value: Value) {
    let rest: &[String] = if path.first().map(|s| s == "options").unwrap_or(false) {
        &path[1..]
    } else {
        path
    };
    match rest.first().map(|s| s.as_str()) {
        Some("release") => {
            if let Some(n) = value.as_num() {
                opts.release = Some(n as u32);
            }
        }
        Some("encoding") => {
            let s = value.stringify();
            if !s.is_empty() {
                opts.encoding = Some(s);
            }
        }
        Some("debug") => {
            opts.debug = Some(value.as_bool().unwrap_or_else(|| value.truthy()));
        }
        Some("compilerArgs") => {
            let mut args = Vec::new();
            flatten_strings(value, &mut args);
            opts.extra_args = args;
        }
        _ => {}
    }
}

fn apply_test_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    let v = eval_in(project, env, value)?;
                    apply_test_property(project, &path, v);
                }
            }
            Stmt::Expr(Expr::Call { callee, args, .. }) => {
                let Some(path) = callee.static_path() else {
                    continue;
                };
                match path.join(".").as_str() {
                    "useJUnitPlatform" => project.test.framework = TestFramework::JUnitPlatform,
                    "useJUnit" => project.test.framework = TestFramework::JUnit4,
                    "useTestNG" => bail!("TestNG is not supported by glasew"),
                    "systemProperty" => {
                        let mut values = Vec::new();
                        for arg in args {
                            values.push(eval_in(project, env, arg)?.stringify());
                        }
                        if values.len() >= 2 {
                            project
                                .test
                                .system_props
                                .insert(values[0].clone(), values[1].clone());
                        }
                    }
                    "environment" => {
                        let mut values = Vec::new();
                        for arg in args {
                            values.push(eval_in(project, env, arg)?.stringify());
                        }
                        if values.len() >= 2 {
                            project
                                .test
                                .env
                                .insert(values[0].clone(), values[1].clone());
                        }
                    }
                    "jvmArgs" => {
                        let mut values = Vec::new();
                        for arg in args {
                            flatten_strings(eval_in(project, env, arg)?, &mut values);
                        }
                        project.test.jvm_args.extend(values);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn apply_test_property(project: &mut Project, path: &[String], value: Value) {
    match path.first().map(|s| s.as_str()) {
        Some("systemProperty") | Some("systemProperties") => {
            if let Value::Map(items) = value {
                for (k, v) in items {
                    project.test.system_props.insert(k, v.stringify());
                }
            }
        }
        Some("environment") => {
            if let Value::Map(items) = value {
                for (k, v) in items {
                    project.test.env.insert(k, v.stringify());
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Source sets
// ---------------------------------------------------------------------------

fn source_set_mut<'a>(project: &'a mut Project, name: &str) -> Option<&'a mut SourceSet> {
    match name {
        "main" => Some(&mut project.source_sets.main),
        "test" => Some(&mut project.source_sets.test),
        other => project.source_sets.extra.get_mut(other),
    }
}

fn ensure_source_set(project: &mut Project, name: &str) {
    if name == "main" || name == "test" {
        return;
    }
    project
        .source_sets
        .extra
        .entry(name.to_string())
        .or_insert_with(|| {
            SourceSet::new(
                &format!("src/{}/java", name),
                &format!("src/{}/resources", name),
            )
        });
}

fn value_to_paths(value: &Value) -> Vec<PathBuf> {
    let mut strings = Vec::new();
    flatten_strings(value.clone(), &mut strings);
    strings
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn apply_source_sets_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Expr(Expr::Ident(name)) => {
                ensure_source_set(project, name);
            }
            Stmt::Expr(Expr::Call {
                callee,
                args,
                block: Some(inner),
            }) => {
                if let Some(path) = callee.static_path() {
                    if path.len() == 1 {
                        ensure_source_set(project, &path[0]);
                        apply_source_set_block(project, &path[0], inner, env)?;
                    } else {
                        let _ = args;
                    }
                }
            }
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    if path
                        .first()
                        .map(|s| s.starts_with("main") || s.starts_with("test"))
                        .unwrap_or(false)
                    {
                        let v = eval_in(project, env, value)?;
                        apply_source_sets_assignment(project, &path, AssignOp::Assign, v);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn apply_source_set_block(
    project: &mut Project,
    set_name: &str,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<()> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Expr(Expr::Call {
                callee,
                args,
                block,
            }) => {
                let Some(path) = callee.static_path() else {
                    continue;
                };
                let joined = path.join(".");
                if (joined == "java" || joined == "resources") && block.is_some() {
                    let resources = joined == "resources";
                    apply_source_lang_block(
                        project,
                        set_name,
                        resources,
                        block.as_ref().unwrap(),
                        env,
                    )?;
                } else if path.len() == 3 {
                    // main.java.srcDirs(...)
                    let call_path: Vec<String> =
                        std::iter::once(set_name.to_string()).chain(path).collect();
                    apply_source_sets_path_call(project, &call_path, args, block.as_ref(), env)?;
                } else if path.len() == 2 {
                    let call_path: Vec<String> =
                        std::iter::once(set_name.to_string()).chain(path).collect();
                    apply_source_sets_path_call(project, &call_path, args, block.as_ref(), env)?;
                }
            }
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    let v = eval_in(project, env, value)?;
                    let full: Vec<String> =
                        std::iter::once(set_name.to_string()).chain(path).collect();
                    apply_source_sets_assignment(project, &full, AssignOp::Assign, v);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn apply_source_lang_block(
    project: &mut Project,
    set_name: &str,
    resources: bool,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<()> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    let v = eval_in(project, env, value)?;
                    apply_source_lang_action(project, set_name, resources, &path, &v, false);
                }
            }
            Stmt::Expr(Expr::Call { callee, args, .. }) => {
                let Some(path) = callee.static_path() else {
                    continue;
                };
                let mut values = Vec::new();
                for arg in args {
                    values.push(eval_in(project, env, arg)?);
                }
                for v in values {
                    apply_source_lang_action(project, set_name, resources, &path, &v, true);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn apply_source_lang_action(
    project: &mut Project,
    set_name: &str,
    resources: bool,
    action_path: &[String],
    value: &Value,
    is_call: bool,
) {
    let Some(set) = source_set_mut(project, set_name) else {
        return;
    };
    let action = action_path.join(".");
    match action.as_str() {
        "srcDirs" | "setSrcDirs" => {
            let paths = value_to_paths(value);
            if resources {
                set.resource_dirs = paths;
            } else {
                set.java_dirs = paths;
            }
        }
        "srcDir" | "srcDirs.add" => {
            if is_call {
                for p in value_to_paths(value) {
                    if resources {
                        if !set.resource_dirs.contains(&p) {
                            set.resource_dirs.push(p);
                        }
                    } else if !set.java_dirs.contains(&p) {
                        set.java_dirs.push(p);
                    }
                }
            }
        }
        "exclude" | "excludes" if resources => {
            let mut strings = Vec::new();
            flatten_strings(value.clone(), &mut strings);
            set.resource_excludes.extend(strings);
        }
        "include" | "includes" if resources => {
            let mut strings = Vec::new();
            flatten_strings(value.clone(), &mut strings);
            set.resource_includes.extend(strings);
        }
        _ => {}
    }
}

fn apply_source_sets_assignment(
    project: &mut Project,
    path: &[String],
    _op: AssignOp,
    value: Value,
) {
    if path.len() < 3 {
        return;
    }
    let set_name = path[0].as_str();
    let resources = match path[1].as_str() {
        "java" => false,
        "resources" => true,
        _ => return,
    };
    let action = &path[2..];
    apply_source_lang_action(project, set_name, resources, action, &value, false);
}

fn apply_source_sets_path_call(
    project: &mut Project,
    segments: &[String],
    args: &[Expr],
    block: Option<&Block>,
    env: &mut ApplyEnv,
) -> Result<()> {
    let Some(set_name) = segments.first().map(|s| s.as_str()) else {
        return Ok(());
    };
    if set_name != "main" && set_name != "test" {
        return Ok(());
    }
    match segments.len() {
        1 => {
            if let Some(block) = block {
                apply_source_set_block(project, set_name, block, env)?;
            }
        }
        2 if segments[1] == "java" || segments[1] == "resources" => {
            if let Some(block) = block {
                apply_source_lang_block(project, set_name, segments[1] == "resources", block, env)?;
            }
        }
        3 => {
            let resources = match segments[1].as_str() {
                "java" => false,
                "resources" => true,
                _ => return Ok(()),
            };
            let action = vec![segments[2].clone()];
            let mut values = Vec::new();
            for arg in args {
                values.push(eval_in(project, env, arg)?);
            }
            for v in values {
                apply_source_lang_action(project, set_name, resources, &action, &v, true);
            }
        }
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Task configuration blocks
// ---------------------------------------------------------------------------

fn dispatch_task_config(
    project: &mut Project,
    callee: &Expr,
    args: &[Expr],
    block: &Block,
    env: &mut ApplyEnv,
    _label_rest: &str,
) -> Result<bool> {
    if let Some(path) = callee.static_path() {
        let joined = path.join(".");
        if joined == "tasks" {
            apply_tasks_block(project, block, env)?;
            return Ok(true);
        }
        if joined.starts_with("tasks.") {
            let rest = &path[1..];
            return dispatch_task_path(project, rest, args, block, env);
        }
    }
    // tasks.named("test").configure { ... } / tasks.register("x", Copy).configure { ... }
    if let Expr::Member { object, name } = callee {
        if name == "configure" {
            if let Expr::Call {
                callee: inner,
                args: named_args,
                ..
            } = object.as_ref()
            {
                if let Some(path) = inner.static_path() {
                    let joined = path.join(".");
                    if joined == "tasks.named" || joined == "tasks.register" {
                        if let Some(name) = eval_first_string(project, env, named_args)? {
                            return dispatch_task_name(project, &name, block, env);
                        }
                    }
                }
            }
        }
    }
    // tasks.named("test") { ... } / tasks.register("test") { ... }
    if let Expr::Call {
        callee: inner,
        args: named_args,
        ..
    } = callee
    {
        if let Some(path) = inner.static_path() {
            let joined = path.join(".");
            if joined == "tasks.named" || joined == "tasks.register" {
                if let Some(name) = eval_first_string(project, env, named_args)? {
                    if joined == "tasks.register" && named_args.len() >= 2 {
                        let type_name = script::expr_label(&named_args[1]);
                        if register_custom_task(project, &name, &type_name, block, env)? {
                            return Ok(true);
                        }
                    }
                    if joined == "tasks.register" && named_args.len() == 1 {
                        if register_text_copy_task(project, &name, block, env)? {
                            return Ok(true);
                        }
                    }
                    return dispatch_task_name(project, &name, block, env);
                }
            }
        }
    }
    // tasks.withType(JavaCompile).configureEach { ... }
    if let Some(type_name) = task_type_from_callee(callee) {
        return dispatch_task_type(project, &type_name, block, env);
    }
    Ok(false)
}

fn dispatch_task_path(
    project: &mut Project,
    rest: &[String],
    args: &[Expr],
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<bool> {
    match rest {
        [one] if one == "named" || one == "register" => {
            if let Some(name) = eval_first_string(project, env, args)? {
                if one == "register" && args.len() >= 2 {
                    let type_name = script::expr_label(&args[1]);
                    if register_custom_task(project, &name, &type_name, block, env)? {
                        return Ok(true);
                    }
                }
                if one == "register" && args.len() == 1 {
                    if register_text_copy_task(project, &name, block, env)? {
                        return Ok(true);
                    }
                }
                return dispatch_task_name(project, &name, block, env);
            }
            Ok(true)
        }
        [one] => dispatch_task_name(project, one, block, env),
        [a, b, c] if a == "withType" && (b == "configureEach" || b == "all") => {
            let _ = c;
            Ok(false)
        }
        _ => Ok(false),
    }
}

fn dispatch_task_name(
    project: &mut Project,
    name: &str,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<bool> {
    match name {
        "test" => {
            apply_test_block(project, block, env)?;
            Ok(true)
        }
        "jar" => {
            apply_jar_block(project, block, env)?;
            Ok(true)
        }
        "compileJava" => {
            apply_compile_block(project, false, block, env)?;
            Ok(true)
        }
        "compileTestJava" => {
            apply_compile_block(project, true, block, env)?;
            Ok(true)
        }
        "processResources" => {
            apply_process_resources_block(project, block, env)?;
            Ok(true)
        }
        "sourcesJar" => {
            apply_sources_jar_block(project, block, env)?;
            Ok(true)
        }
        "run" | "processTestResources" | "classes" | "testClasses" => Ok(true),
        _ => Ok(false),
    }
}

fn dispatch_task_type(
    project: &mut Project,
    raw_type: &str,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<bool> {
    let type_name = raw_type
        .rsplit('.')
        .next()
        .unwrap_or(raw_type)
        .trim_matches('"');
    match type_name {
        "JavaCompile" => {
            apply_compile_block(project, false, block, env)?;
            apply_compile_block(project, true, block, env)?;
            Ok(true)
        }
        "Test" => {
            apply_test_block(project, block, env)?;
            Ok(true)
        }
        "Jar" => {
            apply_jar_block(project, block, env)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn with_type_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Typed { object, type_name } => {
            let path = object.static_path()?;
            if path.last().map(|s| s == "withType").unwrap_or(false) {
                Some(type_name.clone())
            } else {
                None
            }
        }
        Expr::Call { callee, args, .. } => {
            // tasks.withType<JavaCompile>()
            if let Expr::Typed { object, type_name } = callee.as_ref() {
                if object
                    .static_path()
                    .and_then(|p| p.last().cloned())
                    .map(|s| s == "withType")
                    .unwrap_or(false)
                {
                    return Some(type_name.clone());
                }
            }
            // tasks.withType(JavaCompile)
            if let Some(path) = callee.static_path() {
                if path.last().map(|s| s == "withType").unwrap_or(false) {
                    return args.first().map(script::expr_label);
                }
            }
            None
        }
        _ => None,
    }
}

fn task_type_from_callee(callee: &Expr) -> Option<String> {
    if let Some(t) = with_type_name(callee) {
        return Some(t);
    }
    // tasks.withType(...).configureEach { } arrives with the outer Call's
    // callee being a Member("configureEach") whose object is the withType
    // call.
    if let Expr::Member { object, name } = callee {
        if name == "configureEach" || name == "all" {
            return task_type_from_callee(object);
        }
        return None;
    }
    if let Expr::Call { callee: inner, .. } = callee {
        if let Expr::Member { object, name } = inner.as_ref() {
            if name == "configureEach" || name == "all" {
                return task_type_from_callee(object);
            }
        }
    }
    None
}

fn apply_tasks_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call {
            callee,
            args,
            block: Some(inner_block),
        }) = stmt
        else {
            continue;
        };
        if let Some(path) = callee.static_path() {
            match path.last().map(|s| s.as_str()) {
                Some("test") => {
                    apply_test_block(project, inner_block, env)?;
                    continue;
                }
                Some("jar") => {
                    apply_jar_block(project, inner_block, env)?;
                    continue;
                }
                Some("compileJava") => {
                    apply_compile_block(project, false, inner_block, env)?;
                    continue;
                }
                Some("compileTestJava") => {
                    apply_compile_block(project, true, inner_block, env)?;
                    continue;
                }
                Some("processResources") => {
                    apply_process_resources_block(project, inner_block, env)?;
                    continue;
                }
                Some("sourcesJar") => {
                    apply_sources_jar_block(project, inner_block, env)?;
                    continue;
                }
                _ => {}
            }
        }
        // tasks { withType(JavaCompile) { ... } } and nested named(...)
        if dispatch_task_config(project, callee, args, inner_block, env, "")? {
            continue;
        }
        if let Some(type_name) = task_type_from_callee(callee) {
            let _ = dispatch_task_type(project, &type_name, inner_block, env)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// processResources / sourcesJar configuration
// ---------------------------------------------------------------------------

fn apply_process_resources_block(
    project: &mut Project,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<()> {
    let mut depends: Vec<String> = Vec::new();
    let mut global_expand: BTreeMap<String, String> = BTreeMap::new();
    let mut rules: Vec<FilesMatchingRule> = Vec::new();
    let mut includes: Vec<String> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    let mut sources: Vec<CopySourceSpec> = Vec::new();
    for stmt in &block.stmts {
        // `def properties = [ version: project.version, ... ]` inside the
        // processResources configuration closure creates a local variable
        // that later `expand properties` calls read.
        if let Stmt::Assign { target, value, .. } = stmt {
            if let Some(path) = target.static_path() {
                if path.len() == 1 {
                    let v = eval_in(project, env, value)?;
                    project.extra.insert(path[0].clone(), v);
                }
            }
            continue;
        }
        let Stmt::Expr(Expr::Call {
            callee,
            args,
            block: inner_block,
        }) = stmt
        else {
            continue;
        };
        let Some(path) = callee.static_path() else {
            continue;
        };
        match path.join(".").as_str() {
            "dependsOn" => {
                depends.extend(extract_task_dependency_names(project, env, args)?);
            }
            "from" => {
                if let Some(spec) = parse_copy_source_spec(
                    project,
                    env,
                    args,
                    inner_block.as_ref(),
                    &mut depends,
                )? {
                    sources.push(spec);
                }
            }
            "inputs.property" | "inputs.properties" => {
                if path.last().map(|s| s == "property").unwrap_or(false) {
                    let mut values = Vec::new();
                    for arg in args {
                        values.push(eval_in(project, env, arg)?);
                    }
                    if values.len() >= 2 {
                        let key = values[0].stringify();
                        project
                            .extra
                            .insert(format!("inputs.properties.{}", key), values[1].clone());
                    }
                } else if let Some(first) = args.first() {
                    let value = eval_in(project, env, first)?;
                    if let Value::Map(items) = value {
                        for (k, v) in items {
                            project.extra.insert(format!("inputs.properties.{}", k), v);
                        }
                    }
                }
            }
            "filesMatching" => {
                let mut patterns = Vec::new();
                for arg in args {
                    flatten_strings(eval_in(project, env, arg)?, &mut patterns);
                }
                let mut properties = BTreeMap::new();
                if let Some(inner) = inner_block {
                    properties = parse_expand_properties_from_block(project, inner, env)?;
                }
                rules.push(FilesMatchingRule {
                    patterns,
                    properties,
                });
            }
            "expand" => {
                let props = eval_properties_arg(project, env, args)?;
                global_expand.extend(props);
            }
            "include" => {
                for arg in args {
                    flatten_strings(eval_in(project, env, arg)?, &mut includes);
                }
            }
            "exclude" => {
                for arg in args {
                    flatten_strings(eval_in(project, env, arg)?, &mut excludes);
                }
            }
            _ => {}
        }
    }
    let opts = &mut project.process_resources;
    for dep in depends {
        if !opts.depends_on.contains(&dep) {
            opts.depends_on.push(dep);
        }
    }
    opts.expand.extend(global_expand);
    opts.files_matching.extend(rules);
    opts.includes.extend(includes);
    opts.excludes.extend(excludes);
    opts.sources.extend(sources);
    Ok(())
}

fn parse_expand_properties_from_block(
    project: &mut Project,
    block: &Block,
    env: &ApplyEnv,
) -> Result<BTreeMap<String, String>> {
    let mut props = BTreeMap::new();
    for stmt in &block.stmts {
        if let Stmt::Expr(Expr::Call { callee, args, .. }) = stmt {
            if callee.static_path().as_deref() == Some(&["expand".to_string()]) {
                props.extend(eval_properties_arg(project, env, args)?);
            }
        }
    }
    Ok(props)
}

fn eval_properties_arg(
    project: &mut Project,
    env: &ApplyEnv,
    args: &[Expr],
) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for arg in args {
        let value = eval_in(project, env, arg)?;
        collect_properties_value(&value, &mut out);
    }
    Ok(out)
}

fn collect_properties_value(value: &Value, out: &mut BTreeMap<String, String>) {
    match value {
        Value::Map(items) => {
            for (key, value) in items {
                out.insert(key.clone(), value.stringify());
            }
        }
        Value::List(items) => {
            for item in items {
                collect_properties_value(item, out);
            }
        }
        _ => {}
    }
}

fn apply_sources_jar_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call { callee, args, .. }) = stmt else {
            continue;
        };
        let Some(path) = callee.static_path() else {
            continue;
        };
        match path.join(".").as_str() {
            "dependsOn" => {
                let deps = extract_task_dependency_names(project, env, args)?;
                for dep in deps {
                    if !project.sources_jar.depends_on.contains(&dep) {
                        project.sources_jar.depends_on.push(dep);
                    }
                }
            }
            "include" => {
                let mut patterns = Vec::new();
                for arg in args {
                    flatten_strings(eval_in(project, env, arg)?, &mut patterns);
                }
                project.sources_jar.includes.extend(patterns);
            }
            "exclude" => {
                let mut patterns = Vec::new();
                for arg in args {
                    flatten_strings(eval_in(project, env, arg)?, &mut patterns);
                }
                project.sources_jar.excludes.extend(patterns);
            }
            _ => {}
        }
    }
    Ok(())
}

fn extract_task_dependency_names(
    project: &mut Project,
    env: &ApplyEnv,
    args: &[Expr],
) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for arg in args {
        extract_task_dependency_expr(project, env, arg, &mut names)?;
    }
    Ok(names)
}

fn extract_task_dependency_expr(
    project: &mut Project,
    env: &ApplyEnv,
    expr: &Expr,
    names: &mut Vec<String>,
) -> Result<()> {
    match expr {
        Expr::Ident(name) => names.push(name.clone()),
        Expr::Str { value, .. } => names.push(value.clone()),
        Expr::List(items) => {
            for item in items {
                extract_task_dependency_expr(project, env, item, names)?;
            }
        }
        Expr::Call { callee, args, .. } => {
            if let Some(path) = callee.static_path() {
                if path.len() == 2
                    && path[0] == "tasks"
                    && (path[1] == "named" || path[1] == "register")
                {
                    if let Some(first) = args.first() {
                        if let Some(name) =
                            eval_first_string(project, env, std::slice::from_ref(first))?
                        {
                            names.push(name);
                        }
                    }
                }
            }
        }
        Expr::Member { object, name } => {
            if object.static_path().as_deref() == Some(&["tasks".to_string()]) {
                names.push(name.clone());
            }
        }
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Custom Copy / Zip tasks and CopySpec parsing
// ---------------------------------------------------------------------------

fn empty_custom_task(kind: CustomTaskKind) -> CustomTask {
    CustomTask {
        kind,
        depends_on: Vec::new(),
        group: None,
        description: None,
        copy_spec: CopySpec::default(),
        zip: ZipOptions::default(),
        duplicates_exclude: false,
        exec: ExecOptions::default(),
        gradle: GradleTaskOptions::default(),
        enabled: true,
    }
}

fn register_text_copy_task(
    project: &mut Project,
    name: &str,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<bool> {
    let mut locals: BTreeMap<String, Value> = BTreeMap::new();
    let mut copies: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut depends_on = Vec::new();
    for stmt in &block.stmts {
        match stmt {
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    if path.len() == 1 {
                        let v = eval_in(project, env, value)?;
                        locals.insert(path[0].clone(), v);
                    }
                }
            }
            Stmt::Expr(Expr::Call { callee, args, .. }) => {
                if let Some(path) = callee.static_path() {
                    if path.last().map(|s| s == "dependsOn").unwrap_or(false) {
                        depends_on.extend(extract_task_dependency_names(project, env, args)?);
                    }
                }
            }
            _ => {}
        }
    }
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call {
            callee,
            block: Some(inner),
            ..
        }) = stmt
        else {
            continue;
        };
        if callee.static_path().as_deref() != Some(&["doLast".to_string()]) {
            continue;
        }
        for inner_stmt in &inner.stmts {
            let Stmt::Assign { target, value, .. } = inner_stmt else {
                continue;
            };
            let Some(tpath) = target.static_path() else {
                continue;
            };
            let Some(vpath) = value.static_path() else {
                continue;
            };
            if tpath.last().map(|s| s == "text").unwrap_or(false)
                && vpath.last().map(|s| s == "text").unwrap_or(false)
                && tpath.len() >= 2
                && vpath.len() >= 2
            {
                if let (Some(dst_val), Some(src_val)) =
                    (locals.get(&tpath[0]), locals.get(&vpath[0]))
                {
                    let src = match src_val {
                        Value::File(p) => p.clone(),
                        other => resolve_copy_path(project, &other.stringify()),
                    };
                    let dst = match dst_val {
                        Value::File(p) => p.clone(),
                        other => resolve_copy_path(project, &other.stringify()),
                    };
                    if !copies.contains(&(src.clone(), dst.clone())) {
                        copies.push((src, dst));
                    }
                }
            }
        }
    }
    if copies.is_empty() {
        return Ok(false);
    }
    let task = CustomTask {
        kind: CustomTaskKind::TextCopy,
        depends_on,
        gradle: GradleTaskOptions {
            text_copies: copies,
            ..Default::default()
        },
        ..empty_custom_task(CustomTaskKind::TextCopy)
    };
    project.custom_tasks.insert(name.to_string(), task);
    Ok(true)
}

fn register_custom_task(
    project: &mut Project,
    name: &str,
    type_label: &str,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<bool> {
    let simple = type_label.trim().trim_matches('"');
    let simple = simple.rsplit('.').next().unwrap_or(simple);
    let kind = match simple {
        "Copy" => CustomTaskKind::Copy,
        "Zip" | "Jar" => CustomTaskKind::Zip,
        "Exec" => CustomTaskKind::Exec,
        "ShadowJar" | "ProGuardTask" => CustomTaskKind::GradlePlugin,
        _ => return Ok(false),
    };
    let mut task = empty_custom_task(kind);
    if simple == "Jar" {
        task.zip.extension = Some("jar".to_string());
        task.zip.destination_dir = Some(project.build_dir().join("libs"));
    }
    if kind == CustomTaskKind::GradlePlugin {
        task.gradle.task_type = simple.to_string();
    }
    parse_custom_task_block(project, &mut task, block, env)?;
    project.custom_tasks.insert(name.to_string(), task);
    Ok(true)
}

fn parse_custom_task_block(
    project: &mut Project,
    task: &mut CustomTask,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<()> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Assign { target, value, .. } => {
                let Some(path) = target.static_path() else {
                    continue;
                };
                let key = path.join(".");
                if task.kind == CustomTaskKind::GradlePlugin {
                    if path.len() == 1 && key == "configurations" {
                        collect_configuration_names(value, &mut task.gradle.configurations);
                        continue;
                    }
                    if task.gradle.task_type == "ProGuardTask" && path.len() == 1 {
                        if let Some((project_path, config_name)) =
                            extract_project_configuration(value)
                        {
                            task.gradle.library_project = Some(project_path);
                            task.gradle.library_configuration = Some(config_name);
                            continue;
                        }
                    }
                    if let Some(config_name) = expr_config_files_name(value) {
                        if !task.gradle.nest_configurations.contains(&config_name) {
                            task.gradle.nest_configurations.push(config_name);
                        }
                        if path.len() == 1 {
                            continue;
                        }
                    }
                }
                match key.as_str() {
                    "group" => task.group = Some(eval_in(project, env, value)?.stringify()),
                    "description" => {
                        task.description = Some(eval_in(project, env, value)?.stringify())
                    }
                    "duplicatesStrategy" => {
                        let v = eval_in(project, env, value)?.stringify();
                        if v.to_ascii_uppercase().contains("EXCLUDE") {
                            task.duplicates_exclude = true;
                        }
                    }
                    "destinationDirectory" => {
                        let v = eval_in(project, env, value)?;
                        task.zip.destination_dir = Some(eval_path_value(project, &v));
                    }
                    "archiveBaseName" => {
                        task.zip.base_name = Some(eval_in(project, env, value)?.stringify());
                    }
                    "archiveVersion" => {
                        task.zip.version = Some(eval_in(project, env, value)?.stringify());
                    }
                    "archiveClassifier" => {
                        task.zip.classifier = Some(eval_in(project, env, value)?.stringify());
                    }
                    "archiveExtension" => {
                        task.zip.extension = Some(eval_in(project, env, value)?.stringify());
                    }
                    "archiveFileName" => {
                        task.zip.archive_file_name =
                            Some(eval_in(project, env, value)?.stringify());
                    }
                    "workingDir" => {
                        let v = eval_in(project, env, value)?;
                        task.exec.working_dir = Some(eval_path_value(project, &v));
                    }
                    "executable" => {
                        task.exec.program = Some(eval_in(project, env, value)?.stringify());
                    }
                    "commandLine" => {
                        if let Value::List(items) = eval_in(project, env, value)? {
                            let mut parts = Vec::new();
                            flatten_strings(Value::List(items), &mut parts);
                            if let Some((program, rest)) = parts.split_first() {
                                task.exec.program = Some(program.clone());
                                task.exec.args = rest.to_vec();
                            }
                        }
                    }
                    _ => {}
                }
            }
            Stmt::Expr(Expr::Call {
                callee,
                args,
                block: inner_block,
            }) => {
                let Some(path) = callee.static_path() else {
                    continue;
                };
                let joined = path.join(".");
                match joined.as_str() {
                    "from" => {
                        if args.is_empty()
                            && inner_block.is_some()
                            && task.kind != CustomTaskKind::GradlePlugin
                        {
                            let inner = inner_block.as_ref().unwrap();
                            if let Some(source) =
                                analyze_closure_source(inner, &mut task.depends_on)
                            {
                                task.copy_spec.sources.push(CopySourceSpec {
                                    source,
                                    ..Default::default()
                                });
                                let mut includes = Vec::new();
                                collect_matching_includes(inner, &mut includes);
                                task.copy_spec.includes.extend(includes);
                            }
                            continue;
                        }
                        if task.kind == CustomTaskKind::GradlePlugin {
                            let mut paths = Vec::new();
                            for arg in args {
                                if let Some(spath) = arg.static_path() {
                                    let dep = if spath.len() == 3
                                        && spath[0] == "sourceSets"
                                        && spath[2] == "output"
                                    {
                                        if spath[1] == "test" {
                                            Some("testClasses".to_string())
                                        } else {
                                            Some("classes".to_string())
                                        }
                                    } else if spath.len() == 2
                                        && spath[1] == "destinationDir"
                                        && project.custom_tasks.contains_key(&spath[0])
                                    {
                                        Some(spath[0].clone())
                                    } else {
                                        None
                                    };
                                    if let Some(dep) = dep {
                                        if !task.depends_on.contains(&dep) {
                                            task.depends_on.push(dep);
                                        }
                                    }
                                }
                                eval_gradle_from_expr(
                                    project,
                                    env,
                                    arg,
                                    &mut paths,
                                    &mut task.depends_on,
                                )?;
                            }
                            let mut renames = Vec::new();
                            let mut into = None;
                            if let Some(inner) = inner_block {
                                for s in &inner.stmts {
                                    if let Stmt::Expr(Expr::Call {
                                        callee,
                                        args,
                                        block: sub_block,
                                    }) = s
                                    {
                                        if let Some(p) = callee.static_path() {
                                            match p.join(".").as_str() {
                                                "include" => task.copy_spec.includes.extend(
                                                    eval_copy_patterns(project, env, args)?,
                                                ),
                                                "exclude" => task.copy_spec.excludes.extend(
                                                    eval_copy_patterns(project, env, args)?,
                                                ),
                                                "rename" => parse_rename(
                                                    project,
                                                    env,
                                                    args,
                                                    sub_block.as_ref(),
                                                    &mut renames,
                                                )?,
                                                "into" => {
                                                    if let Some(v) = eval_first_value(
                                                        project, env, args,
                                                    )? {
                                                        into = Some(eval_path_value(project, &v));
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                }
                            }
                            for path in paths {
                                if !task
                                    .gradle
                                    .from_specs
                                    .iter()
                                    .any(|spec| spec.path == path)
                                {
                                    task.gradle.from_specs.push(GradleFromSpec {
                                        path,
                                        into: into.clone(),
                                        renames: renames.clone(),
                                    });
                                }
                            }
                        } else if let Some(spec) = parse_copy_source_spec(
                            project,
                            env,
                            args,
                            inner_block.as_ref(),
                            &mut task.depends_on,
                        )? {
                            task.copy_spec.sources.push(spec);
                        }
                    }
                    "into" => {
                        if let (Some(inner), Some(subdir_value)) =
                            (inner_block, eval_first_value(project, env, args)?)
                        {
                            let subdir = eval_path_value(project, &subdir_value);
                            for s in &inner.stmts {
                                if let Stmt::Expr(Expr::Call {
                                    callee,
                                    args,
                                    block,
                                    ..
                                }) = s
                                {
                                    if let Some(p) = callee.static_path() {
                                        if p.last().map(|n| n == "from").unwrap_or(false) {
                                            if let Some(mut spec) = parse_copy_source_spec(
                                                project,
                                                env,
                                                args,
                                                block.as_ref(),
                                                &mut task.depends_on,
                                            )? {
                                                if spec.into.is_none() {
                                                    spec.into = Some(subdir.clone());
                                                }
                                                task.copy_spec.sources.push(spec);
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(v) = eval_first_value(project, env, args)? {
                            task.copy_spec.into = Some(eval_path_value(project, &v));
                        }
                    }
                    "include" => {
                        let patterns = eval_copy_patterns(project, env, args)?;
                        task.copy_spec.includes.extend(patterns);
                    }
                    "exclude" => {
                        let patterns = eval_copy_patterns(project, env, args)?;
                        task.copy_spec.excludes.extend(patterns);
                    }
                    "eachFile" => {
                        if let Some(inner) = inner_block {
                            parse_each_file_ops(inner, &mut task.copy_spec.each_file);
                        }
                    }
                    "rename" => {
                        parse_rename(
                            project,
                            env,
                            args,
                            inner_block.as_ref(),
                            &mut task.copy_spec.renames,
                        )?;
                    }
                    "expand" => {
                        let props = eval_properties_arg(project, env, args)?;
                        task.copy_spec.expand.extend(props);
                    }
                    "dependsOn" => {
                        let deps = extract_task_dependency_names(project, env, args)?;
                        for dep in deps {
                            if !task.depends_on.contains(&dep) {
                                task.depends_on.push(dep);
                            }
                        }
                    }
                    "workingDir" => {
                        if let Some(v) = eval_first_value(project, env, args)? {
                            task.exec.working_dir = Some(eval_path_value(project, &v));
                        }
                    }
                    "destinationDirectory.set" => {
                        if let Some(v) = eval_first_value(project, env, args)? {
                            task.zip.destination_dir = Some(eval_path_value(project, &v));
                        }
                    }
                    "archiveBaseName.set" => {
                        if let Some(v) = eval_first_value(project, env, args)? {
                            task.zip.base_name = Some(v.stringify());
                        }
                    }
                    "archiveVersion.set" => {
                        if let Some(v) = eval_first_value(project, env, args)? {
                            task.zip.version = Some(v.stringify());
                        }
                    }
                    "archiveClassifier.set" => {
                        if let Some(v) = eval_first_value(project, env, args)? {
                            task.zip.classifier = Some(v.stringify());
                        }
                    }
                    "archiveExtension.set" => {
                        if let Some(v) = eval_first_value(project, env, args)? {
                            task.zip.extension = Some(v.stringify());
                        }
                    }
                    "commandLine" | "executable" | "args" => {
                        let mut values = Vec::new();
                        for arg in args {
                            let v = eval_in(project, env, arg)?;
                            flatten_strings(v, &mut values);
                        }
                        match joined.as_str() {
                            "commandLine" => {
                                if let Some((program, rest)) = values.split_first() {
                                    task.exec.program = Some(program.clone());
                                    task.exec.args = rest.to_vec();
                                }
                            }
                            "executable" => {
                                if let Some(program) = values.first() {
                                    task.exec.program = Some(program.clone());
                                }
                            }
                            "args" => task.exec.args.extend(values),
                            _ => {}
                        }
                    }
                    "manifest" if task.kind == CustomTaskKind::GradlePlugin => {
                        if let Some(inner) = inner_block {
                            parse_gradle_manifest_block(
                                project,
                                env,
                                inner,
                                &mut task.gradle.manifest,
                            )?;
                        }
                    }
                    "relocate" if task.kind == CustomTaskKind::GradlePlugin => {
                        let mut values = Vec::new();
                        for arg in args {
                            flatten_strings(eval_in(project, env, arg)?, &mut values);
                        }
                        if values.len() >= 2 {
                            task.gradle
                                .relocators
                                .push((values[0].clone(), values[1].clone()));
                        }
                    }
                    "injars" | "outjars" | "configuration" | "libraryjars"
                        if task.kind == CustomTaskKind::GradlePlugin =>
                    {
                        let Some(arg) = args.first() else { continue };
                        let Some(path) = eval_gradle_path_arg(project, env, arg)? else {
                            continue;
                        };
                        match joined.as_str() {
                            "injars" => task.gradle.proguard_injars = Some(path),
                            "outjars" => task.gradle.proguard_outjars = Some(path),
                            "configuration" => task.gradle.proguard_configuration = Some(path),
                            "libraryjars" => {
                                if !task.gradle.library_jars.contains(&path) {
                                    task.gradle.library_jars.push(path);
                                }
                            }
                            _ => {}
                        }
                    }
                    "doLast" if task.kind == CustomTaskKind::GradlePlugin => {
                        if let Some(inner) = inner_block {
                            if block_mentions_nest_jars(inner) {
                                task.gradle.nest_archive = true;
                            }
                        }
                    }
                    "onlyIf" => {
                        let condition = if let Some(inner) = inner_block {
                            let mut last = Value::Bool(true);
                            for stmt in &inner.stmts {
                                if let Stmt::Expr(expr) = stmt {
                                    last = eval_in(project, env, expr)?;
                                }
                            }
                            last
                        } else {
                            eval_first_value(project, env, args)?.unwrap_or(Value::Bool(false))
                        };
                        task.enabled = task.enabled && condition.truthy();
                    }
                    "doFirst" | "doLast" => {}
                    _ => {}
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn extract_project_configuration(expr: &Expr) -> Option<(String, String)> {
    match expr {
        Expr::Member { object, name } => {
            if let Expr::Member {
                object: inner,
                name: config_marker,
            } = object.as_ref()
            {
                if config_marker == "configurations" {
                    if let Expr::Call { callee, args, .. } = inner.as_ref() {
                        if callee.static_path().as_deref() == Some(&["project".to_string()]) {
                            if let Some(Expr::Str { value, .. }) = args.first() {
                                return Some((value.clone(), name.clone()));
                            }
                        }
                    }
                }
            }
            extract_project_configuration(object)
        }
        _ => None,
    }
}

fn collect_configuration_names(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::List(items) => {
            for item in items {
                collect_configuration_names(item, out);
            }
        }
        Expr::Map(entries) => {
            for (_, value) in entries {
                collect_configuration_names(value, out);
            }
        }
        _ => {
            if let Some(path) = expr.static_path() {
                let name = if path.len() >= 3
                    && path[path.len() - 3] == "project"
                    && path[path.len() - 2] == "configurations"
                {
                    Some(path.last().cloned().unwrap_or_default())
                } else if path.len() >= 2 && path[path.len() - 2] == "configurations" {
                    Some(path.last().cloned().unwrap_or_default())
                } else {
                    None
                };
                if let Some(name) = name {
                    if !name.is_empty() && !out.contains(&name) {
                        out.push(name);
                    }
                }
            }
        }
    }
}

fn expr_config_files_name(expr: &Expr) -> Option<String> {
    let Expr::Member { object, name } = expr else {
        return None;
    };
    if name != "files" {
        return None;
    }
    let path = object.static_path()?;
    if path.len() >= 2 && path[path.len() - 2] == "configurations" {
        return path.last().cloned();
    }
    None
}

fn eval_gradle_path_arg(
    project: &mut Project,
    env: &ApplyEnv,
    expr: &Expr,
) -> Result<Option<PathBuf>> {
    if let Expr::Call { callee, args, .. } = expr {
        if let Some(path) = callee.static_path() {
            if path.len() >= 2
                && path[path.len() - 2] == "installationPath"
                && path.last().map(|s| s == "file").unwrap_or(false)
            {
                let variable = path.first().cloned().unwrap_or_default();
                let major: u32 = variable
                    .chars()
                    .filter(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0);
                let jdk = if major > 0 {
                    crate::jdk::find_installed_jdk(major)
                } else {
                    None
                }
                .or_else(|| crate::jdk::active_jdk().ok());
                if let Some(jdk) = jdk {
                    if let Some(home) = jdk.java.parent().and_then(|p| p.parent()) {
                        let rel = eval_first_value(project, env, args)?
                            .map(|v| v.stringify())
                            .unwrap_or_default();
                        return Ok(Some(home.join(rel)));
                    }
                }
            }
        }
    }
    if let Some(path) = expr.static_path() {
        if path.len() == 2 && path[1] == "archiveFile" {
            if let Some(task) = project.custom_tasks.get(&path[0]) {
                return Ok(Some(project.gradle_task_path(task)));
            }
        }
    }
    let value = eval_in(project, env, expr)?;
    Ok(match value {
        Value::File(path) => Some(path),
        Value::Files(paths) => paths.into_iter().next(),
        Value::Str(raw) | Value::Unknown(raw) if !raw.trim().is_empty() => {
            Some(resolve_copy_path(project, &raw))
        }
        _ => None,
    })
}

fn eval_gradle_from_expr(
    project: &mut Project,
    env: &ApplyEnv,
    expr: &Expr,
    out: &mut Vec<PathBuf>,
    deps: &mut Vec<String>,
) -> Result<()> {
    if let Some((target_project, set_name)) = extract_cross_project_source_set_output(expr) {
        let target_dir = sibling_project_dir(project, &target_project);
        out.extend(source_set_output_paths_in_dir(&target_dir, &set_name));
        let dep = format!("{}:classes", target_project);
        if !deps.contains(&dep) {
            deps.push(dep);
        }
        return Ok(());
    }
    if let Some(path) = expr.static_path() {
        if path.len() == 3 && path[0] == "sourceSets" && path[2] == "output" {
            out.extend(source_set_output_paths(project, &path[1]));
            return Ok(());
        }
        if path.len() == 2 && path[1] == "destinationDir" {
            if let Some(task) = project.custom_tasks.get(&path[0]) {
                let dest = task
                    .copy_spec
                    .into
                    .clone()
                    .map(|p| project.abs_path(&p))
                    .unwrap_or_else(|| project.build_dir());
                out.push(dest);
                return Ok(());
            }
        }
    }
    let value = eval_in(project, env, expr)?;
    match value {
        Value::File(path) => out.push(path),
        Value::Files(paths) => out.extend(paths),
        Value::List(items) => {
            for item in items {
                match item {
                    Value::File(path) => out.push(path),
                    Value::Files(paths) => out.extend(paths),
                    Value::Str(raw) | Value::Unknown(raw) if !raw.trim().is_empty() => {
                        out.push(resolve_copy_path(project, &raw));
                    }
                    _ => {}
                }
            }
        }
        Value::Str(raw) | Value::Unknown(raw) if !raw.trim().is_empty() => {
            out.push(resolve_copy_path(project, &raw));
        }
        _ => {}
    }
    Ok(())
}

fn parse_gradle_manifest_block(
    project: &mut Project,
    env: &ApplyEnv,
    block: &Block,
    out: &mut BTreeMap<String, String>,
) -> Result<()> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Expr(Expr::Call { callee, args, .. }) => {
                let Some(path) = callee.static_path() else {
                    continue;
                };
                if path.last().map(|s| s == "attributes").unwrap_or(false) {
                    for arg in args {
                        let value = eval_in(project, env, arg)?;
                        collect_manifest_attributes(&value, out);
                    }
                }
            }
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    if path.last().map(|s| s == "attributes").unwrap_or(false) {
                        let value = eval_in(project, env, value)?;
                        collect_manifest_attributes(&value, out);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn block_mentions_nest_jars(block: &Block) -> bool {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Expr(Expr::Call {
                callee,
                args,
                block,
                ..
            }) => {
                if let Some(path) = callee.static_path() {
                    if path.last().map(|s| s == "nestJars").unwrap_or(false) {
                        return true;
                    }
                }
                for arg in args {
                    if let Expr::Closure(inner) = arg {
                        if block_mentions_nest_jars(inner) {
                            return true;
                        }
                    }
                }
                if let Some(inner) = block {
                    if block_mentions_nest_jars(inner) {
                        return true;
                    }
                }
            }
            Stmt::If {
                then_block,
                else_block,
                ..
            } => {
                if block_mentions_nest_jars(then_block) {
                    return true;
                }
                if let Some(else_block) = else_block {
                    if block_mentions_nest_jars(else_block) {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn apply_copy_source_spec_block(
    project: &mut Project,
    env: &mut ApplyEnv,
    spec: &mut CopySourceSpec,
    block: &Block,
    deps: &mut Vec<String>,
) -> Result<()> {
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call {
            callee,
            args,
            block: inner_block,
        }) = stmt
        else {
            continue;
        };
        let Some(path) = callee.static_path() else {
            continue;
        };
        match path.join(".").as_str() {
            "include" => {
                let patterns = eval_copy_patterns(project, env, args)?;
                spec.includes.extend(patterns);
            }
            "exclude" => {
                let patterns = eval_copy_patterns(project, env, args)?;
                spec.excludes.extend(patterns);
            }
            "into" => {
                if let Some(v) = eval_first_value(project, env, args)? {
                    spec.into = Some(eval_path_value(project, &v));
                }
            }
            "eachFile" => {
                if let Some(inner) = inner_block {
                    parse_each_file_ops(inner, &mut spec.each_file);
                }
            }
            "rename" => {
                parse_rename(project, env, args, inner_block.as_ref(), &mut spec.renames)?;
            }
            "expand" => {
                let props = eval_properties_arg(project, env, args)?;
                spec.expand.extend(props);
            }
            "dependsOn" => {
                deps.extend(extract_task_dependency_names(project, env, args)?);
            }
            _ => {}
        }
    }
    Ok(())
}

fn eval_copy_patterns(project: &mut Project, env: &ApplyEnv, args: &[Expr]) -> Result<Vec<String>> {
    let mut patterns = Vec::new();
    for arg in args {
        flatten_strings(eval_in(project, env, arg)?, &mut patterns);
    }
    Ok(patterns)
}

fn parse_copy_source_spec(
    project: &mut Project,
    env: &mut ApplyEnv,
    args: &[Expr],
    block: Option<&Block>,
    deps: &mut Vec<String>,
) -> Result<Option<CopySourceSpec>> {
    let Some(first) = args.first() else {
        return Ok(None);
    };
    let Some(source) = parse_copy_source_expr(project, env, first, deps)? else {
        return Ok(None);
    };
    let mut spec = CopySourceSpec {
        source,
        ..Default::default()
    };
    if let Some(inner) = block {
        apply_copy_source_spec_block(project, env, &mut spec, inner, deps)?;
    }
    Ok(Some(spec))
}

fn source_set_output_paths(project: &Project, name: &str) -> Vec<PathBuf> {
    match name {
        "main" => vec![
            project.classes_dir(false),
            project.resources_output_dir(false),
        ],
        "test" => vec![
            project.classes_dir(true),
            project.resources_output_dir(true),
        ],
        other => vec![
            project.extra_classes_dir(other),
            project.extra_resources_dir(other),
        ],
    }
}

fn extract_cross_project_source_set_output(expr: &Expr) -> Option<(String, String)> {
    let Expr::Member { object, name } = expr else {
        return None;
    };
    if name != "output" {
        return None;
    }
    let Expr::Member {
        object: set_member,
        name: set_name,
    } = object.as_ref()
    else {
        return None;
    };
    let Expr::Member {
        object: project_member,
        name: source_sets_name,
    } = set_member.as_ref()
    else {
        return None;
    };
    if source_sets_name != "sourceSets" {
        return None;
    }
    let Expr::Call { callee, args, .. } = project_member.as_ref() else {
        return None;
    };
    let path = callee.static_path()?;
    if path.len() != 1 || path[0] != "project" {
        return None;
    }
    let Expr::Str { value, .. } = args.first()? else {
        return None;
    };
    Some((normalize_project_path(value), set_name.clone()))
}

fn sibling_project_dir(current: &Project, target_path: &str) -> PathBuf {
    let target_path = normalize_project_path(target_path);
    let depth = if current.path == ":" {
        0
    } else {
        current
            .path
            .trim_start_matches(':')
            .split(':')
            .filter(|s| !s.is_empty())
            .count()
    };
    let mut root = current.dir.clone();
    for _ in 0..depth {
        root.pop();
    }
    if target_path == ":" {
        return root;
    }
    let rel = target_path.trim_start_matches(':').replace(':', "/");
    root.join(rel)
}

fn source_set_output_paths_in_dir(dir: &Path, name: &str) -> Vec<PathBuf> {
    let classes_set = if name == "main" { "main" } else { name };
    let resources_set = if name == "main" { "main" } else { name };
    vec![
        dir.join("build").join("classes").join("java").join(classes_set),
        dir.join("build").join("resources").join(resources_set),
    ]
}

fn parse_copy_source_expr(
    project: &mut Project,
    env: &mut ApplyEnv,
    expr: &Expr,
    deps: &mut Vec<String>,
) -> Result<Option<CopySource>> {
    if let Some(path) = expr.static_path() {
        if path.len() == 3 && path[0] == "sourceSets" && path[2] == "output" {
            return Ok(Some(CopySource::Files(source_set_output_paths(
                project, &path[1],
            ))));
        }
        if path.len() == 2 && path[0] == "configurations" {
            return Ok(Some(CopySource::ConfigFiles(path[1].clone())));
        }
        if path.len() == 3 && path[0] == "configurations" && path[2] == "files" {
            return Ok(Some(CopySource::ConfigFiles(path[1].clone())));
        }
    }
    match expr {
        Expr::Closure(block) => Ok(analyze_closure_source(block, deps)),
        Expr::Call { callee, args, .. } => {
            if let Some(path) = callee.static_path() {
                match path.join(".").as_str() {
                    "zipTree" => {
                        if let Some(first) = args.first() {
                            if let Some(task) = extract_task_archive_from_expr(first) {
                                if !deps.contains(&task) {
                                    deps.push(task.clone());
                                }
                                return Ok(Some(CopySource::TaskArchive(task)));
                            }
                            let value = eval_in(project, env, first)?;
                            return Ok(Some(CopySource::ZipTree(eval_path_value(project, &value))));
                        }
                        return Ok(None);
                    }
                    "files" => {
                        let value = eval_in(project, env, expr)?;
                        if let Value::Files(list) = value {
                            return Ok(Some(CopySource::Files(list)));
                        }
                    }
                    _ => {}
                }
            }
            let value = eval_in(project, env, expr)?;
            Ok(value_to_copy_source(project, value))
        }
        _ => {
            let value = eval_in(project, env, expr)?;
            Ok(value_to_copy_source(project, value))
        }
    }
}

fn value_to_copy_source(project: &Project, value: Value) -> Option<CopySource> {
    match value {
        Value::File(path) => Some(CopySource::Path(path)),
        Value::Files(list) => Some(CopySource::Files(list)),
        Value::List(items) => {
            let mut files = Vec::new();
            for item in items {
                match item {
                    Value::File(p) => files.push(p),
                    other => files.push(resolve_copy_path(project, &other.stringify())),
                }
            }
            Some(CopySource::Files(files))
        }
        Value::Str(s) | Value::Unknown(s) => {
            if s.trim().is_empty() {
                None
            } else {
                Some(CopySource::Path(resolve_copy_path(project, &s)))
            }
        }
        Value::Null => None,
        other => {
            let s = other.stringify();
            if s.trim().is_empty() {
                None
            } else {
                Some(CopySource::Path(resolve_copy_path(project, &s)))
            }
        }
    }
}

fn resolve_copy_path(project: &Project, raw: &str) -> PathBuf {
    let raw = raw.trim();
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        project.abs_path(path)
    }
}

fn collect_matching_includes(block: &Block, out: &mut Vec<String>) {
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call {
            callee,
            block: Some(inner),
            ..
        }) = stmt
        else {
            continue;
        };
        let is_matching = matches!(
            callee.as_ref(),
            Expr::Member { name, .. } if name == "matching"
        ) || callee
            .static_path()
            .and_then(|p| p.last().cloned())
            .map(|n| n == "matching")
            .unwrap_or(false);
        if is_matching {
            for s in &inner.stmts {
                if let Stmt::Expr(Expr::Call { callee, args, .. }) = s {
                    if let Some(p) = callee.static_path() {
                        if p.last().map(|n| n == "include").unwrap_or(false) {
                            for arg in args {
                                if let Expr::Str { value, .. } = arg {
                                    out.push(value.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
        collect_matching_includes(inner, out);
    }
}

fn analyze_closure_source(block: &Block, deps: &mut Vec<String>) -> Option<CopySource> {
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call { callee, args, .. }) = stmt else {
            continue;
        };
        let Some(path) = callee.static_path() else {
            continue;
        };
        // configurations.bulletNatives.collect { zipTree(it) }
        if path.len() >= 3 && path[0] == "configurations" {
            return Some(CopySource::ConfigZipTree(path[1].clone()));
        }
        if path.last().map(|s| s == "zipTree").unwrap_or(false)
            || path.first().map(|s| s == "zipTree").unwrap_or(false)
        {
            if let Some(first) = args.first() {
                if let Some(task) = extract_task_archive_from_expr(first) {
                    if !deps.contains(&task) {
                        deps.push(task.clone());
                    }
                    return Some(CopySource::TaskArchive(task));
                }
            }
        }
    }
    None
}

fn extract_task_archive_from_expr(expr: &Expr) -> Option<String> {
    if let Some(path) = expr.static_path() {
        if path.len() >= 2 && path[0] == "tasks" && path[1] != "named" && path[1] != "register" {
            return Some(path[1].clone());
        }
    }
    let label = script::expr_label(expr);
    if let Some(rest) = label.strip_prefix("tasks.named(") {
        let rest = rest.strip_prefix('"').unwrap_or(rest);
        let name = rest.split('"').next().unwrap_or("");
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    if let Some(rest) = label.strip_prefix("tasks.") {
        let name = rest
            .split(|c: char| c == '.' || c == '(' || c == '<')
            .next()
            .unwrap_or("");
        if !name.is_empty() && name != "named" && name != "register" {
            return Some(name.to_string());
        }
    }
    None
}

fn parse_each_file_ops(block: &Block, out: &mut Vec<PathOp>) {
    for stmt in &block.stmts {
        let Stmt::Assign { target, value, .. } = stmt else {
            continue;
        };
        let Some(path) = target.static_path() else {
            continue;
        };
        if path.len() != 2 || path[1] != "path" {
            continue;
        }
        let param = path[0].clone();
        if let Some(op) = parse_path_rewrite(&param, value) {
            out.push(op);
        } else if let Expr::Str { value, .. } = value {
            out.push(PathOp::Set(value.clone()));
        }
    }
}

fn parse_path_rewrite(param: &str, expr: &Expr) -> Option<PathOp> {
    let Expr::Call { callee, args, .. } = expr else {
        return None;
    };
    let path = callee.static_path()?;
    let expected_prefix = [param.to_string(), "path".to_string()];
    if path.len() < 3 || path[..2] != expected_prefix {
        return None;
    }
    let method = path[2].as_str();
    let mut strings = Vec::new();
    for arg in args {
        if let Expr::Str { value, .. } = arg {
            strings.push(value.clone());
        } else {
            return None;
        }
    }
    match (method, strings.as_slice()) {
        ("replaceFirst", [pattern, replacement]) => Some(PathOp::ReplaceFirst {
            pattern: pattern.clone(),
            replacement: replacement.clone(),
        }),
        ("replace", [from, to]) => Some(PathOp::Replace {
            from: from.clone(),
            to: to.clone(),
        }),
        _ => None,
    }
}

fn parse_rename(
    project: &mut Project,
    env: &ApplyEnv,
    args: &[Expr],
    block: Option<&Block>,
    out: &mut Vec<RenameSpec>,
) -> Result<()> {
    if let Some(inner) = block {
        if inner.stmts.len() == 1 {
            if let Stmt::Expr(expr) = &inner.stmts[0] {
                if let Expr::Str { value, .. } = expr {
                    out.push(RenameSpec::Constant(value.clone()));
                    return Ok(());
                }
                if let Ok(value) = eval_in(project, env, expr) {
                    if !value.is_null() {
                        let s = value.stringify();
                        if !s.is_empty() {
                            out.push(RenameSpec::Constant(s));
                            return Ok(());
                        }
                    }
                }
            }
        }
        return Ok(());
    }
    let mut strings = Vec::new();
    for arg in args {
        strings.push(eval_in(project, env, arg)?.stringify());
    }
    match strings.as_slice() {
        [constant] if !constant.is_empty() => out.push(RenameSpec::Constant(constant.clone())),
        [pattern, replacement, ..] => out.push(RenameSpec::ReplaceFirst {
            pattern: pattern.clone(),
            replacement: replacement.clone(),
        }),
        _ => {}
    }
    Ok(())
}

fn eval_path_value(project: &Project, value: &Value) -> PathBuf {
    match value {
        Value::File(path) => path.clone(),
        Value::Str(s) | Value::Unknown(s) => resolve_copy_path(project, s),
        Value::Null => project.dir.clone(),
        other => resolve_copy_path(project, &other.stringify()),
    }
}

// ---------------------------------------------------------------------------
// Fabric Loom run configurations
// ---------------------------------------------------------------------------

fn apply_loom_block(project: &mut Project, block: &Block, env: &mut ApplyEnv) -> Result<()> {
    for stmt in &block.stmts {
        let Stmt::Expr(Expr::Call {
            callee,
            block: Some(runs_block),
            ..
        }) = stmt
        else {
            continue;
        };
        if callee.static_path().as_deref() != Some(&["runs".to_string()]) {
            continue;
        }
        for run_stmt in &runs_block.stmts {
            let Stmt::Expr(Expr::Call {
                callee: run_callee,
                block: Some(cfg_block),
                ..
            }) = run_stmt
            else {
                continue;
            };
            let Some(path) = run_callee.static_path() else {
                continue;
            };
            let Some(key) = path.last() else {
                continue;
            };
            if key.is_empty() {
                continue;
            }
            let mut chars = key.chars();
            let first = chars.next().unwrap().to_ascii_uppercase();
            let task_name = format!("run{}{}", first, chars.as_str());
            parse_loom_run_block(project, &task_name, key, cfg_block, env)?;
        }
    }
    Ok(())
}

fn parse_loom_run_block(
    project: &mut Project,
    task_name: &str,
    key: &str,
    block: &Block,
    env: &mut ApplyEnv,
) -> Result<()> {
    if !project.loom_runs.contains_key(task_name) {
        let lower = key.to_ascii_lowercase();
        let kind = if lower.contains("server") {
            LoomRunKind::Server
        } else if lower.contains("client") {
            LoomRunKind::Client
        } else {
            LoomRunKind::Custom(key.to_string())
        };
        project.loom_runs.insert(
            task_name.to_string(),
            LoomRunConfig {
                kind,
                run_dir: Some(format!("runs/{}", key)),
                ..Default::default()
            },
        );
    }
    let mut cfg = project
        .loom_runs
        .get(task_name)
        .cloned()
        .unwrap_or_default();
    for stmt in &block.stmts {
        match stmt {
            Stmt::If {
                cond,
                then_block,
                else_block,
            } => {
                if eval_in(project, env, cond)?.truthy() {
                    parse_loom_run_block(project, task_name, key, then_block, env)?;
                    cfg = project
                        .loom_runs
                        .get(task_name)
                        .cloned()
                        .unwrap_or_default();
                } else if let Some(else_block) = else_block {
                    parse_loom_run_block(project, task_name, key, else_block, env)?;
                    cfg = project
                        .loom_runs
                        .get(task_name)
                        .cloned()
                        .unwrap_or_default();
                }
            }
            Stmt::Throw(expr) => {
                let message = throw_message(expr, |e| eval_in(project, env, e))?;
                bail!("{}", message);
            }
            Stmt::Assign { target, value, .. } => {
                if let Some(path) = target.static_path() {
                    match path.join(".").as_str() {
                        "name" => cfg.name = Some(eval_in(project, env, value)?.stringify()),
                        "runDir" => cfg.run_dir = Some(eval_in(project, env, value)?.stringify()),
                        "configName" => {
                            cfg.config_name = Some(eval_in(project, env, value)?.stringify())
                        }
                        "mainClass" => {
                            cfg.main_class = Some(eval_in(project, env, value)?.stringify())
                        }
                        _ => {}
                    }
                }
            }
            Stmt::Expr(Expr::Call { callee, args, .. }) => {
                let Some(path) = callee.static_path() else {
                    continue;
                };
                match path.join(".").as_str() {
                    "client" => cfg.kind = LoomRunKind::Client,
                    "server" => cfg.kind = LoomRunKind::Server,
                    "vmArgs" => {
                        for arg in args {
                            flatten_strings(eval_in(project, env, arg)?, &mut cfg.vm_args);
                        }
                    }
                    "programArgs" | "args" => {
                        for arg in args {
                            flatten_strings(eval_in(project, env, arg)?, &mut cfg.program_args);
                        }
                    }
                    "environment" => {
                        let mut values = Vec::new();
                        for arg in args {
                            values.push(eval_in(project, env, arg)?.stringify());
                        }
                        if values.len() >= 2 {
                            cfg.env.insert(values[0].clone(), values[1].clone());
                        }
                    }
                    "property" => {
                        let mut values = Vec::new();
                        for arg in args {
                            values.push(eval_in(project, env, arg)?.stringify());
                        }
                        if values.len() >= 2 {
                            cfg.vm_args.push(format!("-D{}={}", values[0], values[1]));
                        }
                    }
                    "mainClass" => {
                        if let Some(v) = eval_first_value(project, env, args)? {
                            cfg.main_class = Some(v.stringify());
                        }
                    }
                    "configName" => {
                        if let Some(v) = eval_first_value(project, env, args)? {
                            cfg.config_name = Some(v.stringify());
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if let Some(config_name) = &cfg.config_name {
        let lower = config_name.to_ascii_lowercase();
        if lower.contains("server") {
            cfg.kind = LoomRunKind::Server;
        } else if lower.contains("client") {
            cfg.kind = LoomRunKind::Client;
        }
    }
    project.loom_runs.insert(task_name.to_string(), cfg);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_projects_are_explicitly_rejected() {
        let err = reject_android_project(
            Path::new("build.gradle"),
            "plugins {\n    id 'com.android.application' version '8.7.0'\n}\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Android project builds are explicitly not supported"));
        assert!(reject_android_project(
            Path::new("build.gradle"),
            "plugins { id 'java' }\n// com.android.application in a comment is fine\n"
        )
        .is_ok());
    }

    #[test]
    fn module_notation_roundtrip() {
        let c = parse_module_notation("g:a:1.0").unwrap();
        assert_eq!(c.notation(), "g:a:1.0");
    }

    #[test]
    fn java_spec_parsing() {
        assert_eq!(parse_java_version(&Value::Num(27)), Some(27));
        assert_eq!(parse_java_version(&Value::Str("1.8".into())), Some(8));
        assert_eq!(parse_java_version(&Value::Str("17".into())), Some(17));
        assert_eq!(
            parse_java_version(&Value::Str("VERSION_21".into())),
            Some(21)
        );
    }
}
