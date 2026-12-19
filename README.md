# glasew

**glasew** 是一个用 Rust 编写的轻量级、Gradle 兼容的 JVM 构建工具。它直接读取 Gradle 工程的
`settings.gradle[.kts]`、`build.gradle[.kts]` 和 `gradle/libs.versions.toml`，用 Rust 完成脚本解析、
依赖图计算、并行下载、缓存复用、增量检查、jar 打包和任务调度，并调用已安装的 JDK 完成 Java 编译与测试运行。

- 项目 / 可执行文件名称：`glasew`（与工程文件夹同名）
- 默认工程名：未在 `settings.gradle[.kts]` 中设置 `rootProject.name` 时，**项目名称就是所在文件夹名称**
- 单个 release 可执行文件约 **2.9 MB**；Unix 上按需启动 javac 编译守护进程并在空闲 30 分钟后自动退出（`GLASEW_NO_JAVAC_DAEMON=1` 可完全关闭）
- 完整支持 **JDK 27**（`--release 27`、工具链、注解处理、测试运行）

> 目标不是复刻 Gradle 的全部 API，而是覆盖 Java/JVM 工程最常用的 Gradle 构建路径，
> 做到“拿来即用、启动快、依赖下载快、缓存复用充分”。

---

## 快速开始

### GitHub Releases

项目地址：<https://github.com/Crythst/glasew>，分发仅通过 GitHub Releases：
<https://github.com/Crythst/glasew/releases>

```bash
# 下载 Linux x86_64 可执行文件
curl -LO https://github.com/Crythst/glasew/releases/download/v0.1.0/glasew-0.1.0-x86_64-unknown-linux-gnu
chmod +x glasew-0.1.0-x86_64-unknown-linux-gnu
./glasew-0.1.0-x86_64-unknown-linux-gnu --version
```

Release 同时提供源码压缩包 `glasew-0.1.0.tar.gz` 与 `SHA256SUMS`。

### 从源码编译

```bash
# 编译 release 版本
cargo build --release
# 可执行文件位于 target/release/glasew

# 在 Gradle 工程目录执行
/path/to/glasew build
/path/to/glasew run --args="hello world"
/path/to/glasew test --tests '*CalculatorTest'
/path/to/glasew dependencies --configuration runtimeClasspath

# 或指定工程目录（默认从当前目录向上查找 settings.gradle[.kts]）
glasew -p /path/to/project clean build

# 已有 Gradle 工程一键迁移（生成 ./glasew 启动脚本与 glasew.toml）
glasew -p /path/to/gradle-project migrate
# 可选：备份并替换 gradlew，使 ./gradlew 也调用 glasew
glasew -p /path/to/gradle-project migrate --replace-gradlew
```

### Arch Linux / AUR

`packaging/aur/` 提供可选的 AUR 打包文件（当前分发以 GitHub Releases 为主）：

- `glasew/PKGBUILD` + `.SRCINFO`：源码发布包（对应 `dist/glasew-0.1.0.tar.gz`）
- `glasew-git/PKGBUILD` + `.SRCINFO`：跟踪上游 git 的 VCS 包
- `packaging/aur/README.md`：上游发布、校验和更新、本地测试与 AUR 提交步骤
- 本地测试：`./packaging/aur/test-local.sh` 或 `./packaging/aur/test-local.sh glasew-git`

依赖：`glibc`；构建依赖：`rust`；可选依赖：`jdk-openjdk`。

仓库自带示例：

```bash
./target/release/glasew -p examples/hello-gradle build run
./target/release/glasew -p examples/kotlin-dsl-catalog build
```

---

## 功能一览

### 构建脚本

| 能力 | 支持情况 |
| --- | --- |
| Groovy DSL | `build.gradle` / `settings.gradle`，常用子集 |
| Kotlin DSL | `build.gradle.kts` / `settings.gradle.kts`，常用子集（含 `tasks.withType<JavaCompile>().configureEach {}`、`mainClass.set(...)`、`attributes["Key"] = ...`、`key to value`） |
| 版本目录 | `gradle/libs.versions.toml`：`versions`、`libraries`、`bundles`、`plugins` 引用 |
| 多工程 | `include`、嵌套路径、`project(':x').projectDir = file(...)`、`allprojects`、`subprojects`、`project(':x') {}` |
| Settings 仓库 | `dependencyResolutionManagement { repositories { ... } }` 全局生效 |
| 外部脚本 | `apply from: 'other.gradle'` / `apply(from = "other.gradle.kts")` |
| 条件与闭包 | `if (...) { ... } else { ... }`（含 `dependencies` 内条件依赖）、闭包字面量 `{ ... }` / `{ a, b -> ... }` 可被解析并安全忽略、Groovy `as` 类型转换（如 `java_version as int`）、`apply from` 脚本中的 `class` 声明会被跳过而不阻断其余脚本 |
| 脚本求值扩展 | `System.getenv()` / `System.getProperty(...)`、`rootProject.file(...).text`、Groovy 正则 `=~` / `==~` / `!~` 与匹配索引 `[0][1]`、`*.` 展开属性、常见字符串/Provider 链式调用 |
| 属性与插值 | `gradle.properties`、`-Pkey=value`、`ORG_GRADLE_PROJECT_*`、`ext {}`、`rootProject.ext.x`、`"${version}"`、`$version`、`findProperty(...)`、`providers.gradleProperty(...).get()` |
| 核心插件 | `java`、`java-library`、`application`、`base`；`maven-publish` / `idea` / `eclipse` 等无构建副作用的插件会被安全忽略；`net.fabricmc.fabric-loom` 提供实验性 Fabric Loom 兼容（见下文） |
| 其他常用 DSL | `base { archivesName = ... }`、`configurations { x { extendsFrom y; transitive = false } }` 配置继承与依赖、`sourceSets { java17 }` 等额外 source set（按 `src/<name>/java` 布局并随 `compileJava` 编译）、`providers.gradleProperty(...).getOrElse(...)`、`file(...).isFile()` 等 |

### 依赖与仓库

- 依赖配置：`api`、`implementation`、`compileOnly`、`compileOnlyApi`、`runtimeOnly`、
  `annotationProcessor`、`testImplementation`、`testCompileOnly`、`testRuntimeOnly`、`testAnnotationProcessor`、`constraints`
