//! Task graph construction, task selection and parallel execution.

use crate::classpath::ClasspathManager;
use crate::cli::{self, Options};
use crate::loader::Build;
use crate::model::{DepKind, Project};
use crate::tasks::{execute_task, TaskEnv, TaskExecution, TaskKind, TaskStatus};
use crate::util;
use anyhow::{anyhow, bail, Result};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId {
    pub project: String,
    pub kind: TaskKind,
}

impl TaskId {
    pub fn new(project: impl Into<String>, kind: TaskKind) -> Self {
        Self {
            project: project.into(),
            kind,
        }
    }

    pub fn full_path(&self) -> String {
        if self.project == ":" {
            format!(":{}", self.kind.name())
        } else {
            format!("{}:{}", self.project, self.kind.name())
        }
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct RunSummary {
    pub actionable: usize,
    pub executed: usize,
    pub up_to_date: usize,
    pub no_source: usize,
    pub skipped: usize,
}

pub fn run(build: &Build, opts: &Options) -> Result<RunSummary> {
    util::set_log_level(opts.quiet, opts.info);
    let classpath = ClasspathManager::new(
        util::glasew_cache_dir(),
        opts.workers,
        opts.offline,
        opts.refresh,
    );
    let mut summary = RunSummary::default();

    let mut normal_specs: Vec<String> = Vec::new();
    for spec in &opts.tasks {
        let (project_opt, name) = split_task_spec(spec)?;
        if matches!(
            name.as_str(),
            "help" | "tasks" | "projects" | "dependencies"
        ) {
            handle_special(build, opts, &classpath, project_opt.as_deref(), &name)?;
        } else {
            normal_specs.push(spec.clone());
        }
    }

    if normal_specs.is_empty() {
        return Ok(summary);
    }

    let excluded: HashSet<String> = opts
        .excludes
        .iter()
        .map(|e| normalize_excluded(e))
        .collect::<Result<HashSet<_>>>()?;

    let mut targets: Vec<TaskId> = Vec::new();
    let mut groups: Vec<Vec<TaskId>> = Vec::new();
    for spec in &normal_specs {
        let (project_opt, name) = split_task_spec(spec)?;
        let mut group: Vec<TaskId> = Vec::new();
        match project_opt {
            Some(path) => {
                let Some(project) = build.project(&path) else {
                    bail!("Project '{}' not found.", path);
                };
                let Some(kind) = resolve_task_kind(project, &name) else {
                    bail!("Task '{}' not found in project '{}'.", name, path);
                };
                let id = TaskId::new(path, kind);
                targets.push(id.clone());
                group.push(id);
            }
            None => {
                let mut found = false;
                for project in build.ordered_projects() {
                    if let Some(kind) = resolve_task_kind(project, &name) {
                        let id = TaskId::new(project.path.clone(), kind);
                        targets.push(id.clone());
                        group.push(id);
                        found = true;
                    }
                }
                if !found {
                    bail!(
                        "Task '{}' not found in root project '{}'.\nRun `glasew tasks` to see available tasks.",
                        name,
                        build.root_name
                    );
                }
            }
        }
        groups.push(group);
    }

    let mut graph = Graph::default();
    for target in &targets {
        graph.add_task(build, target, &excluded)?;
    }

    // Preserve command-line order between task groups. For `clean build`,
    // every task in the build subgraph waits for every clean task; in general
    // each later task's dependency closure is ordered after earlier closures
    // unless a dependency relationship already dictates the opposite order.
    let mut closures: Vec<HashSet<TaskId>> = Vec::new();
    for group in &groups {
        let mut closure: HashSet<TaskId> = HashSet::new();
        let mut stack: Vec<TaskId> = group.clone();
        while let Some(current) = stack.pop() {
            if !graph.nodes.contains_key(&current) || !closure.insert(current.clone()) {
                continue;
            }
            if let Some(deps) = graph.nodes.get(&current) {
                for dep in deps {
                    stack.push(dep.clone());
                }
            }
        }
        closures.push(closure);
    }
    for later_idx in 1..closures.len() {
        let later: Vec<TaskId> = closures[later_idx].iter().cloned().collect();
        let earlier: Vec<TaskId> = closures[..later_idx]
            .iter()
            .flat_map(|c| c.iter().cloned())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for task in &later {
            for prev in &earlier {
                if task == prev {
                    continue;
                }
                if depends_on(&graph, task, prev) {
                    continue; // already ordered
                }
                if depends_on(&graph, prev, task) {
                    continue; // normal dependencies already order prev after task
                }
                if let Some(deps) = graph.nodes.get_mut(task) {
                    if !deps.contains(prev) {
                        deps.push(prev.clone());
                    }
                }
            }
        }
    }

    if graph.nodes.is_empty() {
        return Ok(summary);
    }

    execute_graph(build, opts, &classpath, &graph, &mut summary)?;
    Ok(summary)
}

/// Resolve a task name in a project, covering built-in tasks and tasks
/// registered by the build script (`Copy`, `Zip`).
fn resolve_task_kind(project: &Project, name: &str) -> Option<TaskKind> {
    if let Some(kind) = TaskKind::from_name(name) {
        if kind.exists_for(project) {
            return Some(kind);
        }
        return None;
    }
    if project.custom_tasks.contains_key(name) {
        return Some(TaskKind::Custom(name.to_string()));
    }
    if project.plugins.contains("fabric-loom") {
        match name {
            "downloadAssets" => return Some(TaskKind::LoomDownloadAssets),
            "genSources" | "genSourcesWithVineflower" | "genSourcesWithCfr" => {
                return Some(TaskKind::LoomGenSources)
            }
            "remapJar" => return Some(TaskKind::LoomRemapJar),
            _ => {}
        }
        if project.loom_runs.contains_key(name) {
            return Some(TaskKind::LoomRun(name.to_string()));
        }
    }
    None
}

fn split_task_spec(spec: &str) -> Result<(Option<String>, String)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        bail!("empty task name");
    }
    if let Some(rest) = trimmed.strip_prefix(':') {
        if rest.is_empty() {
            bail!("invalid task path '{}'", spec);
        }
        match rest.rsplit_once(':') {
            Some((project, name)) => Ok((Some(format!(":{}", project)), name.to_string())),
            None => Ok((Some(":".to_string()), rest.to_string())),
        }
    } else if let Some((project, name)) = trimmed.rsplit_once(':') {
        let project = project.trim_matches(':');
        if project.is_empty() {
            Ok((Some(":".to_string()), name.to_string()))
        } else {
            Ok((Some(format!(":{}", project)), name.to_string()))
        }
    } else {
        Ok((None, trimmed.to_string()))
    }
}

