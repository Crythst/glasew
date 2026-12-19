//! End-to-end test: builds a real Gradle-style Kotlin DSL project with the
//! glasew binary, runs it, checks incremental up-to-date behaviour and clean.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_glasew")
}

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "glasew-it-{}-{}-{}",
        name,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn run(dir: &Path, cache: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .env("GLASEW_CACHE_DIR", cache)
        .env("GLASEW_NO_JAVAC_DAEMON", "1")
        .current_dir(dir)
        .output()
        .expect("failed to start glasew")
}

fn text(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn builds_runs_and_reuses_outputs() {
    let root = temp_dir("demo");
    let project = root.join("it-demo");
    let cache = root.join("cache");
    fs::create_dir_all(&project).unwrap();
    write(
        &project.join("build.gradle.kts"),
        r#"
plugins {
    java
    application
}

group = "com.example"
version = "1.2.3"

repositories {
    mavenCentral()
}

application {
    mainClass.set("demo.Main")
}

tasks.jar {
    manifest {
        attributes["Main-Class"] = "demo.Main"
    }
}
"#,
    );
    write(
        &project.join("src/main/java/demo/Main.java"),
        r#"
package demo;

public class Main {
    public static void main(String[] args) {
        String who = args.length > 0 ? args[0] : "world";
        System.out.println("hello " + who + " from " + Main.class.getSimpleName());
    }
}
"#,
    );
    write(
        &project.join("src/main/resources/demo.properties"),
        "answer=42\n",
    );

    // 1. Clean build (no external dependencies, so this works offline).
    let out = run(&project, &cache, &["clean", "build"]);
    let out_text = text(&out);
    assert!(out.status.success(), "build failed:\n{}", out_text);
    assert!(out_text.contains("BUILD SUCCESSFUL"), "{}", out_text);

    let jar = project.join("build/libs/it-demo-1.2.3.jar");
    assert!(jar.is_file(), "jar was not created at {}", jar.display());
    assert!(fs::metadata(&jar).unwrap().len() > 100);

    // 2. Run the application with arguments.
    let out = run(&project, &cache, &["run", "--args=glasew"]);
    let out_text = text(&out);
    assert!(out.status.success(), "run failed:\n{}", out_text);
    assert!(out_text.contains("hello glasew from Main"), "{}", out_text);

    // 3. A second build should reuse everything.
    let out = run(&project, &cache, &["build"]);
    let out_text = text(&out);
    assert!(out.status.success(), "second build failed:\n{}", out_text);
    assert!(out_text.contains("UP-TO-DATE"), "{}", out_text);
    assert!(out_text.contains("0 executed"), "{}", out_text);

    // 4. Changing a source file must trigger recompilation and update the jar.
    write(
        &project.join("src/main/java/demo/Main.java"),
        r#"
package demo;

public class Main {
    public static void main(String[] args) {
        System.out.println("changed");
    }
}
"#,
    );
    let out = run(&project, &cache, &["jar"]);
    let out_text = text(&out);
    assert!(out.status.success(), "jar rebuild failed:\n{}", out_text);
    assert!(out_text.contains("> Task :compileJava"), "{}", out_text);
    assert!(
        !out_text.contains("> Task :compileJava UP-TO-DATE"),
        "{}",
        out_text
    );

    // 5. Clean removes the build directory.
    let out = run(&project, &cache, &["clean"]);
    assert!(out.status.success(), "clean failed:\n{}", text(&out));
    assert!(!project.join("build").exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn custom_copy_zip_and_resource_expansion() {
    let root = temp_dir("copytasks");
    let project = root.join("copy-demo");
    let cache = root.join("cache");
    fs::create_dir_all(&project).unwrap();
    write(
        &project.join("build.gradle"),
        r#"
plugins {
    id 'java'
}

version = '2.5.0'

tasks.register('prepare', Copy) {
    from('input') {
        include '**/*.txt'
        eachFile { details -> details.path = details.path.replaceFirst('^sub/', 'nested/') }
    }
    into layout.buildDirectory.dir('prepared')
}

tasks.register('bundle', Zip) {
    dependsOn tasks.named('prepare')
    from(layout.buildDirectory.dir('prepared')) {
        include '**/*.txt'
        eachFile { details -> details.path = details.path.replaceFirst('^nested/', 'final/') }
    }
    destinationDirectory = layout.buildDirectory.dir('dist')
    archiveBaseName = 'bundle'
    archiveVersion = '1.0'
    archiveExtension = 'zip'
}

tasks.named('processResources').configure {
    def props = [ version: project.version, label: 'demo' ]
    filesMatching(['info.txt']) {
        expand props
    }
}

sourceSets {
    main {
        resources {
            srcDir 'res'
        }
    }
}
"#,
    );
    write(&project.join("input/sub/hello.txt"), "hello from copy\n");
    write(&project.join("input/sub/skip.md"), "not included\n");
    write(
        &project.join("res/info.txt"),
        "v=${version} label=${label} keep=${unknown}\n",
    );
    write(&project.join("res/other.txt"), "raw=${version}\n");

    // Custom Copy task: include + eachFile path rewrite + into provider.
    let out = run(&project, &cache, &["prepare"]);
    assert!(out.status.success(), "prepare failed:\n{}", text(&out));
    let prepared = project.join("build/prepared/nested/hello.txt");
    assert!(
        prepared.is_file(),
        "prepared file missing: {}",
        prepared.display()
    );
    assert!(!project.join("build/prepared/nested/skip.md").exists());

    // Custom Zip task depending on the Copy task: rewrites paths again and
    // uses archiveBaseName/archiveVersion/destinationDirectory.
    let out = run(&project, &cache, &["bundle"]);
    assert!(out.status.success(), "bundle failed:\n{}", text(&out));
    let zip_path = project.join("build/dist/bundle-1.0.zip");
    assert!(zip_path.is_file(), "zip missing: {}", zip_path.display());
    let mut archive = zip::ZipArchive::new(fs::File::open(&zip_path).unwrap()).unwrap();
    let content = {
        let mut entry = archive.by_name("final/hello.txt").expect("rewritten entry");
        let mut content = String::new();
        entry.read_to_string(&mut content).unwrap();
        content
    };
    assert_eq!(content, "hello from copy\n");
    assert!(archive.by_name("nested/hello.txt").is_err());

    // processResources: filesMatching + expand replaces known placeholders
    // and leaves unknown ones untouched.
    let out = run(&project, &cache, &["processResources"]);
    assert!(
        out.status.success(),
        "processResources failed:\n{}",
        text(&out)
    );
    let info = fs::read_to_string(project.join("build/resources/main/info.txt")).unwrap();
    assert_eq!(info, "v=2.5.0 label=demo keep=${unknown}\n");
    let other = fs::read_to_string(project.join("build/resources/main/other.txt")).unwrap();
    assert_eq!(other, "raw=${version}\n");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn migrates_gradle_project_and_generates_wrapper() {
    let root = temp_dir("migrate");
    let project = root.join("mig-demo");
    let cache = root.join("cache");
    fs::create_dir_all(&project).unwrap();
    write(
        &project.join("settings.gradle"),
        "rootProject.name = 'mig-demo'\n",
    );
    write(
        &project.join("build.gradle"),
        r#"
plugins {
    id 'java'
}

repositories {
    mavenCentral()
}

tasks.register('copyDocs', Copy) {
    from('docs') {
        include '**/*.txt'
    }
    into layout.buildDirectory.dir('docs-out')
}
"#,
    );
    write(&project.join("docs/hello.txt"), "migrated docs\n");
    write(&project.join("docs/skip.md"), "not copied\n");
    write(
        &project.join("gradlew"),
        "#!/bin/sh\necho original-gradlew\n",
    );

    // Dry run: analysis only, no files written.
    let out = run(&project, &cache, &["migrate", "--dry-run"]);
    let out_text = text(&out);
    assert!(
        out.status.success(),
        "migrate dry-run failed:\n{}",
        out_text
    );
    assert!(out_text.contains("dry run"), "{}", out_text);
    assert!(out_text.contains("copyDocs (Copy"), "{}", out_text);
    assert!(!project.join("glasew.toml").exists());
    assert!(!project.join("glasew").exists());

    // Real migration with gradlew replacement and a bundled binary.
    let out = run(
        &project,
        &cache,
        &["migrate", "--replace-gradlew", "--bundle"],
    );
    let out_text = text(&out);
    assert!(out.status.success(), "migrate failed:\n{}", out_text);
    let manifest = fs::read_to_string(project.join("glasew.toml")).unwrap();
    assert!(
        manifest.contains("root_project = \"mig-demo\""),
        "{}",
        manifest
    );
    assert!(manifest.contains("copyDocs (Copy"), "{}", manifest);
    assert!(
        manifest.contains("gradle_wrapper_replaced = true"),
        "{}",
        manifest
    );

    let wrapper = project.join("glasew");
    assert!(wrapper.is_file());
    let wrapper_text = fs::read_to_string(&wrapper).unwrap();
    assert!(wrapper_text.contains("Generated by glasew migrate"));
    assert!(wrapper_text.contains("gradle/glasew/glasew"));
    assert!(!wrapper_text.contains("target/release/glasew"));
    let bundled = if cfg!(windows) {
        project.join("gradle/glasew/glasew.exe")
    } else {
        project.join("gradle/glasew/glasew")
    };
    assert!(bundled.is_file());
    let backup = fs::read_to_string(project.join("gradlew.gradle-backup")).unwrap();
    assert!(backup.contains("original-gradlew"), "{}", backup);
    let replaced = fs::read_to_string(project.join("gradlew")).unwrap();
    assert!(replaced.contains("Generated by glasew migrate"));
    assert!(!replaced.contains("original-gradlew"));

    // The generated ./glasew wrapper actually runs the bundled binary against
    // the project directory.
    let out = Command::new(&wrapper)
        .arg("copyDocs")
        .current_dir(&project)
        .env("GLASEW_CACHE_DIR", &cache)
        .env("GLASEW_NO_JAVAC_DAEMON", "1")
        .output()
        .expect("failed to run generated glasew wrapper");
    let out_text = text(&out);
    assert!(out.status.success(), "wrapper run failed:\n{}", out_text);
    assert_eq!(
        fs::read_to_string(project.join("build/docs-out/hello.txt")).unwrap(),
        "migrated docs\n"
    );
    assert!(!project.join("build/docs-out/skip.md").exists());

    // The replaced ./gradlew also invokes glasew now.
    let out = Command::new(project.join("gradlew"))
        .arg("tasks")
        .current_dir(&project)
        .env("GLASEW_CACHE_DIR", &cache)
        .env("GLASEW_NO_JAVAC_DAEMON", "1")
        .output()
        .expect("failed to run replaced gradlew");
    let out_text = text(&out);
    assert!(
        out.status.success(),
        "replaced gradlew failed:\n{}",
        out_text
    );
    assert!(out_text.contains("copyDocs"), "{}", out_text);

    // Re-running migration is idempotent and keeps the original backup.
    let out = run(&project, &cache, &["migrate"]);
    assert!(
        out.status.success(),
        "second migrate failed:\n{}",
        text(&out)
    );
    let backup_after = fs::read_to_string(project.join("gradlew.gradle-backup")).unwrap();
    assert!(backup_after.contains("original-gradlew"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn android_projects_are_explicitly_rejected() {
    let root = temp_dir("android");
    let project = root.join("android-demo");
    let cache = root.join("cache");
    fs::create_dir_all(project.join("app")).unwrap();
    write(&project.join("settings.gradle"), "include ':app'\n");
    write(
        &project.join("app/build.gradle"),
        "plugins {\n    id 'com.android.application' version '8.7.0'\n}\n",
    );

    let out = run(&project, &cache, &["tasks"]);
    let out_text = text(&out);
    assert!(!out.status.success(), "{}", out_text);
    assert!(
        out_text.contains("Android project builds are explicitly not supported"),
        "{}",
        out_text
    );

    let out = run(&project, &cache, &["migrate"]);
    let out_text = text(&out);
    assert!(!out.status.success(), "{}", out_text);
    assert!(
        out_text.contains("Android project builds are explicitly not supported"),
        "{}",
        out_text
    );
    assert!(!project.join("glasew.toml").exists());
    assert!(!project.join("glasew").exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn dependencies_block_supports_scripts_throw_new_exception() {
    let root = temp_dir("depexception");
    let project = root.join("guard-demo");
    let cache = root.join("cache");
    fs::create_dir_all(&project).unwrap();
    write(
        &project.join("build.gradle"),
        r#"
plugins {
    id 'java'
}

dependencies {
    def extraJar = providers.gradleProperty('extra_jar').getOrElse(
            "${rootDir}/libs/extra.jar")
    if (!file(extraJar).isFile()) {
        throw new GradleException(
                "extra jar not found: ${extraJar}\n" +
                        "or pass -Pextra_jar=/absolute/path/to/extra.jar")
    }
    implementation files(extraJar)
}
"#,
    );

    // Missing file must fail during evaluation with the interpolated message
    // from the thrown GradleException (not a parser error).
    let out = run(&project, &cache, &["tasks"]);
    let out_text = text(&out);
    assert!(!out.status.success(), "{}", out_text);
    assert!(out_text.contains("extra jar not found:"), "{}", out_text);
    assert!(
        out_text.contains("or pass -Pextra_jar=/absolute/path/to/extra.jar"),
        "{}",
        out_text
    );
    assert!(!out_text.contains("failed to parse"), "{}", out_text);

    // Providing the file via -P makes the condition false and evaluation pass.
    let override_jar = root.join("override.jar");
    write(&override_jar, "not a real jar, only existence is checked\n");
    let prop = format!("-Pextra_jar={}", override_jar.display());
    let out = run(&project, &cache, &[&prop, "tasks"]);
    let out_text = text(&out);
    assert!(out.status.success(), "{}", out_text);
    assert!(
        out_text.contains("Tasks runnable from root project"),
        "{}",
        out_text
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn exec_custom_task_provider_chain_and_only_if() {
    let root = temp_dir("exec-task");
    let project = root.join("exec-demo");
    let cache = root.join("cache");
    fs::create_dir_all(&project).unwrap();
    write(
        &project.join("build.gradle"),
        r#"
plugins {
    id 'java'
}

def flag = providers.gradleProperty('flag').map { it.toBoolean() }.getOrElse(false)
def osName = System.getProperty('os.name').toLowerCase(Locale.ROOT)

tasks.register('nativeBuild', Exec) {
    group = 'build'
    description = "Runs a custom executable on ${osName}."
    workingDir = layout.projectDirectory.dir('scripts')
    commandLine 'sh', '-c', 'printf "%s" "$PWD" > marker.txt'
    onlyIf { !flag }
}
"#,
    );
    write(&project.join("scripts/.keep"), "");

    let out = run(&project, &cache, &["tasks"]);
    let out_text = text(&out);
    assert!(out.status.success(), "{}", out_text);
    assert!(out_text.contains("nativeBuild"), "{}", out_text);
    assert!(
        out_text.contains("Runs a custom executable on "),
        "{}",
        out_text
    );
    assert!(
        out_text.contains("linux") || out_text.contains("mac") || out_text.contains("windows"),
        "{}",
        out_text
    );

    let out = run(&project, &cache, &["nativeBuild"]);
    let out_text = text(&out);
    assert!(out.status.success(), "{}", out_text);
    assert!(out_text.contains("> Task :nativeBuild"), "{}", out_text);
    let marker = project.join("scripts/marker.txt");
    let content = fs::read_to_string(&marker).unwrap();
    assert!(content.contains("scripts"), "{}", content);

    fs::remove_file(&marker).unwrap();
    let out = run(&project, &cache, &["-Pflag=true", "nativeBuild"]);
    let out_text = text(&out);
    assert!(out.status.success(), "{}", out_text);
    assert!(
        out_text.contains("> Task :nativeBuild SKIPPED"),
        "{}",
        out_text
    );
    assert!(
        !marker.exists(),
        "marker should not be written when onlyIf is false"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn top_level_process_resources_expands_placeholders() {
    let root = temp_dir("pr-expand");
    let project = root.join("expand-demo");
    let cache = root.join("cache");
    fs::create_dir_all(&project).unwrap();
    write(
        &project.join("settings.gradle"),
        "rootProject.name = 'expand-demo'\n",
    );
    write(
        &project.join("build.gradle"),
        r#"
plugins { id 'java' }
version = '1.2.3'

processResources {
    filesMatching('fabric.mod.json') {
        expand 'version': project.version
    }
}
"#,
    );
    write(
        &project.join("src/main/resources/fabric.mod.json"),
        "{\n  \"schemaVersion\": 1,\n  \"id\": \"expand-demo\",\n  \"version\": \"${version}\"\n}\n",
    );

    let out = run(&project, &cache, &["processResources"]);
    let out_text = text(&out);
    assert!(out.status.success(), "{}", out_text);
    let result = fs::read_to_string(project.join("build/resources/main/fabric.mod.json")).unwrap();
    assert!(result.contains("\"version\": \"1.2.3\""), "{}", result);
    assert!(!result.contains("${version}"), "{}", result);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn shadow_jar_plugin_bridge() {
    // This test exercises the optional Gradle plugin bridge against the local
    // Gradle distribution and cached Shadow plugin. Skip when they are absent.
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let has_gradle = home
        .join(".gradle/wrapper/dists")
        .read_dir()
        .map(|mut dirs| dirs.any(|entry| entry.ok().map(|e| e.path().is_dir()).unwrap_or(false)))
        .unwrap_or(false);
    let has_shadow = home
        .join(".gradle/caches/modules-2/files-2.1/com.gradleup.shadow/shadow-gradle-plugin/9.2.2")
        .is_dir();
    if !has_gradle || !has_shadow {
        eprintln!("skipping Gradle plugin bridge test: Gradle/Shadow cache not present");
        return;
    }

    let root = temp_dir("shadow-plugin");
    let project = root.join("shadow-demo");
    let cache = root.join("cache");
    fs::create_dir_all(&project).unwrap();
    write(
        &project.join("settings.gradle"),
        "rootProject.name = 'shadow-demo'\n",
    );
    write(
        &project.join("build.gradle"),
        r#"
plugins {
    id 'java'
    id 'com.gradleup.shadow' version '9.2.2'
}
version = '1.0'

repositories {
    mavenCentral()
}

tasks.register('fatJar', ShadowJar) {
    from sourceSets.main.output
    archiveBaseName = 'demo'
    archiveVersion = project.version
    archiveClassifier = 'fat'
    destinationDirectory = layout.buildDirectory.dir('libs')
    manifest {
        attributes 'Main-Class': 'org.sat4j.test.Foo', 'X-Test': 'yes'
    }
    relocate 'org.sat4j', 'net.fabricmc.loader.impl.lib.sat4j'
    exclude 'about.html'
}
"#,
    );
    write(
        &project.join("src/main/java/org/sat4j/test/Foo.java"),
        "package org.sat4j.test;\npublic class Foo { public static void main(String[] a) {} }\n",
    );
    write(&project.join("src/main/resources/hello.txt"), "hello\n");
    write(&project.join("src/main/resources/about.html"), "about\n");

    let out = run(&project, &cache, &["clean", "fatJar"]);
    let out_text = text(&out);
    assert!(out.status.success(), "{}", out_text);
    assert!(out_text.contains("> Task :fatJar"), "{}", out_text);

    let jar_path = project.join("build/libs/demo-1.0-fat.jar");
    assert!(jar_path.is_file(), "missing {}", jar_path.display());
    let mut archive = zip::ZipArchive::new(fs::File::open(&jar_path).unwrap()).unwrap();
    assert!(archive
        .by_name("net/fabricmc/loader/impl/lib/sat4j/test/Foo.class")
        .is_ok());
    assert!(archive.by_name("org/sat4j/test/Foo.class").is_err());
    assert!(archive.by_name("hello.txt").is_ok());
    assert!(archive.by_name("about.html").is_err());
    let mut manifest = String::new();
    archive
        .by_name("META-INF/MANIFEST.MF")
        .unwrap()
        .read_to_string(&mut manifest)
        .unwrap();
    assert!(
        manifest.contains("Main-Class: org.sat4j.test.Foo"),
        "{}",
        manifest
    );
    assert!(manifest.contains("X-Test: yes"), "{}", manifest);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn groovy_regex_file_text_and_indexing() {
    let root = temp_dir("regex-text");
    let project = root.join("regex-demo");
    let cache = root.join("cache");
    fs::create_dir_all(&project).unwrap();
    write(
        &project.join("settings.gradle"),
        "rootProject.name = 'regex-demo'\n",
    );
    write(
        &project.join("VERSION.txt"),
        "package x;\npublic class VERSION { public static final String VERSION = \"4.5.6\"; }\n",
    );
    write(
        &project.join("build.gradle"),
        r#"
plugins { id 'java' }

def source = rootProject.file('VERSION.txt').text
version = (source =~ /\s+VERSION\s*=\s*"(.*)";/)[0][1]

processResources {
    filesMatching('version.txt') {
        expand 'version': project.version
    }
}
"#,
    );
    write(
        &project.join("src/main/resources/version.txt"),
        "v=${version}\n",
    );

    let out = run(&project, &cache, &["processResources"]);
    let out_text = text(&out);
    assert!(out.status.success(), "{}", out_text);
    let result = fs::read_to_string(project.join("build/resources/main/version.txt")).unwrap();
    assert_eq!(result, "v=4.5.6\n");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn process_resources_from_sources_and_env_ternary() {
    let root = temp_dir("resources-from");
    let project = root.join("resources-from-demo");
    let cache = root.join("cache");
    fs::create_dir_all(&project).unwrap();
    write(
        &project.join("settings.gradle"),
        "rootProject.name = 'resources-from-demo'\n",
    );
    write(
        &project.join("build.gradle"),
        r#"
plugins { id 'java' }

def ENV = System.getenv()
version = '1.0' + (ENV.GLASEW_TEST_SURELY_MISSING_ENV ? '' : '+local')

processResources {
    from('extra/banner.txt') {
        into 'nested'
        rename { 'renamed.txt' }
    }
    filesMatching('info.txt') {
        expand 'version': project.version
    }
}
"#,
    );
    write(&project.join("extra/banner.txt"), "banner\n");
    write(
        &project.join("src/main/resources/info.txt"),
        "v=${version}\n",
    );

    let out = run(&project, &cache, &["processResources"]);
    let out_text = text(&out);
    assert!(out.status.success(), "{}", out_text);
    assert_eq!(
        fs::read_to_string(project.join("build/resources/main/nested/renamed.txt")).unwrap(),
        "banner\n"
    );
    assert_eq!(
        fs::read_to_string(project.join("build/resources/main/info.txt")).unwrap(),
        "v=1.0+local\n"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn closed_stdout_pipe_exits_cleanly() {
    let root = temp_dir("broken-pipe");
    let project = root.join("pipe-demo");
    let cache = root.join("cache");
    fs::create_dir_all(&project).unwrap();
    write(
        &project.join("settings.gradle"),
        "rootProject.name = 'pipe-demo'\n",
    );
    let mut build = String::from("plugins { id 'java' }\n");
    for i in 0..2500 {
        build.push_str(&format!("tasks.register('t{i}', Copy) {{ into 'out' }}\n"));
    }
    write(&project.join("build.gradle"), &build);

    let mut child = Command::new(bin())
        .args(["tasks"])
        .env("GLASEW_CACHE_DIR", &cache)
        .env("GLASEW_NO_JAVAC_DAEMON", "1")
        .current_dir(&project)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn glasew");
    // Close the read end immediately so writing the task list hits EPIPE.
    drop(child.stdout.take());
    let out = child.wait_with_output().expect("failed to wait for glasew");
    assert!(
        out.status.success(),
        "glasew exited abnormally after broken pipe: {:?}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = fs::remove_dir_all(&root);
}