- 依赖写法：`g:a:v`、`g:a:v:classifier`、`g:a:v@ext`、缺省版本（由 BOM/约束管理）、
  `platform(...)`、`enforcedPlatform(...)`、`constraints { ... }`、`project(':lib')`、`files(...)`、`fileTree(...)`
- 排除与传递性：`exclude group: ..., module: ...`（Kotlin 命名参数同样支持）、`transitive = false` / `isTransitive = false`
- 仓库：`mavenCentral()`、`google()`、`gradlePluginPortal()`、`mavenLocal()`、`maven { url = ...; credentials { ... } }`、
  本地目录仓库、`file://` 仓库；支持 Basic Auth 凭据
- Maven 模型：父 POM 继承、属性插值、`dependencyManagement`、BOM `import`、optional/scope 过滤、exclusions
- 版本：冲突时默认**最高版本胜出**（Gradle 默认策略）；支持动态版本 `1.+`、`latest.release`、`latest.integration`、
  版本区间 `[1.0,2.0)`、`(,1.0]` 等（读取 `maven-metadata.xml`）；支持时间戳 `-SNAPSHOT` 元数据解析

### 任务

| 任务 | 说明 |
| --- | --- |
| `clean` | 删除各工程 `build` 目录 |
| `compileJava` / `compileTestJava` | 调用 JDK `javac`，支持 `--release`、工具链、注解处理器、增量跳过 |
| `processResources` / `processTestResources` | 复制资源，支持 `srcDirs`、`include`、`exclude`；`processResources` 支持 `inputs.properties` / `filesMatching([...]) { expand ... }` / `expand` 占位符替换（`${key}`） |
| `classes` / `testClasses` | 生命周期聚合任务 |
| `jar` | 纯 Rust 写 ZIP/JAR，支持 `manifest { attributes ... }`、`archiveBaseName`、`archiveVersion`、`archiveFileName`、`destinationDirectory`、`from(...) { rename ... }`、`include` / `exclude`、`duplicatesStrategy = DuplicatesStrategy.EXCLUDE`；Fabric Loom 下自动把 `include(...)` 配置的 jar 嵌入 `META-INF/jars/` |
| `sourcesJar` | `java { withSourcesJar() }` 时自动启用并加入 `assemble`；支持 `tasks.named('sourcesJar') { dependsOn ...; exclude ... }` |
| 自定义 `Copy` / `Zip` / `Jar` / `Exec` / 插件任务 | `tasks.register('name', Copy|Zip|Jar|Exec|ShadowJar|ProGuardTask) { ... }`；`Jar` 默认输出到 `build/libs`，无类型的 `tasks.register('name') { doLast { out.text = src.text } }` 文件复制任务也会执行；Copy/Zip 支持 `from`、`into`、`zipTree`、`configurations.X.collect { zipTree(it) }`、`include` / `exclude`、`eachFile` 路径重写、`rename`、`expand`、`dependsOn`、`duplicatesStrategy`、`destinationDirectory`、`archiveBaseName/Version/Classifier/Extension/FileName`；Exec 支持 `commandLine`、`executable`、`args`、`workingDir`、`onlyIf`；`ShadowJar` / `ProGuardTask` 通过本地 Gradle 插件桥接执行（见下文） |
| `test` | JUnit Platform（5.x / 6.x Console Standalone）与 JUnit 4；支持 `--tests` 过滤、`systemProperty`、`environment`、`jvmArgs`；运行 JUnit Platform Console 时会移除重复的独立 JUnit/OpenTest4J/Apiguardian jar 以避免类身份冲突；成功时默认只显示测试摘要，完整测试日志用 `--info` 或失败时自动输出 |
| `run` | 运行 `application` 插件配置的 `mainClass`，`--args="..."` 传参 |
| `runClient` / `runServer` | Fabric Loom 运行任务：自举/复用 Minecraft、Fabric Loader、natives 与 assets，支持 `loom { runs { ... } }` 自定义 run 配置（`runDir`、`vmArgs`、`programArgs`、`environment`） |
| `assemble` / `check` / `build` | 与 Gradle 生命周期一致：`build = assemble + check`，`check` 运行测试；支持脚本追加 `build.dependsOn finalJar` 等任务依赖，以及 `jar { enabled = false }` |
| `dependencies` | 输出依赖树，冲突显示 `g:a:旧 -> 新`，重复子树标记 `(*)`，支持 `--configuration` |
| `tasks` / `projects` / `help` | 查看任务、工程和帮助 |

Java 编译始终由 JDK 的 `javac` 完成（与 Gradle 本身一致）；脚本解析、依赖解析、下载、缓存、
打包、任务图与测试调度全部是 Rust 实现。

---

## JDK 27 支持

- **活动 JDK 检测**：优先 `JAVA_HOME`，否则使用 `PATH` 上的 `java` / `javac`；支持解析 `27.0.1.x` 以及
  `1.8.0_x` 等版本格式。`JAVA_HOME` 与 `PATH` 指向不同 JDK 时以 `JAVA_HOME` 为准（与 Gradle 行为一致）。
- **工具链**：
  ```groovy
  java {
      toolchain {
          languageVersion = JavaLanguageVersion.of(27)
      }
  }
  ```
  - 本机已安装 JDK 27（`JAVA_HOME`、`GLASEW_JDK_27`、`JDK_27_HOME`、`/usr/lib/jvm`、`~/.gradle/jdks`、
    `~/.sdkman/candidates/java` 等）时直接使用该 JDK；
  - 活动 JDK 更新而目标版本较旧时，自动使用 `javac --release N`（例如 JDK 27/25 编译 Java 17）；
  - 需要比活动 JDK 更新的版本但本机未安装时会给出明确错误，不会静默降级。
- **JDK 27 注解处理**：JDK 23+ 不再隐式扫描 classpath 上的注解处理器。glasew 在没有处理器时显式传
  `-proc:none`；有 `annotationProcessor` 依赖时显式传 `-processorpath`，并支持多工程处理器依赖
  （处理器工程的 classes、resources、运行时依赖都会进入处理器路径）。
