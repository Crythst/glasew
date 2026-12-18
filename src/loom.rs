//! Self-bootstrapping Fabric Loom runtime support.
//!
//! For Loom projects glasew can either reuse an existing Gradle/Loom cache or
//! prepare everything itself from public metadata:
//!   * Mojang version manifest -> version JSON (`mojang_minecraft_info.json`)
//!   * Minecraft client + server jars -> merged `minecraft-merged.jar`
//!   * Mojang library artifacts listed in the version JSON
//!   * Fabric Meta loader profile -> Fabric Loader, Sponge Mixin, ASM, ...
//!   * MixinExtras extracted from the nested jar inside Fabric Loader
//!   * JetBrains annotations (Loom's compile-time helper dependency)
//!
//! Everything is stored under `$GLASEW_CACHE_DIR/loom/<minecraft-version>/`.

use crate::model::{DepKind, Project};
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const VERSION_MANIFEST_URL: &str =
    "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
const FABRIC_META_URL: &str = "https://meta.fabricmc.net/v2/versions/loader";
const MAVEN_CENTRAL: &str = "https://repo1.maven.org/maven2";
const JETBRAINS_ANNOTATIONS_VERSION: &str = "26.0.2";

#[derive(Clone, Debug)]
pub struct LoomRuntime {
    pub mc_version: String,
    pub loader_version: String,
    pub minecraft_jar: PathBuf,
    pub library_jars: Vec<PathBuf>,
    pub fabric_jars: Vec<PathBuf>,
    pub version_json: PathBuf,
    pub assets_dir: PathBuf,
    pub asset_index: String,
}

fn dependency_version(project: &Project, group: &str, name: &str) -> Option<String> {
    project.dependencies.iter().find_map(|entry| {
        if let DepKind::Module(coord) = &entry.kind {
            if coord.module.group == group && coord.module.name == name {
                return coord.version.clone();
            }
        }
        None
    })
}

fn minecraft_version(project: &Project) -> Result<String> {
    project
        .dependencies
        .iter()
        .find_map(|entry| {
            if entry.config == "minecraft" {
                if let DepKind::Module(coord) = &entry.kind {
                    if coord.module.group == "com.mojang" && coord.module.name == "minecraft" {
                        return coord.version.clone();
                    }
                }
            }
            None
        })
        .ok_or_else(|| {
            anyhow!(
                "fabric-loom is applied to project {} but no `minecraft` dependency was found",
                project.path
            )
        })
}

fn loader_version(project: &Project) -> Result<String> {
    dependency_version(project, "net.fabricmc", "fabric-loader").ok_or_else(|| {
        anyhow!(
            "fabric-loom project {} does not declare net.fabricmc:fabric-loader",
            project.path
        )
    })
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(120))
        .timeout_write(Duration::from_secs(30))
        .timeout(Duration::from_secs(240))
        .user_agent(concat!("glasew/", env!("CARGO_PKG_VERSION")))
        .build()
}

fn fetch_bytes(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let mut last_error = String::new();
    for attempt in 0..5u32 {
        match agent.get(url).call() {
            Ok(response) => {
                let mut bytes = Vec::new();
                response
                    .into_reader()
                    .read_to_end(&mut bytes)
                    .with_context(|| format!("failed to read response from {}", url))?;
                return Ok(bytes);
            }
            Err(ureq::Error::Status(code, _)) => {
                if code == 404 || code == 410 {
                    bail!("HTTP {} for {}", code, url);
                }
                last_error = format!("HTTP {} for {}", code, url);
                if code != 408 && code != 429 && code < 500 {
                    break;
                }
            }
            Err(ureq::Error::Transport(err)) => {
                last_error = format!("{} for {}", err, url);
            }
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(250 * (1u64 << attempt.min(3))));
        }
    }
    bail!("failed to download {}: {}", url, last_error)
}

fn verify_sha1(bytes: &[u8], expected: Option<&str>, label: &str) -> Result<()> {
    if let Some(expected) = expected {
        let expected = expected.trim().to_ascii_lowercase();
        if !expected.is_empty() {
            let actual = util::sha1_hex(bytes);
            if actual != expected {
                bail!(
                    "SHA-1 mismatch for {}: expected {}, got {}",
                    label,
                    expected,
                    actual
                );
            }
        }
    }
    Ok(())
}

