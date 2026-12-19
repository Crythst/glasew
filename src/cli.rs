//! Command-line parsing. The interface intentionally mirrors the most common
//! Gradle flags so existing habits keep working.

use crate::util;
use anyhow::{anyhow, bail, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Options {
    pub tasks: Vec<String>,
    pub project_dir: PathBuf,
    pub cli_props: BTreeMap<String, String>,
    pub system_props: BTreeMap<String, String>,
    pub offline: bool,
    pub refresh: bool,
    pub quiet: bool,
    pub info: bool,
    pub parallel: bool,
    pub workers: usize,
    pub excludes: Vec<String>,
    pub configuration: Option<String>,
    pub args: Option<String>,
    pub tests: Vec<String>,
    pub stacktrace: bool,
    /// `glasew migrate --replace-gradlew`
    pub migrate_replace_gradlew: bool,
    /// `glasew migrate --dry-run`
    pub migrate_dry_run: bool,
    /// `glasew migrate --warm-cache`
    pub migrate_warm_cache: bool,
    /// `glasew migrate --bundle`
    pub migrate_bundle: bool,
    /// `glasew migrate --force`
    pub force: bool,
}

pub enum ParseOutcome {
    Run(Options),
    PrintHelp,
    PrintVersion,
}

pub fn parse_args(args: Vec<String>) -> Result<ParseOutcome> {
    let mut opts = Options {
        tasks: Vec::new(),
        project_dir: std::env::current_dir()?,
        cli_props: BTreeMap::new(),
        system_props: BTreeMap::new(),
        offline: false,
        refresh: false,
        quiet: false,
        info: false,
        parallel: true,
        workers: util::default_workers(),
        excludes: Vec::new(),
        configuration: None,
        args: None,
        tests: Vec::new(),
        stacktrace: false,
        migrate_replace_gradlew: false,
        migrate_dry_run: false,
        migrate_warm_cache: false,
        migrate_bundle: false,
        force: false,
    };

    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].clone();
        i += 1;
        let take_value = |name: &str, i: &mut usize| -> Result<String> {
            if *i >= args.len() {
                bail!("option '{}' requires a value", name);
            }
            let value = args[*i].clone();
            *i += 1;
            Ok(value)
        };
        match arg.as_str() {
            "-h" | "--help" | "-?" | "--?" => return Ok(ParseOutcome::PrintHelp),
            "-v" | "--version" => return Ok(ParseOutcome::PrintVersion),
            "-p" | "--project-dir" | "--project-dir=" => {
                let value = take_value("--project-dir", &mut i)?;
                opts.project_dir = PathBuf::from(value);
            }
            "-q" | "--quiet" => opts.quiet = true,
            "-i" | "--info" | "--debug" => opts.info = true,
            "--offline" => opts.offline = true,
            "--refresh-dependencies" => opts.refresh = true,
            "--parallel" => opts.parallel = true,
            "--no-parallel" => opts.parallel = false,
            "--stacktrace" | "-s" => opts.stacktrace = true,
            "--color" => {
                let value = take_value("--color", &mut i)?;
                util::set_color_mode(&value)?;
            }
            "--replace-gradlew" => opts.migrate_replace_gradlew = true,
            "--dry-run" => opts.migrate_dry_run = true,
            "--warm-cache" => opts.migrate_warm_cache = true,
            "--bundle" => opts.migrate_bundle = true,
            "--force" => opts.force = true,
            "--no-daemon" | "--daemon" | "--no-build-cache" | "--build-cache"
            | "--offline-mode" => {}
            "-j" | "--max-workers" => {
                let value = take_value("--max-workers", &mut i)?;
                opts.workers = value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| anyhow!("invalid worker count '{}'", value))?;
            }
            "-x" | "--exclude-task" => {
                let value = take_value("--exclude-task", &mut i)?;
                opts.excludes.push(value);
            }
            "--configuration" | "-c" => {
                opts.configuration = Some(take_value("--configuration", &mut i)?);
            }
            "--args" => {
                opts.args = Some(take_value("--args", &mut i)?);
            }
            "--tests" => {
                opts.tests.push(take_value("--tests", &mut i)?);
            }
            "--console" | "--warning-mode" | "--java-home" => {
                let _ = take_value(&arg, &mut i)?;
            }
            "--" => {
                while i < args.len() {
                    opts.tasks.push(args[i].clone());
                    i += 1;
                }
            }
            other => {
                if let Some(value) = other.strip_prefix("--project-dir=") {
                    opts.project_dir = PathBuf::from(value);
                } else if let Some(value) = other.strip_prefix("--max-workers=") {
                    opts.workers = value
                        .parse::<usize>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| anyhow!("invalid worker count '{}'", value))?;
                } else if let Some(value) = other.strip_prefix("--args=") {
                    opts.args = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--tests=") {
                    opts.tests.push(value.to_string());
                } else if let Some(value) = other.strip_prefix("--configuration=") {
                    opts.configuration = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--color=") {
                    util::set_color_mode(value)?;
                } else if let Some(value) = other.strip_prefix("--console=") {
                    let _ = value;
                } else if let Some(value) = other.strip_prefix("--warning-mode=") {
                    let _ = value;
                } else if let Some(value) = other.strip_prefix("--exclude-task=") {
                    opts.excludes.push(value.to_string());
                } else if let Some(value) = other.strip_prefix("-P") {
                    let value = if value.is_empty() {
                        take_value("-P", &mut i)?
                    } else {
                        value.to_string()
                    };
                    let (key, val) = split_property(&value);
                    opts.cli_props.insert(key, val);
                } else if let Some(value) = other.strip_prefix("-D") {
                    let value = if value.is_empty() {
                        take_value("-D", &mut i)?
                    } else {
                        value.to_string()
                    };
                    let (key, val) = split_property(&value);
                    opts.system_props.insert(key, val);
                } else if other.starts_with('-') && other != "-" {
                    bail!(
                        "unknown command-line option '{}' (run `glasew --help` for available options)",
                        other
                    );
                } else {
                    opts.tasks.push(other.to_string());
                }
            }
        }
    }

    if opts.tasks.is_empty() {
        opts.tasks.push("help".to_string());
    }
    Ok(ParseOutcome::Run(opts))
}