- **JDK 27 测试**：使用 JDK 27 运行 JUnit Console 时自动附加 `--enable-final-field-mutation=ALL-UNNAMED`，
  消除 JUnit 1.x shadow picocli 在 JDK 27 上的 final 字段反射警告。
- 也支持 `JavaVersion.VERSION_17`、`sourceCompatibility` / `targetCompatibility`、`options.release`、
  `JavaVersion.current()` 等常见写法。

> 不会自动下载 JDK；请使用本机已安装的 JDK。

---

## 自定义 Copy / Zip / Exec 任务与占位符替换

glasew 支持 Gradle 构建脚本中常见的自定义 Copy / Zip / Exec 任务写法，例如：

```groovy
def generated = layout.buildDirectory.dir('generated/native-resources')

configurations {
    natives
}

dependencies {
    natives "com.example:my-natives:1.0:linux-x86_64"
}

tasks.register('unpack', Copy) {
    from({ configurations.natives.collect { zipTree(it) } }) {
        include 'native/**'
    }
    into generated
}

tasks.register('bundle', Zip) {
    dependsOn tasks.named('jar')
    from({ zipTree(tasks.named('jar').get().archiveFile.get().asFile) })
    from(layout.projectDirectory.dir('src/extra/resources'))
    eachFile { details -> details.path = details.path.replaceFirst('^old/', 'new/') }
    destinationDirectory = layout.buildDirectory.dir('libs')
    archiveBaseName = 'my-app'
    archiveVersion = project.version.toString()
    archiveClassifier = 'dev'
    archiveExtension = 'jar'
    duplicatesStrategy = DuplicatesStrategy.EXCLUDE
}
```

已实现的语义：

- `from(路径 / files(...) / zipTree(archive) / configurations.X.collect { zipTree(it) } / tasks.named('jar') 归档)`；
- `from(...) { include/exclude; eachFile { details -> ... }; rename { ... }; into ...; expand ... }`；
- Copy 任务先清空 `into` 目录再写入；`Zip` 任务生成标准 ZIP，支持自动目录条目；
- `dependsOn` 自动进入任务图；`from` 引用其它任务的归档会自动补充依赖；
- `eachFile` 支持 `details.path = details.path.replaceFirst('^prefix/', 'replacement/')`、`replace('a','b')` 以及直接赋值；
- `rename { 'NEW_NAME' }` 与 `rename('pattern', 'replacement')`；
- `duplicatesStrategy = DuplicatesStrategy.EXCLUDE`（先出现者胜出）；默认同名后者覆盖；
- 任务名、描述、分组会出现在 `glasew tasks` 中，可像内置任务一样用 `glasew <task>`、`-x` 排除或 `:project:task` 指定。

`Exec` 自定义任务会启动本机进程，常用写法：

```groovy
def skipRust = providers.gradleProperty('skipRust').map { it.toBoolean() }.getOrElse(false)

tasks.register('buildRust', Exec) {
    group = 'build'
    description = 'Builds the Rust native library.'
    workingDir = layout.projectDirectory.dir('native')
    commandLine 'cargo', 'build', '--release', '-p', 'crythst-boost-jni'
    onlyIf { !skipRust }
}
```

- `commandLine 'exe', 'arg1', ...` 或 `executable` + `args` 指定命令；
- `workingDir` 指定工作目录，输出直接继承到当前终端；
- `onlyIf { ... }` 为 false 时任务显示 `SKIPPED` 且不执行；
- 支持 `providers.gradleProperty(...).map { ... }.getOrElse(...)`、`System.getProperty(...)` 以及常用字符串方法（`toLowerCase` / `toUpperCase` / `contains` / `startsWith` / `endsWith` / `toBoolean` / `toInteger` 等）。

### Gradle 插件任务桥接（ShadowJar / ProGuardTask）

对于依赖真实 Gradle 插件的任务，glasew 提供一个轻量桥接：启动 Java helper，
隔离加载本机 Gradle 发行版与插件 jar，通过 Gradle `ProjectBuilder` 创建真实插件任务并执行其 action。

- 当前支持：
  - `ShadowJar`（含 `doLast { JarNester.nestJars(...) }` 嵌套 jar 识别与 Loom 缓存回退）：`from`、`include` / `exclude`、`manifest`、`relocate`、`configurations`、归档名/版本/classifier/扩展名/输出目录；
  - `ProGuardTask`：`injars`、`outjars`、`configuration`、`libraryjars`；
  - `dependsOn` 与任务图协作（插件任务仍由 glasew 调度）。
- 运行要求：
  - 本机存在 Gradle wrapper 发行版缓存（`~/.gradle/wrapper/dists`）或系统 Gradle，也可用 `GLASEW_GRADLE_HOME` 指定；
  - 插件 jar 优先复用 Gradle/Maven 本地缓存，否则从 Gradle Plugin Portal / Maven Central 等仓库解析。
- 这是针对常见插件任务的渐进式适配，不是完整的 Gradle 插件运行时；仍不支持任意插件 DSL、`doFirst`/`doLast` 中的任意脚本逻辑（`JarNester.nestJars` 有专门识别）以及自定义任务类。

`processResources` 占位符替换：

```groovy
tasks.named('processResources').configure {
    dependsOn tasks.named('collectNativeLibraries')
    def properties = [
        version: project.version,
        mod_id : project.mod_id
    ]
    inputs.properties(properties)
    filesMatching(['fabric.mod.json']) {
        expand properties
    }
}
```

- `filesMatching(patterns) { expand properties }` 只对匹配的文件生效；`expand properties` 作用于全部资源；
- 支持 `inputs.property "version", project.version` 后在 `expand` 中通过 `inputs.properties.version` 引用；
- 支持 `${key}` 形式占位符，未知占位符保持原样；二进制文件自动跳过；
- 资源指纹包含展开属性，修改 `gradle.properties` 或版本号会触发资源更新。

> 这些能力通过解析构建脚本中的声明式 CopySpec/任务配置实现，而不是执行任意 Groovy 闭包：
> `doLast`、`doFirst`、自定义 `eachFile` 中的任意脚本逻辑、`if` 表达式形式的闭包等仍不支持。