/// Ensure a cached file exists, fetching it from `url` when necessary.
fn ensure_file(
    agent: &ureq::Agent,
    url: &str,
    dest: &Path,
    sha1: Option<&str>,
    label: &str,
    offline: bool,
) -> Result<()> {
    if dest.is_file() {
        return Ok(());
    }
    if offline {
        bail!(
            "offline mode: Loom runtime file {} is missing from the glasew cache ({})",
            label,
            dest.display()
        );
    }
    util::info(format!("glasew: fabric-loom: downloading {}", label));
    let bytes = fetch_bytes(agent, url)?;
    verify_sha1(&bytes, sha1, label)?;
    util::atomic_write(dest, &bytes).with_context(|| format!("failed to write {}", dest.display()))
}

fn find_gradle_module_jars(
    group: &str,
    artifact: &str,
    version: &str,
    filename: &str,
) -> Option<PathBuf> {
    let base = util::gradle_user_home()
        .join("caches/modules-2/files-2.1")
        .join(group)
        .join(artifact)
        .join(version);
    let entries = fs::read_dir(&base).ok()?;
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
    None
}

fn highest_cached_gradle_jar(group: &str, artifact: &str) -> Option<(String, PathBuf)> {
    let base = util::gradle_user_home()
        .join("caches/modules-2/files-2.1")
        .join(group)
        .join(artifact);
    let mut versions: Vec<String> = fs::read_dir(&base)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
        .collect();
    versions.sort_by(|a, b| crate::maven::version::compare_versions(a, b));
    for version in versions.iter().rev() {
        let filename = format!("{}-{}.jar", artifact, version);
        if let Some(path) = find_gradle_module_jars(group, artifact, version, &filename) {
            return Some((version.clone(), path));
        }
    }
    None
}

fn parse_maven_name(name: &str) -> Option<(String, String, String, Option<String>)> {
    let parts: Vec<&str> = name.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    Some((
        parts[0].to_string(),
        parts[1].to_string(),
        parts[2].to_string(),
        parts.get(3).map(|s| s.to_string()),
    ))
}

fn maven_relative_path(
    group: &str,
    artifact: &str,
    version: &str,
    classifier: Option<&str>,
) -> String {
    let file = match classifier {
        Some(c) if !c.is_empty() => format!("{}-{}-{}.jar", artifact, version, c),
        _ => format!("{}-{}.jar", artifact, version),
    };
    format!(
        "{}/{}/{}/{}",
        group.replace('.', "/"),
        artifact,
        version,
        file
    )
}

fn read_json(path: &Path) -> Result<serde_json::Value> {
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
}

/// Fetch (or reuse) the Mojang version JSON for `mc_version`.
fn ensure_version_json(
    agent: &ureq::Agent,
    cache_root: &Path,
    mc_version: &str,
    offline: bool,
) -> Result<PathBuf> {
    let dest = cache_root.join("mojang_minecraft_info.json");
    if dest.is_file() {
        return Ok(dest);
    }
    // Reuse an existing Gradle/Loom metadata cache when available.
    let gradle_meta = util::gradle_user_home()
        .join("caches/fabric-loom")
        .join(mc_version)
        .join("mojang_minecraft_info.json");
    if gradle_meta.is_file() {
        if let Err(err) = util::hardlink_or_copy(&gradle_meta, &dest) {
            util::info(format!(
                "glasew: could not copy cached Loom metadata: {}",
                err
            ));
            return Ok(gradle_meta);
        }
        return Ok(dest);
    }
    if offline {
        bail!(
            "offline mode: no Minecraft {} metadata in the glasew or Gradle cache; run once online (or Gradle) to prepare Loom",
            mc_version
        );
    }
    util::info(format!(
        "glasew: fabric-loom: fetching Mojang version metadata for Minecraft {}",
        mc_version
    ));
    let manifest_bytes = fetch_bytes(agent, VERSION_MANIFEST_URL)?;
    let manifest: serde_json::Value =
        serde_json::from_slice(&manifest_bytes).context("invalid Mojang version manifest")?;
    let versions = manifest
        .get("versions")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("Mojang version manifest has no versions array"))?;
    let version_url = versions
        .iter()
        .find(|v| v.get("id").and_then(|id| id.as_str()) == Some(mc_version))
        .and_then(|v| v.get("url").and_then(|u| u.as_str()))
        .ok_or_else(|| {
            anyhow!(
                "Minecraft version {} was not found in Mojang manifest",
                mc_version
            )
        })?;
    let version_bytes = fetch_bytes(agent, version_url)?;
    let _: serde_json::Value =
        serde_json::from_slice(&version_bytes).context("invalid Mojang version JSON")?;
    util::atomic_write(&dest, &version_bytes)?;
    Ok(dest)
}

