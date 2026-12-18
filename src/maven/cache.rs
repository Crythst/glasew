//! Persistent artifact cache and HTTP downloader.
//!
//! Reuse order for every POM or artifact:
//!   1. glasew's own cache (`~/.cache/glasew` by default)
//!   2. Maven local repository (`~/.m2/repository`)
//!   3. Gradle's module cache (`~/.gradle/caches/modules-2/files-2.1`)
//!   4. local file:// repositories declared in the build
//!   5. configured remote repositories (downloaded in parallel by callers)
//!
//! Files found in an existing cache are hard-linked into glasew's cache when
//! possible, so switching build tools does not re-download dependencies and
//! does not duplicate jars on disk.

use crate::maven::pom::{parse_xml, XmlNode};
use crate::model::{file_url_to_path, ModuleId, Repository};
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

const METADATA_TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Cache,
    MavenLocal,
    GradleCache,
    LocalRepo,
    Remote,
}

#[derive(Clone, Debug, Default)]
pub struct Metadata {
    pub latest: Option<String>,
    pub release: Option<String>,
    pub versions: Vec<String>,
}

#[derive(Default)]
struct AtomicStats {
    poms_remote: AtomicUsize,
    poms_reused: AtomicUsize,
    artifacts_remote: AtomicUsize,
    artifacts_reused: AtomicUsize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FetchStats {
    pub poms_downloaded: usize,
    pub poms_reused: usize,
    pub artifacts_downloaded: usize,
    pub artifacts_reused: usize,
}

impl FetchStats {
    pub fn total_reused(&self) -> usize {
        self.poms_reused + self.artifacts_reused
    }

    pub fn total_downloaded(&self) -> usize {
        self.poms_downloaded + self.artifacts_downloaded
    }
}

/// Bounds concurrent HTTP connections. Public Maven repositories (notably
/// Maven Central) aggressively rate-limit bursts of simultaneous TLS
/// handshakes, so glasew keeps a handful of parallel downloads in flight and
/// reuses keep-alive connections.
struct Semaphore {
    permits: Mutex<usize>,
    available: Condvar,
}

struct Permit<'a> {
    semaphore: &'a Semaphore,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            permits: Mutex::new(permits.max(1)),
            available: Condvar::new(),
        }
    }

    fn acquire(&self) -> Permit<'_> {
        let mut permits = self.permits.lock().unwrap();
        while *permits == 0 {
            permits = self.available.wait(permits).unwrap();
        }
        *permits -= 1;
        Permit { semaphore: self }
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut permits = self.semaphore.permits.lock().unwrap();
        *permits += 1;
        self.semaphore.available.notify_one();
    }
}

pub struct Fetcher {
    cache_dir: PathBuf,
    m2_dir: PathBuf,
    gradle_files_dir: Option<PathBuf>,
    repos: Vec<Repository>,
    agent: ureq::Agent,
    offline: bool,
    refresh: bool,
    raw_poms: Mutex<HashMap<(ModuleId, String), Arc<Vec<u8>>>>,
    stats: AtomicStats,
    download_slots: Semaphore,
}

enum DownloadResult {
    Found(Vec<u8>),
    NotFound,
    Failed(String),
}

#[derive(Clone)]
struct RepoBase {
    url: String,
    credentials: Option<(String, String)>,
}

/// Maven Central is served by two equivalent hosts. If one endpoint resets
/// TLS handshakes under load, retry the same artifact on the other endpoint
/// before reporting a failure.
fn central_mirror(url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("https://repo.maven.apache.org/maven2/") {
        Some(format!("https://repo1.maven.org/maven2/{}", rest))
    } else if let Some(rest) = url.strip_prefix("https://repo1.maven.org/maven2/") {
        Some(format!("https://repo.maven.apache.org/maven2/{}", rest))
    } else {
        None
    }
}

fn repo_bases(repo: &Repository) -> Vec<RepoBase> {
    let mut bases = vec![RepoBase {
        url: repo.url.clone(),
        credentials: repo.credentials.clone(),
    }];
    if let Some(mirror) = central_mirror(&repo.url) {
        bases.push(RepoBase {
            url: mirror,
            credentials: repo.credentials.clone(),
        });
    }
    bases
}