---

## 自动迁移 Gradle 工程（`glasew migrate`）

对于已有 Gradle 工程，glasew 提供一键迁移：

```bash
cd /path/to/gradle-project
/path/to/glasew migrate
```

glasew 直接读取原有的 `settings.gradle[.kts]`、`build.gradle[.kts]`、`gradle.properties` 和
`gradle/libs.versions.toml`，**不会改写或破坏原构建脚本**。`migrate` 做以下事情：

1. **加载并分析工程**
   - 工程/子工程、插件、自定义 `Copy` / `Zip` 任务、Loom runs、版本目录等；
   - 扫描构建脚本中 glasew 尚不支持或仅部分支持的特性并输出警告，例如 `doLast` / `doFirst`、
     未知自定义任务类型、`includeBuild`、Kotlin/Android 插件、`idea` / `eclipse` / `vscode` IDE 任务等；
   - 即使当前构建脚本暂时无法被 glasew 完整加载，也会输出迁移报告并生成启动脚本，同时把加载错误列为警告。
2. **生成迁移文件**
   - `glasew.toml`：迁移元数据（根工程名、工程列表、是否启用 Loom、Loom runs、自定义任务等）；
   - `glasew`：可执行的 Unix 启动脚本。依次尝试 `$GLASEW_BIN` → 工程内 `gradle/glasew/glasew`
     → `PATH` 上的 `glasew`，自动以脚本所在目录为 `-p` 工程目录；
   - `glasew.bat`：Windows 启动脚本，同样优先使用工程内 `gradle\glasew\glasew.exe`；
   - 已存在的非 glasew 生成文件默认跳过，不会覆盖；`--force` 会先备份为 `*.bak` 再覆盖。
3. **可选操作**
   - `--replace-gradlew`：把原 `gradlew` / `gradlew.bat` 备份为 `gradlew.gradle-backup` /
     `gradlew.bat.gradle-backup`，并替换为调用 glasew 的启动脚本；之后 `./gradlew build` 实际执行 glasew；
   - `--bundle`：把当前 glasew 二进制复制到 `gradle/glasew/glasew`（Windows 为 `glasew.exe`），
     使启动脚本不依赖本机路径，可把二进制随仓库一起提交；
   - `--warm-cache`：迁移时预先解析主编译依赖、准备 Loom 运行时/缓存（离线环境下若缓存已存在也可用）；
   - `--dry-run`：只打印报告和将要生成的文件，不写入磁盘。

迁移后在工程目录即可使用：

```bash
./glasew build
./glasew test
./glasew devJar
./glasew runClient
./glasew runServer
```

在 Crythst 副本上实测 `glasew migrate --warm-cache` 输出：

```
glasew Gradle migration report
==============================
Project: Crythst
Root:    /tmp/glasew-crythst
Projects: :
Plugins:  fabric-loom, java, java-library
Custom tasks:
  - collectNativeLibraries (Copy: :)
  - devJar (Zip: :)
  - unpackAndroidAar (Copy: :)
Loom runs: runClient, runServer
...
Generated:
  + glasew.toml
  + glasew
  + glasew.bat
```

之后 `./glasew tasks` / `./glasew build` 可直接运行。

> 迁移不会自动重写不受支持的任意 Groovy/Kotlin 脚本逻辑（如自定义 `doLast` 闭包、自定义插件）；
> 这类内容会在报告里列为警告，需要手工调整或继续用 Gradle。
> **Android 工程会被直接识别为不支持**：`glasew migrate` 打印报告后中止，不生成启动脚本。

---

## Fabric Loom 兼容（实验性）

`net.fabricmc.fabric-loom` 插件已被识别并纳入构建流程。glasew 可以**完全脱离 Gradle 自举 Loom 环境**，
也可以直接复用已有的 Gradle/Loom 缓存（更快，且离线可用）：

- **Minecraft 元数据与 jar**：从 Mojang `version_manifest_v2.json` 获取版本 JSON，下载 client/server jar 并合并成
  `minecraft-merged.jar`；若项目 `.gradle/loom-cache` 或 `~/.gradle/caches/fabric-loom` 已有对应 jar 则直接复用；
- **Minecraft 依赖库**：按版本 JSON 的 `libraries` 下载非 natives 库（优先复用 Gradle 模块缓存），保存到
  `$GLASEW_CACHE_DIR/loom/<mc版本>/libraries/`；
- **Fabric Loader**：从 Fabric Meta 获取
  `https://meta.fabricmc.net/v2/versions/loader/<mc版本>/<loader版本>/profile/json`，下载 Fabric Loader、
  Sponge Mixin、ASM 等；从 Fabric Loader jar 内部提取 `META-INF/jars/mixinextras-fabric-*.jar`，并补充
  JetBrains annotations；
- **Fabric API / 其他依赖**：由 glasew 自身的 Maven 解析器从 `maven.fabricmc.net`、Maven Central、JitPack
  等仓库正常解析，并复用 glasew / Gradle 缓存；
- **运行支持**：为 `runClient` / `runServer` 下载当前 OS 的 natives 并解压；client 首次运行下载/复用
  Minecraft asset index 与 objects；生成与 Loom 等价的启动参数与 Fabric 开发属性；支持 `--args="..."` 透传
  程序参数，支持 `loom { runs { ... } }` 自定义 run（`runDir`、`vmArgs`、`programArgs`、`environment`、`property`）；
- **Loom 辅助任务**：
  - `downloadAssets`：下载/复用 Minecraft asset index 与全部 asset objects；
  - `genSources`（别名 `genSourcesWithVineflower` / `genSourcesWithCfr`）：复用已有 Loom 反编译源码或使用
    Vineflower 1.12.0 反编译 `minecraft-merged.jar`，输出到 `build/loom-cache/minecraft-<版本>-sources.jar`；
    完整反编译 Minecraft 可能需要数分钟甚至更久（取决于 CPU），已有 Loom sources jar 时会直接复用；
  - `remapJar`：`jar` 的别名（新版 official 命名空间无需重映射）；
  - `devJar` 等自定义 Loom 工程任务由 Copy/Zip 任务引擎执行；