fn merge_minecraft_jars(client: &Path, server: &Path, dest: &Path) -> Result<()> {
    util::info(format!(
        "glasew: fabric-loom: merging Minecraft client and server jars into {}",
        dest.display()
    ));
    let tmp = util::temp_sibling(dest);
    let result = (|| -> Result<()> {
        let file = fs::File::create(&tmp)?;
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let mut written: HashSet<String> = HashSet::new();

        let mut add_archive = |archive_path: &Path, only_new: bool| -> Result<()> {
            let file = fs::File::open(archive_path)
                .with_context(|| format!("failed to open {}", archive_path.display()))?;
            let mut archive = ZipArchive::new(file)
                .with_context(|| format!("failed to read archive {}", archive_path.display()))?;
            for i in 0..archive.len() {
                let mut entry = archive.by_index(i)?;
                if entry.is_dir() {
                    continue;
                }
                let name = entry.name().to_string();
                if only_new && written.contains(&name) {
                    continue;
                }
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes)?;
                writer.start_file(name.as_str(), options)?;
                writer.write_all(&bytes)?;
                written.insert(name);
            }
            Ok(())
        };
        add_archive(client, false)?;
        add_archive(server, true)?;
        writer
            .finish()
            .context("failed to finish merged Minecraft jar")?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    fs::rename(&tmp, dest).with_context(|| format!("failed to write {}", dest.display()))?;
    Ok(())
}

fn ensure_mojang_jar(
    agent: &ureq::Agent,
    cache_root: &Path,
    mc_version: &str,
    kind: &str,
    offline: bool,
) -> Result<PathBuf> {
    let dest = cache_root.join(format!("minecraft-{}.jar", kind));
    if dest.is_file() {
        return Ok(dest);
    }
    let gradle_cached = util::gradle_user_home()
        .join("caches/fabric-loom")
        .join(mc_version)
        .join(format!("minecraft-{}.jar", kind));
    if gradle_cached.is_file() {
        if util::hardlink_or_copy(&gradle_cached, &dest).is_ok() {
            return Ok(dest);
        }
        return Ok(gradle_cached);
    }
    let metadata = read_json(&cache_root.join("mojang_minecraft_info.json"))?;
    let info = metadata
        .pointer(&format!("/downloads/{}", kind))
        .ok_or_else(|| anyhow!("Minecraft version metadata has no downloads.{} entry", kind))?;
    let url = info
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Minecraft {} download has no url", kind))?;
    let sha1 = info.get("sha1").and_then(|v| v.as_str());
    ensure_file(
        agent,
        url,
        &dest,
        sha1,
        &format!("Minecraft {} jar", kind),
        offline,
    )?;
    Ok(dest)
}

fn ensure_minecraft_merged(
    agent: &ureq::Agent,
    project: &Project,
    cache_root: &Path,
    mc_version: &str,
    offline: bool,
) -> Result<PathBuf> {
    let dest = cache_root.join("minecraft-merged.jar");
    if dest.is_file() {
        return Ok(dest);
    }
    // 1. Reuse the jar Loom prepared in the project's loom-cache.
    let maven_root = project
        .dir
        .join(".gradle/loom-cache/minecraftMaven/net/minecraft");
    if let Some(jar) = find_project_loom_jar(&maven_root, mc_version) {
        if util::hardlink_or_copy(&jar, &dest).is_ok() {
            return Ok(dest);
        }
        return Ok(jar);
    }
    // 2. Reuse a merged jar from Gradle's Loom cache.
    let gradle_merged = util::gradle_user_home()
        .join("caches/fabric-loom")
        .join(mc_version)
        .join("minecraft-merged.jar");
    if gradle_merged.is_file() {
        if util::hardlink_or_copy(&gradle_merged, &dest).is_ok() {
            return Ok(dest);
        }
        return Ok(gradle_merged);
    }
    // 3. Bootstrap from Mojang's client and server jars.
    let client = ensure_mojang_jar(agent, cache_root, mc_version, "client", offline)?;
    let server = ensure_mojang_jar(agent, cache_root, mc_version, "server", offline)?;
    merge_minecraft_jars(&client, &server, &dest)?;
    Ok(dest)
}

fn find_project_loom_jar(maven_root: &Path, mc_version: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(maven_root).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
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
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

/// Extract nested Fabric Loader jars (for example MixinExtras) from
/// `META-INF/jars/*.jar` inside the Fabric Loader jar.
fn extract_nested_loader_jars(loader_jar: &Path, out_dir: &Path) -> Result<Vec<PathBuf>> {
    let file = fs::File::open(loader_jar)
        .with_context(|| format!("failed to open {}", loader_jar.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("failed to read {}", loader_jar.display()))?;
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_string();
        if !name.starts_with("META-INF/jars/") || !name.ends_with(".jar") {
            continue;
        }
        let Some(file_name) = name.rsplit('/').next() else {
            continue;
        };
        let dest = out_dir.join("nested").join(file_name);
        if !dest.is_file() {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            util::atomic_write(&dest, &bytes)?;
        }
        out.push(dest);
    }
    Ok(out)
}

struct PendingDownload {
    url: String,
    dest: PathBuf,
    sha1: Option<String>,
    label: String,
}

fn run_downloads(
    agent: &ureq::Agent,
    downloads: Vec<PendingDownload>,
    offline: bool,
) -> Result<()> {
    if downloads.is_empty() {
        return Ok(());
    }
    if offline {
        bail!(
            "offline mode: {} Loom runtime files are missing from the glasew cache (for example {})",
            downloads.len(),
            downloads[0].label
        );
    }
    let results = util::parallel_map(&downloads, 4, |item| {
        ensure_file(
            agent,
            &item.url,
            &item.dest,
            item.sha1.as_deref(),
            &item.label,
            false,
        )
    });
    for result in results {
        result?;
    }
    Ok(())
}

fn assets_dir_for(project: &Project) -> PathBuf {
    let gradle_assets = util::gradle_user_home().join("caches/fabric-loom/assets");
    if gradle_assets.is_dir() {
        gradle_assets
    } else {
        project.dir.join(".gradle/loom-cache/assets")
    }
}

/// Ensure the Vineflower decompiler jar is available for `genSources`.
pub fn ensure_vineflower(offline: bool) -> Result<PathBuf> {
    let dir = util::glasew_cache_dir().join("loom/tools");
    fs::create_dir_all(&dir)?;
    let dest = dir.join("vineflower-1.12.0.jar");
    let agent = http_agent();
    ensure_file(
        &agent,
        "https://repo1.maven.org/maven2/org/vineflower/vineflower/1.12.0/vineflower-1.12.0.jar",
        &dest,
        Some("85570609a0a5941a7d2918b6260b209de810f66f"),
        "Vineflower 1.12.0",
        offline,
    )?;
    Ok(dest)
}

/// Prepare (or reuse) all Loom runtime artifacts for a Fabric Loom project.
pub fn ensure_runtime(
    project: &Project,
    offline: bool,
    _refresh: bool,
    _workers: usize,
) -> Result<LoomRuntime> {
    let mc_version = minecraft_version(project)?;
    let loader_version = loader_version(project)?;
    let cache_base = util::glasew_cache_dir();
    let cache_root = cache_base.join("loom").join(&mc_version);
    fs::create_dir_all(&cache_root)?;
    let agent = http_agent();

    let version_json = ensure_version_json(&agent, &cache_root, &mc_version, offline)?;
    let metadata = read_json(&version_json)?;
    let raw_asset_index = metadata
        .get("assets")
        .and_then(|v| v.as_str())
        .or_else(|| metadata.pointer("/assetIndex/id").and_then(|v| v.as_str()))
        .unwrap_or(&mc_version)
        .to_string();
    // Loom stores index files as `<minecraft-version>-<asset-index-id>.json`
    // (for example `26.4.1-36.json`) and passes that name as --assetIndex.
    let asset_index = if raw_asset_index.starts_with(&format!("{}-", mc_version)) {
        raw_asset_index
    } else {
        format!("{}-{}", mc_version, raw_asset_index)
    };

    let minecraft_jar =
        ensure_minecraft_merged(&agent, project, &cache_root, &mc_version, offline)?;

    // ---- Mojang library jars ----
    let libraries_root = cache_root.join("libraries");
    let mut library_jars: Vec<PathBuf> = Vec::new();
    let mut pending: Vec<PendingDownload> = Vec::new();
    let mut scheduled: HashSet<PathBuf> = HashSet::new();
    if let Some(libraries) = metadata.get("libraries").and_then(|v| v.as_array()) {
        for lib in libraries {
            let Some(name) = lib.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some((group, artifact, version, classifier)) = parse_maven_name(name) else {
                continue;
            };
            if classifier
                .as_deref()
                .map(|c| c.starts_with("natives"))
                .unwrap_or(false)
            {
                continue;
            }
            let Some(artifact_info) = lib.pointer("/downloads/artifact") else {
                continue;
            };
            let path = artifact_info
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    maven_relative_path(&group, &artifact, &version, classifier.as_deref())
                });
            let dest = libraries_root.join(&path);
            if dest.is_file() {
                library_jars.push(dest);
                continue;
            }
            // Reuse Gradle's module cache when present (fast path).
            let file_name = dest
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if let Some(gradle_jar) =
                find_gradle_module_jars(&group, &artifact, &version, &file_name)
            {
                if util::hardlink_or_copy(&gradle_jar, &dest).is_ok() {
                    library_jars.push(dest);
                    continue;
                }
                library_jars.push(gradle_jar);
                continue;
            }
            let Some(url) = artifact_info.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            if scheduled.insert(dest.clone()) {
                pending.push(PendingDownload {
                    url: url.to_string(),
                    dest: dest.clone(),
                    sha1: artifact_info
                        .get("sha1")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    label: format!("{}:{}:{}", group, artifact, version),
                });
                library_jars.push(dest);
            }
        }
    }

    // ---- Fabric Loader profile / companion jars ----
    let profile_path = cache_root.join(format!("fabric-profile-{}.json", loader_version));
    let profile = if profile_path.is_file() {
        Some(read_json(&profile_path)?)
    } else if offline {
        None
    } else {
        let url = format!(
            "{}/{}/{}/profile/json",
            FABRIC_META_URL, mc_version, loader_version
        );
        util::info(format!(
            "glasew: fabric-loom: fetching Fabric Loader {} profile for Minecraft {}",
            loader_version, mc_version
        ));
        let bytes = fetch_bytes(&agent, &url)?;
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).context("invalid Fabric loader profile JSON")?;
        util::atomic_write(&profile_path, &bytes)?;
        Some(value)
    };

    let fabric_root = cache_root.join("fabric");
    let mut fabric_jars: Vec<PathBuf> = Vec::new();
    let mut loader_jar: Option<PathBuf> = None;
    if let Some(profile) = &profile {
        if let Some(libs) = profile.get("libraries").and_then(|v| v.as_array()) {
            for lib in libs {
                let Some(name) = lib.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some((group, artifact, version, classifier)) = parse_maven_name(name) else {
                    continue;
                };
                let rel_path =
                    maven_relative_path(&group, &artifact, &version, classifier.as_deref());
                let dest = fabric_root.join(&rel_path);
                if !dest.is_file() {
                    let file_name = dest
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if let Some(gradle_jar) =
                        find_gradle_module_jars(&group, &artifact, &version, &file_name)
                    {
                        if util::hardlink_or_copy(&gradle_jar, &dest).is_err() {
                            fabric_jars.push(gradle_jar.clone());
                            if group == "net.fabricmc" && artifact == "fabric-loader" {
                                loader_jar = Some(gradle_jar);
                            }
                            continue;
                        }
                    } else {
                        let base = lib
                            .get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("https://maven.fabricmc.net/");
                        let url = format!("{}/{}", base.trim_end_matches('/'), rel_path);
                        pending.push(PendingDownload {
                            url,
                            dest: dest.clone(),
                            sha1: lib
                                .get("sha1")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            label: format!("{}:{}:{}", group, artifact, version),
                        });
                    }
                }
                fabric_jars.push(dest.clone());
                if group == "net.fabricmc" && artifact == "fabric-loader" {
                    loader_jar = Some(dest);
                }
            }
        }
        // JetBrains annotations: Loom adds it as a compile helper dependency.
        let (group, artifact, version) = (
            "org.jetbrains",
            "annotations",
            JETBRAINS_ANNOTATIONS_VERSION,
        );
        let rel_path = maven_relative_path(group, artifact, version, None);
        let dest = fabric_root.join(&rel_path);
        if !dest.is_file() {
            let file_name = dest
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if let Some(gradle_jar) = find_gradle_module_jars(group, artifact, version, &file_name)
            {
                let _ = util::hardlink_or_copy(&gradle_jar, &dest);
                if !dest.is_file() {
                    fabric_jars.push(gradle_jar);
                } else {
                    fabric_jars.push(dest.clone());
                }
            } else {
                let url = format!("{}/{}", MAVEN_CENTRAL, rel_path);
                pending.push(PendingDownload {
                    url,
                    dest: dest.clone(),
                    sha1: None,
                    label: format!("{}:{}:{}", group, artifact, version),
                });
                fabric_jars.push(dest.clone());
            }
        } else {
            fabric_jars.push(dest.clone());
        }
    } else {
        // Offline without a Fabric profile: reuse companion jars from Gradle's
        // module cache, mirroring the previous behavior.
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
            if let Some((_, path)) = highest_cached_gradle_jar(group, artifact) {
                if group == "io.github.llamalad7" {
                    // MixinExtras is also extracted from the loader jar below.
                }
                fabric_jars.push(path);
            }
        }
        let loader_file = format!("fabric-loader-{}.jar", loader_version);
        if let Some(path) = find_gradle_module_jars(
            "net.fabricmc",
            "fabric-loader",
            &loader_version,
            &loader_file,
        ) {
            push_loader_jar(&mut fabric_jars, &mut loader_jar, path);
        }
    }

    // Download everything that is missing.
    run_downloads(&agent, pending, offline)?;

    // Extract nested jars (MixinExtras) from the Fabric Loader jar.
    if let Some(loader_jar) = &loader_jar {
        let nested = extract_nested_loader_jars(loader_jar, &fabric_root)?;
        fabric_jars.extend(nested);
    }

    util::info(format!(
        "glasew: fabric-loom: runtime ready (Minecraft {}, loader {}, {} libraries, {} Fabric jars)",
        mc_version,
        loader_version,
        library_jars.len(),
        fabric_jars.len()
    ));

    Ok(LoomRuntime {
        mc_version,
        loader_version,
        minecraft_jar,
        library_jars,
        fabric_jars,
        version_json,
        assets_dir: assets_dir_for(project),
        asset_index,
    })
}