fn normalize_excluded(raw: &str) -> Result<String> {
    let (project, name) = split_task_spec(raw)?;
    if name.is_empty() {
        bail!("invalid excluded task '{}'", raw);
    }
    match project {
        Some(path) => {
            if path == ":" {
                Ok(format!(":{}", name))
            } else {
                Ok(format!("{}:{}", path, name))
            }
        }
        None => Ok(name),
    }
}

fn is_excluded(id: &TaskId, excluded: &HashSet<String>) -> bool {
    excluded.contains(id.kind.name()) || excluded.contains(&id.full_path())
}

fn project_dependency_paths(project: &Project) -> Vec<String> {
    let mut paths = Vec::new();
    for entry in &project.dependencies {
        if let DepKind::Project { path } = &entry.kind {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
    }
    paths
}

#[derive(Default)]
struct Graph {
    nodes: HashMap<TaskId, Vec<TaskId>>,
    order: Vec<TaskId>,
    visiting: HashSet<TaskId>,
}

impl Graph {
    fn add_task(&mut self, build: &Build, id: &TaskId, excluded: &HashSet<String>) -> Result<()> {
        if is_excluded(id, excluded) {
            return Ok(());
        }
        if self.nodes.contains_key(id) {
            return Ok(());
        }
        if self.visiting.contains(id) {
            bail!("circular task dependency involving {}", id.full_path());
        }
        let Some(project) = build.project(&id.project) else {
            bail!("Project '{}' not found.", id.project);
        };
        if !id.kind.exists_for(project) {
            bail!(
                "Task '{}' not found in project '{}'.",
                id.kind.name(),
                id.project
            );
        }
        self.visiting.insert(id.clone());
        let computed = compute_deps(build, project, &id.project, &id.kind)?;
        let mut present = Vec::new();
        for dep in computed {
            self.add_task(build, &dep, excluded)?;
            if self.nodes.contains_key(&dep) && !present.contains(&dep) {
                present.push(dep);
            }
        }
        self.visiting.remove(id);
        self.nodes.insert(id.clone(), present);
        self.order.push(id.clone());
        Ok(())
    }
}

fn resolve_task_reference(build: &Build, current_project: &str, raw: &str) -> Result<TaskId> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("empty task name in dependsOn");
    }
    let (project_path, task_name) = if let Some(rest) = raw.strip_prefix(':') {
        match rest.rsplit_once(':') {
            Some((project, name)) => (format!(":{}", project), name.to_string()),
            None => (":".to_string(), rest.to_string()),
        }
    } else if let Some((project, name)) = raw.rsplit_once(':') {
        let project = project.trim_matches(':');
        if project.is_empty() {
            (":".to_string(), name.to_string())
        } else {
            (format!(":{}", project), name.to_string())
        }
    } else {
        (current_project.to_string(), raw.to_string())
    };
    let Some(project) = build.project(&project_path) else {
        bail!("project dependency '{}' in dependsOn does not exist", raw);
    };
    let Some(kind) = resolve_task_kind(project, &task_name) else {
        bail!(
            "task '{}' referenced in dependsOn was not found in project {}",
            task_name,
            project_path
        );
    };
    Ok(TaskId::new(project_path, kind))
}