- **jar-in-jar**：构建 `jar` 时解析 `include(...)` 配置，把对应 jar 嵌入 `META-INF/jars/<filename>`；
  对不含 `fabric.mod.json` 的普通库 jar，自动生成
  `{"schemaVersion":1,"id":"<group>_<artifact>","version":"...","name":"...","custom":{"fabric-loom:generated":true}}`
  （与 Loom 生成内容一致）；
- **Loom jar 元数据**：
  - `MANIFEST.MF` 自动写入 `Fabric-Mapping-Namespace`、`Fabric-Gradle-Version`、`Fabric-Loom-Version`、
    `Fabric-Mixin-Compile-Extensions-Version`、`Fabric-Minecraft-Version`、`Fabric-Tiny-Remapper-Version`、
    `Fabric-Loader-Version`、`Fabric-Mixin-Version`、`Fabric-Mixin-Group`（Gradle 版本从 `.gradle/` 或 wrapper
    配置探测，Loom 版本取自插件声明，Mixin/Tiny-Remapper 版本取缓存）；
  - 没有 `include(...)` 嵌入 jar 时，`jar` 中的 `fabric.mod.json` 保持 `processResources` 展开后的原样格式；
    存在嵌入 jar 时，将 jar 列表追加到 `jars` 字段（保留原有字段顺序，压缩为单行 JSON 并做 Gson HTML-safe 转义）；
- **Loom 工程资源/打包链路**：配合自定义 `Copy`/`Zip` 任务、`processResources { filesMatching { expand } }`、
  `jar { from(...) }`、`sourcesJar`，可完整跑通资源生成、占位符展开、测试与打包。

使用方式：

- **新环境 / 干净缓存**：直接运行 glasew（需联网首次下载），会自动完成 Loom 自举；之后可 `--offline`；
- **已有 Gradle/Loom 缓存**：自动检测并复用，不重复下载；Minecraft 缓存同时支持工程本地 `build/.gradle/loom-cache` 与全局 `~/.gradle/caches/fabric-loom/minecraftMaven`（包括 Yarn 映射后的 `minecraft-merged` jar）；
- **Loom 测试运行**：为 `fabric-loom` 工程注入 `-Dfabric.mappingPath=<mappings.tiny>`，并让测试类路径包含主输出目录，使 Fabric Loader 的 JUnit 集成测试可以正常发现和执行；
- **Loom Mixin 注解处理**：自动补入 `fabric-mixin-compile-extensions` / `mapping-io` 到 processor path，并为 `fabric-loom` 工程注入 `inMapFileNamedIntermediary`、`outRefMapFile`、`defaultObfuscationEnv=named:intermediary` 等编译参数；
- 缓存目录：`$GLASEW_CACHE_DIR/loom/<mc版本>/`（元数据、合并 jar、libraries、fabric 配套库、natives、assets）。

已用真实 Fabric 工程 [Crythst](../Crythst)（Minecraft 26.4.1、Fabric Loom 1.20.2）验证：

- **完全自举（不使用 Gradle）**：在无 `.gradle` 的干净副本、全新 `GLASEW_CACHE_DIR`、空 `GRADLE_USER_HOME`
  下执行 `clean build`：**成功**，1069/1069 测试通过；`clean build --offline` 热缓存下约 **13.2s**
  （首次启动 javac 编译守护进程时约 19.6s）；
- **复用 Gradle 缓存**：`clean build --offline` 约 **12.2s** 成功，1085/1085 测试通过；
- `unpackAndroidAar`、`collectNativeLibraries` 正确生成 5 个 Android jni 与 11 个 native 资源；
  `processResources` 展开 `fabric.mod.json` 占位符；`jar` 包含 `LICENSE-crythst`、`NOTICE-crythst`、
  `THIRD_PARTY_NOTICES.md`、native 资源与 `META-INF/jars/Libbulletjme-Linux64-23.2.0.jar`，排除测试贴图；
  `sourcesJar` 生成并排除 `native/**`；
- `glasew devJar`：成功生成带 `src/devBuild/resources` 覆盖层的开发 jar；
- `glasew runServer`：成功启动 Minecraft 26.4.1 + Fabric Loader 0.20.1 开发服务端（日志出现
  `Starting minecraft server version 26.4.1` 与 `Done (3.373s)!`），执行 `stop` 后正常退出；
- `glasew runClient`：Fabric Loader、Minecraft、LWJGL 均正常加载并进入 Render thread；在去掉
  `DISPLAY`/`WAYLAND_DISPLAY` 的无视频设备测试中仅因 SDL 无法初始化视频设备而退出，有图形环境时应正常打开窗口。

与 Gradle/Loom 产物的对比（以 Crythst 为例）：

- 主 jar 的 `META-INF/MANIFEST.MF`：**与 Gradle/Loom 逐字节一致**；
- 主 jar 的 `fabric.mod.json`：无嵌入 jar 时**与 Gradle/Loom 逐字节一致**（保留 `processResources` 展开后的格式）；
- 嵌入的 `META-INF/jars/Libbulletjme-Linux64-23.2.0.jar`：条目数量、顺序、每个条目的内容（包括新生成的
  `fabric.mod.json`）完全一致；仅 ZIP 压缩流/时间戳等元数据导致最终字节数与 Gradle 略有差异；
- class 文件与 Gradle 一样默认携带 `-g` 调试信息（LocalVariableTable），字节码指令一致；
  资源内容、sources jar 条目集合与当前源码一致（原始 Gradle 产物较早，部分 class/资源为旧版本）；
- 目录条目集合可能略有不同（不影响类加载与运行）。

有意跳过 / 仍不支持：

- **Mappings / 重映射**：新版 Minecraft 使用 official 命名空间，不需要再生成或应用 mapping；因此 glasew
  不做映射重写，也不对 `include(...)` jar 做重映射；
- **Access Widener**：AW 文件作为普通资源随 jar 打包，Minecraft 侧的宽化依赖 Loom 已预处理并缓存的
  Minecraft jar；glasew 不做 AW 命名空间改写或额外的字节码宽化；