fn native_classifier_matches(classifier: &str) -> bool {
    let os = if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "macos"
    };
    let prefix = format!("natives-{}", os);
    if !classifier.starts_with(&prefix) {
        return false;
    }
    if cfg!(target_arch = "aarch64") {
        classifier.contains("arm64")
    } else {
        !classifier.contains("arm64")
    }
}

/// Ensure the native library jars for the current OS are present in the cache.
pub fn ensure_native_jars(
    project: &Project,
    offline: bool,
    _workers: usize,
) -> Result<Vec<PathBuf>> {
    let mc_version = minecraft_version(project)?;
    let cache_root = util::glasew_cache_dir().join("loom").join(&mc_version);
    fs::create_dir_all(&cache_root)?;
    let agent = http_agent();
    let metadata_path = ensure_version_json(&agent, &cache_root, &mc_version, offline)?;
    let metadata = read_json(&metadata_path)?;
    let libraries_root = cache_root.join("libraries");
    let mut jars: Vec<PathBuf> = Vec::new();
    let mut pending: Vec<PendingDownload> = Vec::new();
    let mut scheduled: HashSet<PathBuf> = HashSet::new();
    if let Some(libraries) = metadata.get("libraries").and_then(|v| v.as_array()) {
        for lib in libraries {
            let Some(name) = lib.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some((group, artifact, version, classifier)) = parse_maven_name(name) else {
                continue;
            };
            let Some(classifier) = classifier else {
                continue;
            };
            if !native_classifier_matches(&classifier) {
                continue;
            }
            let Some(artifact_info) = lib.pointer("/downloads/artifact") else {
                continue;
            };
            let path = artifact_info
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    maven_relative_path(&group, &artifact, &version, Some(&classifier))
                });
            let dest = libraries_root.join(&path);
            if dest.is_file() {
                jars.push(dest);
                continue;
            }
            let file_name = dest
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if let Some(gradle_jar) =
                find_gradle_module_jars(&group, &artifact, &version, &file_name)
            {
                if util::hardlink_or_copy(&gradle_jar, &dest).is_ok() {
                    jars.push(dest);
                } else {
                    jars.push(gradle_jar);
                }
                continue;
            }
            let Some(url) = artifact_info.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            if scheduled.insert(dest.clone()) {
                pending.push(PendingDownload {
                    url: url.to_string(),
                    dest: dest.clone(),
                    sha1: artifact_info
                        .get("sha1")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    label: format!("{}:{}:{}:{}", group, artifact, version, classifier),
                });
                jars.push(dest);
            }
        }
    }
    run_downloads(&agent, pending, offline)?;
    Ok(jars)
}