fn split_property(raw: &str) -> (String, String) {
    match raw.split_once('=') {
        Some((k, v)) => (k.trim().to_string(), v.to_string()),
        None => (raw.trim().to_string(), String::new()),
    }
}

pub fn print_version() {
    crate::outln!("glasew {}", env!("CARGO_PKG_VERSION"));
    crate::outln!("A lightweight Gradle-compatible JVM build tool written in Rust.");
    crate::outln!(
        "JDK support: automatically uses JAVA_HOME or javac on PATH; JDK 27 is fully supported."
    );
}

pub fn print_help() {
    crate::outln!(
        r#"glasew {} - 轻量级、Rust 实现的 Gradle 兼容构建工具

用法:
  glasew [选项] [任务...]

常用任务:
  build              编译、打包并运行测试（最常用）
  assemble           编译并打包 jar
  check              运行测试
  test               运行测试（JUnit Platform / JUnit 4）
  jar                生成 build/libs/<name>[-<version>].jar
  run                运行 application 插件配置的 mainClass
  classes            编译主代码并处理资源
  compileJava        仅编译主 Java 源码
  clean              删除 build 目录

依赖与信息:
  dependencies       显示依赖树
  tasks              列出可用任务
  projects           列出工程及子工程
  migrate            自动迁移 Gradle 工程（分析兼容性、生成 glasew.toml 与 ./glasew 启动脚本）
  help               显示本帮助

选项:
  -p, --project-dir <dir>      指定工程目录（默认当前目录，向上查找 settings.gradle[.kts]）
  -P<key>=<value>              设置 Gradle 工程属性
  -D<key>=<value>              设置 JVM 系统属性
  -x, --exclude-task <task>    排除任务（可多次指定）
  -c, --configuration <name>   dependencies 任务显示的配置
      --args "<args>"          run 任务的程序参数，例如 --args="--port 8080"
      --tests <pattern>        test 任务过滤测试类（可多次指定）
      --offline                仅使用本地缓存与本地仓库，不访问网络
      --color <auto|always|never>
                               彩色输出控制（默认 auto；也支持 GLASEW_COLOR / NO_COLOR / CLICOLOR_FORCE）
      --refresh-dependencies   重新检查动态版本与 SNAPSHOT 元数据
  -j, --max-workers <n>        并行解析/下载/任务执行的线程数
      --parallel               并行执行无依赖任务（默认开启）
      --no-parallel            顺序执行任务
  -q, --quiet                  安静模式
  -i, --info                   显示依赖解析与缓存复用统计
  -s, --stacktrace             显示完整错误链
  -v, --version                显示版本信息
  -h, --help                   显示本帮助

migrate 选项:
      --dry-run                只分析并打印将要生成的文件，不写入磁盘
      --replace-gradlew        备份原 gradlew / gradlew.bat 并用 glasew 启动脚本替换
      --bundle                 把当前 glasew 二进制复制到 gradle/glasew/ 以便随仓库提交
      --warm-cache             迁移时预先解析依赖并准备 Loom 缓存
      --force                  覆盖非 glasew 生成的同名文件（原文件备份为 .bak）

支持的构建脚本:
  * Groovy DSL: build.gradle / settings.gradle
  * Kotlin DSL: build.gradle.kts / settings.gradle.kts（常用子集）
  * 版本目录: gradle/libs.versions.toml
  * 核心插件: java, java-library, application, base
  * Maven 仓库: mavenCentral(), google(), gradlePluginPortal(), mavenLocal(),
    自定义 maven {{ url = ... }}（支持 username/password 凭据）
  * 依赖配置: api, implementation, compileOnly, compileOnlyApi, runtimeOnly,
    annotationProcessor, testImplementation, testCompileOnly, testRuntimeOnly,
    testAnnotationProcessor, constraints, platform(), enforcedPlatform(),
    project(...), files(...), fileTree(...), libs.* 版本目录引用
  * 可执行 jar 清单: jar {{ manifest {{ attributes 'Main-Class': ... }} }}
  * 条件依赖: if (...) {{ ... }} else {{ ... }}
  * 自定义 Copy / Zip 任务: tasks.register('x', Copy|Zip) {{ from(...); into(...); include/exclude; eachFile; rename; zipTree; dependsOn }}
  * processResources 占位符: filesMatching([...]) {{ expand properties }}；jar {{ from(...) {{ rename ... }}; exclude ... }}
  * Fabric Loom / Minecraft 项目: 自动自举或复用 Minecraft/Fabric Loader 缓存，
    支持 build / test / jar / sourcesJar / devJar / remapJar / downloadAssets / genSources /
    runClient / runServer 以及 loom {{ runs {{ ... }} }} 自定义运行配置（--args 可传程序参数）
  * 明确不支持: Android 项目构建（检测到 com.android.* 插件会报错并终止；仅支持 Java/JVM 与 Minecraft/Fabric Loom 项目）
"#,
        env!("CARGO_PKG_VERSION")
    );
}