- **IDE 工程生成任务**：`idea` / `vscode` / `eclipse` 等 IDE 同步任务未实现（`genSources` 已通过 Vineflower 支持）；
- **Loom 高级运行特性**：`--demo`、自定义分辨率、quick play 等可选启动 feature 未启用；默认 client/server
  运行、runDir、vmArgs、programArgs、environment、property 可用；
- 任意 Groovy/Kotlin 闭包逻辑、`doLast`/`doFirst` 仍不执行。

---

## 并行与轻量

### 并行依赖下载

- **按层并行拉取 POM**：依赖图 BFS 每一层的 POM 由工作线程并行下载/读取。
- **并行下载构件**：最终需要下载的 jar / classifier 构件并发获取。
- **并行任务执行**：无依赖关系的任务（例如多工程编译、资源处理、不同子工程的 jar）默认并行执行；
  `-j/--max-workers N` 控制线程数，`--no-parallel` 顺序执行。
- **连接数保护 + 重试**：公共 Maven 仓库（尤其 Maven Central）会限制突发并发 TLS 握手。
  glasew 默认把 HTTP 并发连接限制为 4（`GLASEW_HTTP_CONCURRENCY` 可覆盖），失败后退避重试；
  对 Maven Central 的 `repo.maven.apache.org` 与 `repo1.maven.org` 自动互为镜像回退。
- **下载校验**：远端 jar 下载后读取 `.sha1` 并校验（仓库不提供 `.sha1` 时跳过）。

### 依赖复用（多级缓存）

解析顺序（每一步命中后都会尽量以**硬链接**方式放入 glasew 自己的缓存，跨文件系统时退化为复制，
不会重复占用磁盘空间）：

1. **glasew 缓存**：默认 `~/.cache/glasew`，可用 `GLASEW_CACHE_DIR` 或 `XDG_CACHE_HOME` 覆盖
2. **Maven 本地仓库**：`~/.m2/repository`（读取 `~/.m2/settings.xml` 的 `<localRepository>`）
3. **Gradle 模块缓存**：`$GRADLE_USER_HOME/caches/modules-2/files-2.1`（默认 `~/.gradle`），直接复用已有 jar/pom
4. **构建脚本声明的本地仓库**（`file://` / 相对目录）
5. **配置的远端仓库**

缓存布局：

```
~/.cache/glasew/
├── poms/<group>/<artifact>/<version>/<artifact>-<version>.pom
├── jars/<group>/<artifact>/<version>/<artifact>-<version>[-classifier].<ext>
├── metadata/<group>/<artifact>/maven-metadata.xml
└── snapshots/<group>/<artifact>/<version>/<repo-hash>/maven-metadata.xml
```

- release 构件不可变，永久复用；
- `SNAPSHOT` 与 `maven-metadata.xml` 默认 24 小时刷新一次，`--refresh-dependencies` 强制刷新；
- `--offline` 只使用上述本地来源（包括 Gradle / Maven 本地缓存与本地目录仓库），完全不发起网络请求；
  对 Loom 工程首次离线构建也可直接复用 Gradle 缓存（Fabric Loader 由 Loom 兼容层提供，不要求 Gradle 缓存中存在其 POM）；
- 同一模块被多个仓库/路径请求时只下载一次，解析在内存中去重。

### 增量构建

`compileJava`、`compileTestJava`、`processResources`、`processTestResources`、`jar`、`test` 都有输入指纹：

- 编译：源码内容、classpath / processorpath 文件指纹、javac 参数、JDK 版本、注解处理器路径；
- 资源：源文件内容与 include/exclude；
- jar：内容、manifest、目标路径；
- 测试：测试类/资源、运行时 classpath、JVM 参数、系统属性、环境变量、过滤条件、JDK 版本；
- 指纹未变化时输出 `UP-TO-DATE`，不重复执行；没有输入时输出 `NO-SOURCE`。

### javac 编译守护进程

全新启动一个 javac JVM 的启动、类加载与 JIT 预热成本很高（本机约 2 秒），会让全量编译比 Gradle
daemon 慢约 2 倍。glasew 在 Unix 上默认启用一个轻量的 **javac 编译守护进程**：

- 首次编译时自动编译并启动一个极小的 Java helper（`$GLASEW_CACHE_DIR/javac-daemon/`），
  通过 loopback TCP 接收编译请求；
- helper 在同一个 JVM 中反复调用 JDK 的 `javax.tools.JavaCompiler`，保留 javac 类与 JIT 代码热度；
- 空闲 30 分钟自动退出；不修改任何编译语义，仍使用 JDK 自带 javac；
- 守护进程不可用（Windows、被禁用、启动失败）时自动回退到直接启动 `javac` 进程；
- 环境变量：
  - `GLASEW_NO_JAVAC_DAEMON=1`：禁用守护进程；
  - `GLASEW_JAVAC_DAEMON_IDLE=<秒>`：空闲退出时间（默认 1800）；
  - `GLASEW_JAVAC_DAEMON_XMX=<heap>`：helper 最大堆（默认 `2G`）。

实测（同一 Crythst 副本、离线、Gradle 9.9.4 daemon 已预热且未开 configuration cache）：

| 操作 | Gradle 9.9.4 | glasew（javac daemon 预热后） |
| --- | ---: | ---: |
| `tasks` | ~1.5 s | ~0.003 s |
| 无改动 `build` | ~1.2–1.6 s | ~0.44 s |
| `clean compileJava` | ~3.2–3.9 s | ~2.0–3.6 s（首次冷启动 ~8s） |
| `clean test` | ~12.8 s | ~11.6 s |
| `clean build`（1085 测试） | ~23.9 s | ~12.2 s |

> 以上为同一台机器、暖缓存下的实测值，会随 CPU、JDK、源码规模和缓存状态波动；Gradle 开启
> configuration cache 后无改动构建会更快。测试输出默认使用 JUnit Console 的 `summary` 详情，
> `--info` 时显示 `tree`。

### 轻量

- 主进程无 daemon 服务；Unix 上额外存在的只有上述按需启动、空闲自动退出的 javac helper JVM
  （`GLASEW_NO_JAVAC_DAEMON=1` 可关闭，关闭后无任何常驻进程）；