fn custom_dep_tasks(build: &Build, project_path: &str, names: &[String]) -> Result<Vec<TaskId>> {
    let mut tasks = Vec::new();
    for name in names {
        let id = resolve_task_reference(build, project_path, name)?;
        if !tasks.contains(&id) {
            tasks.push(id);
        }
    }
    Ok(tasks)
}

fn compute_deps(
    build: &Build,
    project: &Project,
    project_path: &str,
    kind: &TaskKind,
) -> Result<Vec<TaskId>> {
    let me = |k: TaskKind| TaskId::new(project_path, k);
    let project_deps = project_dependency_paths(project);
    let mut dep_tasks: Vec<TaskId> = Vec::new();
    for path in &project_deps {
        let Some(target) = build.project(path) else {
            bail!(
                "project dependency '{}' declared in project {} does not exist",
                path,
                project_path
            );
        };
        if !target.is_java() {
            bail!(
                "project dependency '{}' is not a Java project (apply the java or java-library plugin)",
                path
            );
        }
        dep_tasks.push(TaskId::new(path.clone(), TaskKind::Classes));
    }

    let deps = match kind {
        TaskKind::Clean | TaskKind::ProcessTestResources => Vec::new(),
        TaskKind::ProcessResources => {
            custom_dep_tasks(build, project_path, &project.process_resources.depends_on)?
        }
        TaskKind::CompileJava => dep_tasks,
        TaskKind::Classes => vec![me(TaskKind::CompileJava), me(TaskKind::ProcessResources)],
        TaskKind::CompileTestJava | TaskKind::Test | TaskKind::Run => {
            let mut d = vec![match kind {
                TaskKind::CompileTestJava => me(TaskKind::Classes),
                TaskKind::Test => me(TaskKind::TestClasses),
                TaskKind::Run => me(TaskKind::Classes),
                _ => unreachable!(),
            }];
            d.extend(dep_tasks);
            d
        }
        TaskKind::TestClasses => vec![
            me(TaskKind::CompileTestJava),
            me(TaskKind::ProcessTestResources),
        ],
        TaskKind::Jar => vec![me(TaskKind::Classes)],
        TaskKind::SourcesJar => {
            custom_dep_tasks(build, project_path, &project.sources_jar.depends_on)?
        }
        TaskKind::Assemble => {
            if project.is_java() {
                let mut d = Vec::new();
                if project.jar_enabled {
                    d.push(me(TaskKind::Jar));
                }
                if project.java.with_sources_jar {
                    d.push(me(TaskKind::SourcesJar));
                }
                d
            } else {
                Vec::new()
            }
        }
        TaskKind::Check => {
            if project.is_java() {
                vec![me(TaskKind::Test)]
            } else {
                Vec::new()
            }
        }
        TaskKind::Build => {
            if project.is_java() {
                vec![me(TaskKind::Assemble), me(TaskKind::Check)]
            } else {
                Vec::new()
            }
        }
        TaskKind::LoomRun(_) => {
            let mut d = vec![me(TaskKind::Classes)];
            d.extend(dep_tasks);
            d
        }
        TaskKind::LoomDownloadAssets | TaskKind::LoomGenSources => Vec::new(),
        TaskKind::LoomRemapJar => vec![me(TaskKind::Jar)],
        TaskKind::Custom(name) => {
            let Some(custom) = project.custom_tasks.get(name) else {
                bail!("Task '{}' not found in project '{}'.", name, project_path);
            };
            custom_dep_tasks(build, project_path, &custom.depends_on)?
        }
    };
    let mut deps = deps;
    if let Some(extra) = project.extra_task_deps.get(kind.name()) {
        for id in custom_dep_tasks(build, project_path, extra)? {
            if !deps.contains(&id) && id != TaskId::new(project_path, kind.clone()) {
                deps.push(id);
            }
        }
    }
    Ok(deps)
}