impl Fetcher {
    pub fn new(
        cache_dir: PathBuf,
        repos: Vec<Repository>,
        offline: bool,
        refresh: bool,
        workers: usize,
    ) -> Self {
        let workers = workers.max(2).min(16);
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(Duration::from_secs(60))
            .timeout_write(Duration::from_secs(30))
            .timeout(Duration::from_secs(120))
            .max_idle_connections(workers * 2)
            .max_idle_connections_per_host(workers)
            .user_agent(concat!("glasew/", env!("CARGO_PKG_VERSION")))
            .build();
        let gradle_files_dir = {
            let dir = util::gradle_user_home().join("caches/modules-2/files-2.1");
            if dir.is_dir() {
                Some(dir)
            } else {
                None
            }
        };
        let m2_dir = util::maven_local_repo();
        let http_concurrency = std::env::var("GLASEW_HTTP_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(4)
            .min(workers.max(1));
        Self {
            cache_dir,
            m2_dir,
            gradle_files_dir,
            repos,
            agent,
            offline,
            refresh,
            raw_poms: Mutex::new(HashMap::new()),
            stats: AtomicStats::default(),
            download_slots: Semaphore::new(http_concurrency),
        }
    }

    pub fn stats(&self) -> FetchStats {
        FetchStats {
            poms_downloaded: self.stats.poms_remote.load(Ordering::Relaxed),
            poms_reused: self.stats.poms_reused.load(Ordering::Relaxed),
            artifacts_downloaded: self.stats.artifacts_remote.load(Ordering::Relaxed),
            artifacts_reused: self.stats.artifacts_reused.load(Ordering::Relaxed),
        }
    }

    fn cache_root(&self) -> PathBuf {
        self.cache_dir.clone()
    }

    fn pom_cache_path(&self, module: &ModuleId, version: &str) -> PathBuf {
        self.cache_root()
            .join("poms")
            .join(module.group_path())
            .join(&module.name)
            .join(version)
            .join(format!("{}-{}.pom", module.name, version))
    }

    fn artifact_cache_path(
        &self,
        module: &ModuleId,
        version: &str,
        classifier: Option<&str>,
        ext: &str,
    ) -> PathBuf {
        self.cache_root()
            .join("jars")
            .join(module.group_path())
            .join(&module.name)
            .join(version)
            .join(artifact_filename(&module.name, version, classifier, ext))
    }

    fn metadata_cache_path(&self, module: &ModuleId) -> PathBuf {
        self.cache_root()
            .join("metadata")
            .join(module.group_path())
            .join(&module.name)
            .join("maven-metadata.xml")
    }

    fn snapshot_metadata_path(&self, repo_url: &str, module: &ModuleId, version: &str) -> PathBuf {
        let hash = util::sha1_hex(repo_url.as_bytes());
        self.cache_root()
            .join("snapshots")
            .join(module.group_path())
            .join(&module.name)
            .join(version)
            .join(&hash[..12])
            .join("maven-metadata.xml")
    }

    // ------------------------------------------------------------------
    // Local reuse
    // ------------------------------------------------------------------

    fn find_m2(&self, module: &ModuleId, version: &str, filename: &str) -> Option<PathBuf> {
        let path = self
            .m2_dir
            .join(module.group_path())
            .join(&module.name)
            .join(version)
            .join(filename);
        path.is_file().then_some(path)
    }

    fn find_gradle_cache(
        &self,
        module: &ModuleId,
        version: &str,
        filename: &str,
    ) -> Option<PathBuf> {
        let base = self
            .gradle_files_dir
            .as_ref()?
            .join(&module.group)
            .join(&module.name)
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

    fn find_local_repo(&self, module: &ModuleId, version: &str, filename: &str) -> Option<PathBuf> {
        for repo in &self.repos {
            if !repo.local {
                continue;
            }
            let Some(base) = file_url_to_path(&repo.url) else {
                continue;
            };
            let path = base
                .join(module.group_path())
                .join(&module.name)
                .join(version)
                .join(filename);
            if path.is_file() {
                return Some(path);
            }
        }
        None
    }

    /// Check local sources other than glasew's own cache and hard-link the
    /// first match into the cache. Returns the cache path.
    fn reuse_into_cache(
        &self,
        module: &ModuleId,
        version: &str,
        filename: &str,
        cache_path: &Path,
    ) -> Option<(PathBuf, Source)> {
        let (source_path, source) = if let Some(p) = self.find_m2(module, version, filename) {
            (p, Source::MavenLocal)
        } else if let Some(p) = self.find_gradle_cache(module, version, filename) {
            (p, Source::GradleCache)
        } else if let Some(p) = self.find_local_repo(module, version, filename) {
            (p, Source::LocalRepo)
        } else {
            return None;
        };
        if let Err(err) = util::hardlink_or_copy(&source_path, cache_path) {
            util::info(format!(
                "glasew: warning: could not link {} into cache: {}",
                source_path.display(),
                err
            ));
            return Some((source_path, source));
        }
        Some((cache_path.to_path_buf(), source))
    }

    // ------------------------------------------------------------------
    // HTTP
    // ------------------------------------------------------------------

    fn download(
        &self,
        url: &str,
        credentials: Option<&(String, String)>,
        retries: usize,
    ) -> DownloadResult {
        let mut last_error = String::new();
        let attempts = retries.max(1);
        for attempt in 0..attempts {
            let _permit = self.download_slots.acquire();
            let mut request = self.agent.get(url);
            if let Some((username, password)) = credentials {
                let token = util::base64(format!("{}:{}", username, password).as_bytes());
                request = request.set("Authorization", &format!("Basic {}", token));
            }
            match request.call() {
                Ok(response) => {
                    let mut bytes = Vec::new();
                    match response.into_reader().read_to_end(&mut bytes) {
                        Ok(_) => return DownloadResult::Found(bytes),
                        Err(err) => {
                            last_error = format!("failed reading response: {}", err);
                        }
                    }
                }
                Err(ureq::Error::Status(code, _response)) => {
                    if code == 404 || code == 410 {
                        return DownloadResult::NotFound;
                    }
                    if code == 401 || code == 403 {
                        return DownloadResult::Failed(format!(
                            "HTTP {} (authentication/authorization failed) for {}",
                            code, url
                        ));
                    }
                    last_error = format!("HTTP {} for {}", code, url);
                    if code != 408 && code != 429 && code < 500 {
                        return DownloadResult::Failed(last_error);
                    }
                }
                Err(ureq::Error::Transport(err)) => {
                    last_error = format!("{} for {}", err, url);
                }
            }
            if attempt + 1 < attempts {
                let exp = attempt.min(4) as u32;
                let backoff = (250u64.saturating_mul(1u64 << exp)).min(2500);
                std::thread::sleep(Duration::from_millis(backoff));
            }
        }
        DownloadResult::Failed(last_error)
    }

    fn fetch_remote(
        &self,
        module: &ModuleId,
        version: &str,
        cache_path: &Path,
        base_filename: &str,
        ext: &str,
        classifier: Option<&str>,
        verify_sha1: bool,
    ) -> Result<Option<Source>> {
        if self.offline {
            return Ok(None);
        }
        let mut errors: Vec<String> = Vec::new();
        let is_snapshot = version.ends_with("-SNAPSHOT");
        for repo in &self.repos {
            if repo.local {
                continue;
            }
            let bases = repo_bases(repo);
            let attempts_per_base = if bases.len() > 1 { 3 } else { 6 };
            for base in &bases {
                let base_repo = Repository {
                    url: base.url.clone(),
                    name: repo.name.clone(),
                    local: false,
                    credentials: base.credentials.clone(),
                };
                let mut filenames: Vec<String> = Vec::new();
                if is_snapshot {
                    if let Some(value) =
                        self.snapshot_value(&base_repo, module, version, ext, classifier)
                    {
                        filenames.push(artifact_filename(&module.name, &value, classifier, ext));
                    }
                }
                if !filenames.iter().any(|f| f == base_filename) {
                    filenames.push(base_filename.to_string());
                }
                let mut transport_failure = false;
                for filename in filenames {
                    let url = format!(
                        "{}{}/{}/{}/{}",
                        base.url,
                        module.group_path(),
                        module.name,
                        version,
                        filename
                    );
                    match self.download(&url, base.credentials.as_ref(), attempts_per_base) {
                        DownloadResult::Found(bytes) => {
                            if verify_sha1 {
                                match self.download(
                                    &format!("{}.sha1", url),
                                    base.credentials.as_ref(),
                                    1,
                                ) {
                                    DownloadResult::Found(sha_bytes) => {
                                        let text = String::from_utf8_lossy(&sha_bytes);
                                        let expected: String = text
                                            .trim()
                                            .split_whitespace()
                                            .next()
                                            .unwrap_or("")
                                            .chars()
                                            .filter(|c| c.is_ascii_hexdigit())
                                            .take(40)
                                            .collect::<String>()
                                            .to_ascii_lowercase();
                                        if expected.len() == 40 {
                                            let actual = util::sha1_hex(&bytes);
                                            if actual != expected {
                                                bail!(
                                                    "SHA-1 checksum mismatch for {}: expected {}, got {}",
                                                    url,
                                                    expected,
                                                    actual
                                                );
                                            }
                                        }
                                    }
                                    DownloadResult::NotFound => {}
                                    DownloadResult::Failed(err) => {
                                        util::info(format!(
                                            "glasew: warning: could not verify checksum of {}: {}",
                                            url, err
                                        ));
                                    }
                                }
                            }
                            util::atomic_write(cache_path, &bytes).with_context(|| {
                                format!("failed to store cached file {}", cache_path.display())
                            })?;
                            return Ok(Some(Source::Remote));
                        }
                        DownloadResult::NotFound => continue,
                        DownloadResult::Failed(err) => {
                            errors.push(err);
                            transport_failure = true;
                            break;
                        }
                    }
                }
                if !transport_failure {
                    // Both primary and mirror returned 404 for this repository.
                    break;
                }
            }
        }
        if !errors.is_empty() {
            bail!(
                "failed to download {}:{} ({}) from remote repositories:\n  {}",
                module,
                version,
                base_filename,
                errors.join("\n  ")
            );
        }
        Ok(None)
    }

    fn no_remote_found(&self, module: &ModuleId, version: &str, filename: &str) -> anyhow::Error {
        let repos: Vec<&str> = self.repos.iter().map(|r| r.url.as_str()).collect();
        if self.offline {
            anyhow!(
                "offline mode: {}:{} ({}) was not found in the glasew cache, Maven local repository, Gradle cache or local repositories",
                module,
                version,
                filename
            )
        } else {
            anyhow!(
                "could not find {}:{} ({}) in any configured repository\n  repositories: {}",
                module,
                version,
                filename,
                if repos.is_empty() {
                    "<none declared: add repositories { mavenCentral() }>".to_string()
                } else {
                    repos.join(", ")
                }
            )
        }
    }

    // ------------------------------------------------------------------
    // POMs
    // ------------------------------------------------------------------

    pub fn get_pom_bytes(&self, module: &ModuleId, version: &str) -> Result<Vec<u8>> {
        let key = (module.clone(), version.to_string());
        if let Some(bytes) = self.raw_poms.lock().unwrap().get(&key) {
            return Ok(bytes.as_ref().clone());
        }
        let filename = format!("{}-{}.pom", module.name, version);
        let cache_path = self.pom_cache_path(module, version);
        let source =
            self.fetch_file(module, version, &filename, &cache_path, "pom", None, false)?;
        let bytes = fs::read(&cache_path)
            .with_context(|| format!("failed to read cached POM {}", cache_path.display()))?;
        let _ = source;
        self.raw_poms
            .lock()
            .unwrap()
            .insert(key, Arc::new(bytes.clone()));
        Ok(bytes)
    }

    // ------------------------------------------------------------------
    // Artifacts
    // ------------------------------------------------------------------

    pub fn get_artifact(
        &self,
        module: &ModuleId,
        version: &str,
        classifier: Option<&str>,
        ext: Option<&str>,
    ) -> Result<PathBuf> {
        let ext = ext.unwrap_or("jar");
        let filename = artifact_filename(&module.name, version, classifier, ext);
        let cache_path = self.artifact_cache_path(module, version, classifier, ext);
        let _ = self.fetch_file(
            module,
            version,
            &filename,
            &cache_path,
            ext,
            classifier,
            true,
        )?;
        Ok(cache_path)
    }

    fn fetch_file(
        &self,
        module: &ModuleId,
        version: &str,
        filename: &str,
        cache_path: &Path,
        ext: &str,
        classifier: Option<&str>,
        verify_sha1: bool,
    ) -> Result<Source> {
        let is_pom = ext == "pom";
        let snapshot = version.ends_with("-SNAPSHOT");
        // Release artifacts are immutable and reused even with
        // --refresh-dependencies. Snapshots are refreshed when stale unless
        // running offline.
        if cache_path.is_file() {
            let usable = if snapshot {
                self.offline || (!self.refresh && fresh_within(cache_path, METADATA_TTL))
            } else {
                true
            };
            if usable {
                self.record_reuse(is_pom);
                return Ok(Source::Cache);
            }
        }

        // Maven local, Gradle cache and local file repositories.
        if let Some((_path, source)) = self.reuse_into_cache(module, version, filename, cache_path)
        {
            self.record_reuse(is_pom);
            return Ok(source);
        }

        if self.offline {
            return Err(self.no_remote_found(module, version, filename));
        }

        match self.fetch_remote(
            module,
            version,
            cache_path,
            filename,
            ext,
            classifier,
            verify_sha1,
        )? {
            Some(source) => {
                if source == Source::Remote {
                    if is_pom {
                        self.stats.poms_remote.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.stats.artifacts_remote.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(source)
            }
            None => {
                // A stale snapshot cache entry is better than failing when a
                // snapshot repository no longer serves the old timestamp.
                if cache_path.is_file() && snapshot {
                    self.record_reuse(is_pom);
                    return Ok(Source::Cache);
                }
                Err(self.no_remote_found(module, version, filename))
            }
        }
    }

    fn record_reuse(&self, is_pom: bool) {
        if is_pom {
            self.stats.poms_reused.fetch_add(1, Ordering::Relaxed);
        } else {
            self.stats.artifacts_reused.fetch_add(1, Ordering::Relaxed);
        }
    }

    // ------------------------------------------------------------------
    // Metadata, dynamic versions and snapshots
    // ------------------------------------------------------------------

    pub fn fetch_metadata(&self, module: &ModuleId) -> Result<Option<Metadata>> {
        let cache_path = self.metadata_cache_path(module);
        let cached = cache_path.is_file();
        if cached && (self.offline || (!self.refresh && fresh_within(&cache_path, METADATA_TTL))) {
            let bytes = fs::read(&cache_path)?;
            return Ok(Some(parse_metadata(&bytes)?));
        }
        if self.offline {
            if cached {
                let bytes = fs::read(&cache_path)?;
                return Ok(Some(parse_metadata(&bytes)?));
            }
            return Ok(None);
        }
        let mut had_error: Option<String> = None;
        'repos: for repo in &self.repos {
            if repo.local {
                continue;
            }
            for base in repo_bases(repo) {
                let url = format!(
                    "{}{}/{}/maven-metadata.xml",
                    base.url,
                    module.group_path(),
                    module.name
                );
                match self.download(&url, base.credentials.as_ref(), 3) {
                    DownloadResult::Found(bytes) => {
                        util::atomic_write(&cache_path, &bytes)?;
                        return Ok(Some(parse_metadata(&bytes)?));
                    }
                    DownloadResult::NotFound => continue 'repos,
                    DownloadResult::Failed(err) => had_error = Some(err),
                }
            }
        }
        if cached {
            let bytes = fs::read(&cache_path)?;
            return Ok(Some(parse_metadata(&bytes)?));
        }
        if let Some(err) = had_error {
            bail!(
                "failed to download maven-metadata.xml for {}: {}",
                module,
                err
            );
        }
        Ok(None)
    }

    fn snapshot_value(
        &self,
        repo: &Repository,
        module: &ModuleId,
        version: &str,
        ext: &str,
        classifier: Option<&str>,
    ) -> Option<String> {
        let cache_path = self.snapshot_metadata_path(&repo.url, module, version);
        let parse_cached = || -> Option<String> {
            let bytes = fs::read(&cache_path).ok()?;
            parse_snapshot_version(&bytes, ext, classifier)
        };
        if cache_path.is_file()
            && (self.offline || (!self.refresh && fresh_within(&cache_path, METADATA_TTL)))
        {
            return parse_cached();
        }
        if self.offline {
            return parse_cached();
        }
        let url = format!(
            "{}{}/{}/{}/maven-metadata.xml",
            repo.url,
            module.group_path(),
            module.name,
            version
        );
        match self.download(&url, repo.credentials.as_ref(), 1) {
            DownloadResult::Found(bytes) => {
                let _ = util::atomic_write(&cache_path, &bytes);
                parse_snapshot_version(&bytes, ext, classifier)
            }
            _ => parse_cached(),
        }
    }
}

pub fn artifact_filename(name: &str, version: &str, classifier: Option<&str>, ext: &str) -> String {
    match classifier {
        Some(c) if !c.is_empty() => format!("{}-{}-{}.{}", name, version, c, ext),
        _ => format!("{}-{}.{}", name, version, ext),
    }
}

fn fresh_within(path: &Path, ttl: Duration) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age <= ttl,
        Err(_) => true, // modified in the future: treat as fresh
    }
}

fn parse_metadata(bytes: &[u8]) -> Result<Metadata> {
    let root = parse_xml(bytes).context("invalid maven-metadata.xml")?;
    let versioning = root.child("versioning");
    let mut metadata = Metadata::default();
    if let Some(versioning) = versioning {
        metadata.latest = versioning.child_text("latest").filter(|s| !s.is_empty());
        metadata.release = versioning.child_text("release").filter(|s| !s.is_empty());
        if let Some(versions) = versioning.child("versions") {
            for v in versions.children_named("version") {
                let text = v.text.trim();
                if !text.is_empty() {
                    metadata.versions.push(text.to_string());
                }
            }
        }
    }
    // Fallback for unusually minimal metadata files.
    if metadata.versions.is_empty() {
        if let Some(v) = root.child_text("version") {
            if !v.is_empty() {
                metadata.versions.push(v);
            }
        }
    }
    Ok(metadata)
}

fn parse_snapshot_version(bytes: &[u8], ext: &str, classifier: Option<&str>) -> Option<String> {
    let root = parse_xml(bytes).ok()?;
    find_snapshot_version(&root, ext, classifier)
}

fn find_snapshot_version(node: &XmlNode, ext: &str, classifier: Option<&str>) -> Option<String> {
    if node.name == "snapshotVersion" {
        let node_ext = node.child_text("extension").unwrap_or_default();
        let node_classifier = node.child_text("classifier").unwrap_or_default();
        let classifier_matches = match classifier {
            Some(c) if !c.is_empty() => node_classifier == c,
            _ => node_classifier.is_empty(),
        };
        if node_ext == ext && classifier_matches {
            if let Some(value) = node.child_text("value").filter(|s| !s.is_empty()) {
                return Some(value);
            }
        }
    }
    for child in &node.children {
        if let Some(found) = find_snapshot_version(child, ext, classifier) {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames() {
        assert_eq!(
            artifact_filename("guava", "33.3.1-jre", None, "jar"),
            "guava-33.3.1-jre.jar"
        );
        assert_eq!(
            artifact_filename("netty", "4.1.0", Some("linux-x86_64"), "jar"),
            "netty-4.1.0-linux-x86_64.jar"
        );
    }

    #[test]
    fn metadata_parse() {
        let xml = br#"<metadata><groupId>g</groupId><artifactId>a</artifactId>
          <versioning><latest>2.0</latest><release>2.0</release>
          <versions><version>1.0</version><version>2.0</version></versions>
          </versioning></metadata>"#;
        let m = parse_metadata(xml).unwrap();
        assert_eq!(m.release.as_deref(), Some("2.0"));
        assert_eq!(m.versions, vec!["1.0", "2.0"]);
    }

    #[test]
    fn snapshot_parse() {
        let xml = br#"<metadata><versioning><snapshotVersions>
          <snapshotVersion><extension>pom</extension><value>1.0-20240101.120000-2</value></snapshotVersion>
          <snapshotVersion><extension>jar</extension><value>1.0-20240101.120000-2</value></snapshotVersion>
          </snapshotVersions></versioning></metadata>"#;
        assert_eq!(
            parse_snapshot_version(xml, "jar", None).as_deref(),
            Some("1.0-20240101.120000-2")
        );
        assert_eq!(parse_snapshot_version(xml, "jar", Some("tests")), None);
    }
}