- 依赖尽可能少：`ureq`（HTTP/TLS）、`quick-xml`、`serde`/`serde_json`、`toml`、`zip`、`sha1`、`anyhow`；
- release 剪裁（`opt-level = "z"`、LTO、strip）后约 2.9 MB。

---

## 命令行

```
glasew [选项] [任务...]
```

| 选项 | 说明 |
| --- | --- |
| `-p, --project-dir <dir>` | 工程目录；未显式指定时从当前目录向上查找 `settings.gradle[.kts]` |
| `-P<key>=<value>` | Gradle 工程属性（可多次） |
| `-D<key>=<value>` | JVM 系统属性（可多次） |
| `-x, --exclude-task <task>` | 排除任务，例如 `-x test` 或 `-x :app:test` |
| `-c, --configuration <name>` | `dependencies` 显示的配置 |
| `--args "<args>"` | `run` 的程序参数 |
| `--tests <pattern>` | 测试过滤（通配符，可多次），例如 `--tests '*CalculatorTest'` |
| `--offline` | 仅使用本地缓存 / 仓库 |
| `--refresh-dependencies` | 刷新动态版本元数据与 SNAPSHOT |
| `-j, --max-workers <n>` | 并行度（默认 CPU 核数，最多 16） |
| `--parallel` / `--no-parallel` | 开启 / 关闭任务并行（默认开启） |
| `-q, --quiet` / `-i, --info` | 安静模式 / 输出依赖解析、缓存复用与任务耗时等详细信息 |
| `-s, --stacktrace` | 打印完整错误链 |
| `--color <auto\|always\|never>` | 彩色输出控制（默认 `auto`；也支持 `GLASEW_COLOR` / `NO_COLOR` / `CLICOLOR_FORCE`） |
| `-v, --version` / `-h, --help` | 版本 / 帮助 |

终端彩色输出会区分任务状态（`UP-TO-DATE` 绿色、`SKIPPED` 黄色、`FAILED` 红色、`NO-SOURCE` 暗色）、
`BUILD SUCCESSFUL` / `BUILD FAILED`、错误与警告；重定向到文件或管道时自动关闭，可用 `--color always` 强制启用。
stdout/stderr 管道被下游提前关闭（EPIPE / Broken pipe）时，glasew 会静默忽略输出错误并正常退出，不会 panic 或产生 core dump。

`-P`、`-D` 同时支持 `-P key=value`、`--args=...`、`--tests=...` 等等号形式。

### 任务选择规则

- `glasew build`：在所有拥有 `build` 任务的工程中执行（根工程无 Java 插件时作为空聚合任务）；
- `glasew :app:build` / `glasew :build`：只执行指定工程的任务；
- `glasew clean build`：命令行前面的任务组整体先于后面的任务组执行（`clean` 全部完成后才开始构建，
  且构建子图中的每个任务都会等待 `clean`，不会出现一边清理一边编译的竞争）；
- 构建脚本中的项目依赖会自动建立任务依赖：消费者工程的 `compileJava` / `test` / `run`
  会先构建依赖工程的 `classes`。

---

## 明确不支持：Android 项目构建

glasew **明确不支持 Android 项目构建**（`com.android.application`、`com.android.library`、
`com.android.dynamic-feature`、`com.android.test` 等 Android Gradle Plugin）。这是有意限制，而不是兼容性缺口：

- 在解析构建脚本前就会检测 `com.android.*`，直接报错并终止，不会生成误导性的构建产物：
  ```
  Android project builds are explicitly not supported by glasew (found in build.gradle:2).
  Only Java/JVM and Minecraft/Fabric Loom projects are supported.
  ```
- 通过 `apply plugin: 'com.android.application'` 等方式应用 Android 插件也会得到同样明确的错误；
- `glasew migrate` 检测到 Android 工程（`com.android.*` 或 `AndroidManifest.xml`）时会打印报告并中止迁移，
  不会写入 `glasew` 启动脚本；
- 支持范围仅包括 **Java/JVM 项目** 与 **Minecraft/Fabric Loom（Java 版）项目**；不支持 Kotlin/Scala/Groovy
  编译、Android 构建、原生 Android 工程。

## 支持范围与已知限制

glasew 有意保持小而专注，以下内容**不在当前范围内**，遇到时会报错或给出警告/信息日志：

- 不编译 Kotlin / Scala / Groovy / Android 源码；应用 `kotlin`、`scala`、`groovy`、`war`、`com.android.*`
  插件会直接报错；未知第三方插件给出警告并忽略；
- 不支持任意自定义 Gradle 插件；自定义任务支持 `Copy` / `Zip` / `Exec` 的声明式子集，以及通过桥接执行的
  `ShadowJar` / `ProGuardTask`（见上文）；`doLast`、`doFirst` 仅识别少量已知模式（如 `JarNester.nestJars`），
  其他任意任务类型、`for`/`while` 等通用脚本控制流仍不支持；
  `if`/`else` 仅用于条件配置/条件依赖；
- 闭包字面量只对已识别的模式求值（`zipTree`、`configurations.X.collect`、`eachFile` 路径改写、`rename`、
  `expand` 等），任意 Groovy/Kotlin 闭包代码不会执行；
- `jar` 任务会生成 Loom 的 `Fabric-*` manifest 属性、压缩并处理 `fabric.mod.json`、为嵌入的
  `include(...)` jar 生成 `fabric.mod.json`，但**不做 mapping / 重映射**（新版 Minecraft 不需要）；
- 不实现 `idea`/`eclipse`/`vscode` 等 IDE 同步任务、mappings/重映射和 Access Widener 字节码宽化；
  `genSources`、`downloadAssets`、`remapJar`、`runClient`/`runServer` 等 Loom/Minecraft 任务可用（自举或复用缓存）；
- 不解析 Gradle Module Metadata（`.module`），依赖信息以 Maven POM 为准；
- 不处理 Maven `profiles` 激活、POM `relativePath` 本地父 POM；父 POM 通过仓库 / 缓存获取；
- 不自动下载 JDK；
- 测试不支持 TestNG；Gradle 特有的测试套件、自定义 test listener 等配置不在范围内（`--tests` 类名过滤可用）；
- `jar` 不打包依赖（与 Gradle `jar` 一致，不是 fat jar）；
- `settings.gradle[.kts]` 的 `pluginManagement`、`includeBuild`（复合构建）不支持；
- 不提供 daemon、configuration cache、跨机器构建缓存；
- 不使用 Gradle Wrapper 来启动构建：直接运行 `glasew` 即可；`glasew migrate [--replace-gradlew]`
  可生成 `./glasew` 或把 `./gradlew` 替换为 glasew 启动脚本（原文件自动备份）。