/// Does `task` depend (transitively) on `ancestor`?
fn depends_on(graph: &Graph, task: &TaskId, ancestor: &TaskId) -> bool {
    let mut stack = vec![task.clone()];
    let mut seen: HashSet<TaskId> = HashSet::new();
    while let Some(current) = stack.pop() {
        if !seen.insert(current.clone()) {
            continue;
        }
        let Some(deps) = graph.nodes.get(&current) else {
            continue;
        };
        for dep in deps {
            if dep == ancestor {
                return true;
            }
            stack.push(dep.clone());
        }
    }
    false
}

fn run_task_safe(
    build: &Build,
    opts: &Options,
    cp: &ClasspathManager,
    id: &TaskId,
) -> Result<TaskExecution> {
    let project = build
        .project(&id.project)
        .ok_or_else(|| anyhow!("Project '{}' not found.", id.project))?;
    let env = TaskEnv {
        build,
        cp,
        opts,
        project,
    };
    let started = Instant::now();
    let result = execute_task(&env, &id.kind);
    util::info(format!(
        "glasew: task {} finished in {}",
        id.full_path(),
        util::format_duration(started.elapsed())
    ));
    result
}

fn print_execution(id: &TaskId, outcome: &Result<TaskExecution>, streamed: bool) {
    match outcome {
        Ok(exec) => {
            if streamed {
                if !exec.output.is_empty() {
                    crate::out!("{}", exec.output);
                    if !exec.output.ends_with('\n') {
                        crate::outln!();
                    }
                }
                return;
            }
            let path = util::color_stdout("1;36", id.full_path());
            let label = util::color_stdout("2", "Task");
            match exec.status {
                TaskStatus::Executed | TaskStatus::Lifecycle => {
                    crate::outln!("> {} {}", label, path)
                }
                TaskStatus::UpToDate => crate::outln!(
                    "> {} {} {}",
                    label,
                    path,
                    util::color_stdout("32", "UP-TO-DATE")
                ),
                TaskStatus::NoSource => crate::outln!(
                    "> {} {} {}",
                    label,
                    path,
                    util::color_stdout("2", "NO-SOURCE")
                ),
                TaskStatus::Skipped => crate::outln!(
                    "> {} {} {}",
                    label,
                    path,
                    util::color_stdout("33", "SKIPPED")
                ),
            }
            if !exec.output.is_empty() {
                crate::out!("{}", exec.output);
                if !exec.output.ends_with('\n') {
                    crate::outln!();
                }
            }
        }
        Err(_) => {
            crate::outln!(
                "> {} {} {}",
                util::color_stdout("2", "Task"),
                util::color_stdout("1;36", id.full_path()),
                util::color_stdout("1;31", "FAILED")
            );
        }
    }
}