/// Ensure the Minecraft asset index (and optionally all asset objects) are
/// available. Existing Gradle/Loom asset caches are reused when present.
pub fn ensure_assets(
    _project: &Project,
    runtime: &LoomRuntime,
    download_objects: bool,
    offline: bool,
) -> Result<(PathBuf, String)> {
    let key = runtime.asset_index.clone();
    let gradle_assets = util::gradle_user_home().join("caches/fabric-loom/assets");
    let gradle_index = gradle_assets.join("indexes").join(format!("{}.json", key));
    if gradle_index.is_file() {
        return Ok((gradle_assets, key));
    }
    let assets_dir = util::glasew_cache_dir()
        .join("loom")
        .join(&runtime.mc_version)
        .join("assets");
    let indexes = assets_dir.join("indexes");
    fs::create_dir_all(&indexes)?;
    let index_path = indexes.join(format!("{}.json", key));
    let agent = http_agent();
    if !index_path.is_file() {
        let metadata = read_json(&runtime.version_json)?;
        let info = metadata
            .get("assetIndex")
            .ok_or_else(|| anyhow!("Minecraft version metadata has no assetIndex entry"))?;
        let url = info
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Minecraft assetIndex has no url"))?;
        ensure_file(
            &agent,
            url,
            &index_path,
            info.get("sha1").and_then(|v| v.as_str()),
            "Minecraft asset index",
            offline,
        )?;
    }
    if download_objects {
        let index = read_json(&index_path)?;
        if let Some(objects) = index.get("objects").and_then(|v| v.as_object()) {
            let mut pending: Vec<PendingDownload> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for info in objects.values() {
                let Some(hash) = info.get("hash").and_then(|v| v.as_str()) else {
                    continue;
                };
                if !seen.insert(hash.to_string()) {
                    continue;
                }
                let prefix = &hash[..hash.len().min(2)];
                let dest = assets_dir.join("objects").join(prefix).join(hash);
                if dest.is_file() {
                    continue;
                }
                pending.push(PendingDownload {
                    url: format!(
                        "https://resources.download.minecraft.net/{}/{}",
                        prefix, hash
                    ),
                    dest,
                    sha1: Some(hash.to_string()),
                    label: format!("asset {}", hash),
                });
            }
            if !pending.is_empty() {
                util::info(format!(
                    "glasew: fabric-loom: downloading {} Minecraft asset objects (first client run may take a while)",
                    pending.len()
                ));
            }
            run_downloads(&agent, pending, offline)?;
        }
    }
    Ok((assets_dir, key))
}

fn push_loader_jar(
    fabric_jars: &mut Vec<PathBuf>,
    loader_jar: &mut Option<PathBuf>,
    path: PathBuf,
) {
    fabric_jars.push(path.clone());
    *loader_jar = Some(path);
}