不支持的设置块通常会被忽略并记录 `--info` 日志；但如果某个必需依赖因缺少版本而无法解析，
解析器会给出明确错误而不是静默跳过。

---

## 代码结构

```
src/
├── main.rs          CLI 入口、构建结果汇总
├── cli.rs           参数解析与帮助
├── script.rs        Groovy / Kotlin 构建脚本词法 + 语法解析（AST）
├── eval.rs          表达式求值、属性、插值、版本目录 / 文件集合等值类型
├── catalog.rs       libs.versions.toml 版本目录
├── loader.rs        settings / build 脚本 → 工程模型；插件、仓库、依赖、Java/Jar/Test 配置
├── model.rs         Project / Dependency / Repository 等数据模型
├── classpath.rs     各配置 classpath 组装、工程依赖递归、Fabric Loom 缓存复用、依赖树输出
├── maven/
│   ├── cache.rs     多级缓存复用、HTTP 下载、并发限制、重试、镜像、校验
│   ├── pom.rs       XML 解析、父 POM、属性插值、dependencyManagement、BOM 导入
│   ├── resolver.rs  BFS + 固定点冲突消解、排除、scope、并行 POM/构件解析
│   └── version.rs   Maven 风格版本比较、动态版本与区间
├── jdk.rs           JDK 检测、工具链、--release、运行时选择
├── javac_daemon.rs  持久化 javac 编译守护进程（含 javac_helper/GlasewJavacServer.java）
├── gradle_bridge.rs 可选 Gradle 插件任务桥接（含 gradle_helper/GlasewGradleHost.java、GlasewGradleBridge.java）
├── loom.rs          Fabric Loom 自举（Minecraft/Fabric Meta/natives/assets）与缓存
├── migrate.rs       Gradle 自动迁移：兼容性分析、glasew.toml、glasew wrapper、可选替换 gradlew
├── tasks.rs         compile / resources / jar / sourcesJar / test / run / clean、自定义 Copy/Zip/Exec、占位符与指纹
├── engine.rs        任务图、命令行顺序、并行调度
└── util.rs          哈希、glob、原子写、硬链接、并行 map、日志
tests/integration.rs 端到端测试
examples/            Groovy 与 Kotlin DSL 示例工程
packaging/aur/       AUR 打包文件（glasew、glasew-git、本地测试与 tarball 生成脚本）
dist/                AUR 发布用源码 tarball
```

---

## 测试

```bash
cargo test
```

- 单元测试覆盖脚本解析、版本排序与动态版本、POM/XML、元数据、manifest 换行、glob、并行 map 等；
- 集成测试 `tests/integration.rs` 会用真实的 `glasew` 二进制构建工程，验证
  `build`、`jar`、`run --args`、`UP-TO-DATE` 复用、源码变更后重编译和 `clean`，自定义 `Copy`/`Zip` 任务、
  `eachFile` 路径重写、`dependsOn`、`filesMatching { expand }` 占位符替换，以及
  `glasew migrate`（dry-run、生成 `./glasew`、`--replace-gradlew` 备份与替换、wrapper 实际执行任务、幂等重跑）。

本地还使用以下类型的真实 Gradle 风格工程做过端到端验证（未全部提交到仓库）：

- 多工程 Groovy 构建：`allprojects`、`subprojects`、`project(':lib')`、`java-library` + `application`；
- Kotlin DSL + `libs.versions.toml`（`versions` / `libraries` / `bundles` / `strictly` 约束）；
- JDK 27 工具链、JDK 27 注解处理器（`annotationProcessor project(':processor')` + 生成源码编译）；
- JUnit Jupiter 5.11.4、JUnit Jupiter 6.0.0、JUnit 4.13.2、`--tests` 过滤、`-x test`；
- 自定义 `sourceSets`、`fileTree`、`files`、`sourceCompatibility = 17`、`rootProject.ext`、`apply from:`；
- 依赖冲突（`33.6.0-jre -> 33.8.0-jre`）、exclusions、constraints、动态版本、版本区间；
- 本地目录仓库 + `--offline`、Gradle/Maven 缓存复用、`clean build` 并行顺序；
- Fabric Loom 工程 Crythst（副本中验证）：
  - 复用 Gradle 缓存：`clean build --offline` 成功，1085/1085 测试通过；
  - 无 Gradle 自举（干净副本 + 空 `GRADLE_USER_HOME` + 全新缓存）：`clean build` 成功，1069/1069 测试通过，
    随后 `--offline` 重建成功；
  - `runServer` 成功启动开发服务端并正常停止；`runClient` 在无显示设备环境下加载到 Render thread/LWJGL；
  - Loom 任务 `runClient` / `runServer` / `downloadAssets` / `genSources` / `remapJar` / `devJar` 及 `--args` 可用；
  - `devJar`、`sourcesJar`、自定义 Copy 任务、`jar { from(...) }` / `include` 嵌入、`processResources` 占位符替换、
    Loom manifest/`fabric.mod.json`/嵌入 jar 元数据均验证通过；mappings/重映射按要求跳过。
- Fabric Loom 工程 Crythst-quasar / Crythst-boost（副本中验证）：
  - `Crythst-quasar`：`if (!file(crythstJar).isFile()) { throw new GradleException(...) }` 条件检查与
    `-Pcrythst_jar=...` 覆盖生效；`clean test --offline` 通过 858 个测试；
  - `Crythst-boost`：自定义 `Exec` 任务 `buildRust`、`onlyIf { !skipRust }`、Copy 任务
    `collectNativeLibraries` 与 `processResources` 依赖链路生效；`clean build --offline` 通过并生成包含
    `native/linux/x86_64/libcrythst_boost.so` 与 Android 预编译库的 jar。

---

## License

MIT