fn execute_graph(
    build: &Build,
    opts: &Options,
    cp: &ClasspathManager,
    graph: &Graph,
    summary: &mut RunSummary,
) -> Result<()> {
    let mut remaining: HashMap<TaskId, usize> = graph
        .nodes
        .iter()
        .map(|(id, deps)| (id.clone(), deps.len()))
        .collect();
    let mut dependents: HashMap<TaskId, Vec<TaskId>> = HashMap::new();
    for (id, deps) in &graph.nodes {
        for dep in deps {
            dependents.entry(dep.clone()).or_default().push(id.clone());
        }
    }
    let order_pos: HashMap<TaskId, usize> = graph
        .order
        .iter()
        .enumerate()
        .map(|(idx, id)| (id.clone(), idx))
        .collect();
    let mut ready: Vec<TaskId> = graph
        .nodes
        .iter()
        .filter(|(_, deps)| deps.is_empty())
        .map(|(id, _)| id.clone())
        .collect();
    let mut completed: HashSet<TaskId> = HashSet::new();

    while completed.len() < graph.nodes.len() {
        // Ready actionable tasks first; dependency-free lifecycle tasks (for
        // example the root aggregator's `build` in a multi-project build) are
        // reported after the real work.
        ready.sort_by_key(|id| {
            (
                !id.kind.is_actionable(),
                order_pos.get(id).copied().unwrap_or(usize::MAX),
            )
        });
        if ready.is_empty() {
            bail!("task graph contains a cycle or unresolved dependencies");
        }
        let streamed = matches!(ready[0].kind, TaskKind::Run | TaskKind::LoomRun(_));
        let batch: Vec<TaskId> = if streamed {
            vec![ready.remove(0)]
        } else if opts.parallel {
            let n = opts.workers.max(1).min(ready.len());
            ready.drain(0..n).collect()
        } else {
            vec![ready.remove(0)]
        };

        if streamed {
            crate::outln!(
                "> {} {}",
                util::color_stdout("2", "Task"),
                util::color_stdout("1;36", batch[0].full_path())
            );
        }

        let started = Instant::now();
        let results: Vec<Result<TaskExecution>> = if batch.len() == 1 {
            vec![run_task_safe(build, opts, cp, &batch[0])]
        } else {
            util::parallel_map(&batch, batch.len(), |id| run_task_safe(build, opts, cp, id))
        };
        let _elapsed = started.elapsed();

        let mut first_error: Option<anyhow::Error> = None;
        for (id, outcome) in batch.iter().zip(results) {
            print_execution(id, &outcome, streamed);
            match outcome {
                Ok(exec) => {
                    if id.kind.is_actionable() {
                        summary.actionable += 1;
                        match exec.status {
                            TaskStatus::Executed => summary.executed += 1,
                            TaskStatus::UpToDate => summary.up_to_date += 1,
                            TaskStatus::NoSource => summary.no_source += 1,
                            TaskStatus::Skipped => summary.skipped += 1,
                            TaskStatus::Lifecycle => {}
                        }
                    }
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_error {
            return Err(err);
        }
        for id in batch {
            completed.insert(id.clone());
            if let Some(list) = dependents.get(&id) {
                for dependent in list {
                    if let Some(count) = remaining.get_mut(dependent) {
                        *count = count.saturating_sub(1);
                        if *count == 0 && !completed.contains(dependent) {
                            ready.push(dependent.clone());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Special tasks: help, tasks, projects, dependencies
// ---------------------------------------------------------------------------

fn handle_special(
    build: &Build,
    opts: &Options,
    cp: &ClasspathManager,
    project_opt: Option<&str>,
    name: &str,
) -> Result<()> {
    if let Some(path) = project_opt {
        if build.project(path).is_none() {
            bail!("Project '{}' not found.", path);
        }
    }
    match name {
        "help" => cli::print_help(),
        "projects" => print_projects(build),
        "tasks" => match project_opt {
            Some(path) => print_tasks_for_project(build, build.project(path).unwrap()),
            None => {
                for project in build.ordered_projects() {
                    if project.path == ":" {
                        print_tasks_for_project(build, project);
                    } else {
                        print_subproject_tasks(project);
                    }
                }
            }
        },
        "dependencies" => {
            let targets: Vec<&Project> = match project_opt {
                Some(path) => vec![build.project(path).unwrap()],
                None => build.ordered_projects().collect(),
            };
            let default_configs = [
                "compileClasspath",
                "runtimeClasspath",
                "testCompileClasspath",
                "testRuntimeClasspath",
                "annotationProcessor",
            ];
            let mut printed_any = false;
            for project in targets {
                if !project.is_java() {
                    if let Some(config) = &opts.configuration {
                        bail!(
                            "Configuration '{}' not found in project {} (the Java plugin is not applied).",
                            config,
                            project.path
                        );
                    }
                    continue;
                }
                printed_any = true;
                if project_opt.is_none() && build.project_order.len() > 1 {
                    crate::outln!();
                    crate::outln!("------------------------------------------------------------");
                    crate::outln!("Project '{}'", project.path);
                    crate::outln!("------------------------------------------------------------");
                }
                let configs: Vec<&str> = match &opts.configuration {
                    Some(c) => vec![c.as_str()],
                    None => default_configs.to_vec(),
                };
                for config in configs {
                    let tree = cp.dependency_tree(build, &project.path, config)?;
                    crate::outln!("{}", tree.trim_end());
                    crate::outln!();
                }
            }
            if !printed_any && opts.configuration.is_none() {
                crate::outln!("No Java projects with dependency configurations were found.");
            }
        }
        other => bail!("unknown special task '{}'", other),
    }
    Ok(())
}

fn task_rows(project: &Project) -> Vec<(String, u32, String)> {
    let mut rows: Vec<(String, u32, String)> = Vec::new();
    for kind in TaskKind::all_standard() {
        if kind.exists_for(project) {
            rows.push((
                kind.name().to_string(),
                kind.list_order(),
                kind.description().to_string(),
            ));
        }
    }
    for (name, task) in &project.custom_tasks {
        let default_desc = match task.kind {
            crate::model::CustomTaskKind::Copy => "Custom Copy task.",
            crate::model::CustomTaskKind::Zip => "Custom Zip task.",
            crate::model::CustomTaskKind::Exec => "Custom Exec task.",
            crate::model::CustomTaskKind::GradlePlugin => "Gradle plugin task.",
            crate::model::CustomTaskKind::TextCopy => "Copies generated files.",
            crate::model::CustomTaskKind::Noop => "Gradle lifecycle task.",
        };
        rows.push((
            name.clone(),
            100,
            task.description
                .clone()
                .unwrap_or_else(|| default_desc.to_string()),
        ));
    }
    if project.plugins.contains("fabric-loom") {
        for kind in [
            TaskKind::LoomDownloadAssets,
            TaskKind::LoomGenSources,
            TaskKind::LoomRemapJar,
        ] {
            rows.push((
                kind.name().to_string(),
                kind.list_order(),
                kind.description().to_string(),
            ));
        }
    }
    for (name, run) in &project.loom_runs {
        let description = match &run.name {
            Some(display) => format!("Runs the Loom run configuration '{}'.", display),
            None => format!("Runs the Loom run configuration '{}'.", name),
        };
        rows.push((name.clone(), 36, description));
    }
    rows.sort_by_key(|row| row.1);
    rows
}

fn print_task_rows(project: &Project) {
    for (name, _, description) in task_rows(project) {
        let padded = format!("{:<20}", name);
        crate::outln!("{} {}", util::color_stdout("1;36", padded), description);
    }
}

fn print_tasks_for_project(build: &Build, project: &Project) {
    crate::outln!();
    if project.is_root() {
        crate::outln!(
            "{}",
            util::color_stdout(
                "1",
                format!("Tasks runnable from root project '{}':", build.root_name)
            )
        );
    } else {
        crate::outln!(
            "{}",
            util::color_stdout(
                "1",
                format!("Tasks runnable from project '{}':", project.path)
            )
        );
    }
    crate::outln!();
    print_task_rows(project);
}

fn print_subproject_tasks(project: &Project) {
    crate::outln!();
    crate::outln!("Tasks runnable from project '{}':", project.path);
    crate::outln!();
    print_task_rows(project);
}

fn print_projects(build: &Build) {
    let root = build.root();
    crate::outln!(
        "Root project '{}'{}",
        root.name,
        root.description
            .as_ref()
            .map(|d| format!(" - {}", d))
            .unwrap_or_default()
    );
    let subs: Vec<&Project> = build.ordered_projects().filter(|p| !p.is_root()).collect();
    if subs.is_empty() {
        crate::outln!("No sub-projects.");
        return;
    }
    for (idx, project) in subs.iter().enumerate() {
        let last = idx + 1 == subs.len();
        let connector = if last { "\\--- " } else { "+--- " };
        crate::outln!(
            "{}Project '{}'{}",
            connector,
            project.path,
            project
                .description
                .as_ref()
                .map(|d| format!(" - {}", d))
                .unwrap_or_default()
        );
    }
}
