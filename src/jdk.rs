//! JDK discovery and version handling.
//!
//! glasew uses the active JDK (JAVA_HOME or `java` on PATH) and can compile
//! for older releases with `javac --release N`.  When a newer toolchain than
//! the active JDK is requested, installed JDKs are searched in common
//! locations. JDK 27 and its `--release 27` are first-class.

use anyhow::{anyhow, Result};
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug)]
pub struct Jdk {
    pub java: PathBuf,
    pub javac: PathBuf,
    pub version: u32,
    pub version_output: String,
}

fn executable_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{}.exe", name)
    } else {
        name.to_string()
    }
}

fn parse_major_from_output(output: &str) -> Option<u32> {
    // Prefer the quoted version token: `openjdk version "27.0.1.1"`.
    let token = if let Some(idx) = output.find("version \"") {
        let rest = &output[idx + "version \"".len()..];
        rest.split('"').next().unwrap_or("")
    } else {
        // `javac 27.0.1.1`
        output
            .split_whitespace()
            .find(|tok| {
                tok.chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
            })
            .unwrap_or("")
    };
    parse_major(token)
}

fn parse_major(token: &str) -> Option<u32> {
    let token = token.trim().trim_matches('"');
    let mut parts = token.split(|c: char| c == '.' || c == '_' || c == '-' || c == '+');
    let first = parts.next()?;
    let first_num: u32 = first.parse().ok()?;
    if first_num == 1 {
        // 1.8.0_392 -> 8
        parts.next()?.parse::<u32>().ok()
    } else {
        Some(first_num)
    }
}

fn run_version(java: &Path, javac: &Path) -> Option<(u32, String)> {
    for (program, arg) in [(java, "-version"), (javac, "-version")] {
        if let Ok(output) = Command::new(program).arg(arg).output() {
            let mut text = String::from_utf8_lossy(&output.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
            if let Some(v) = parse_major_from_output(&text) {
                return Some((v, text.trim().to_string()));
            }
        }
    }
    None
}

fn jdk_from_home(home: &Path) -> Option<Jdk> {
    let java = home.join("bin").join(executable_name("java"));
    let javac = home.join("bin").join(executable_name("javac"));
    if !java.is_file() {
        return None;
    }
    let (version, version_output) = run_version(&java, &javac)?;
    Some(Jdk {
        java,
        javac,
        version,
        version_output,
    })
}

fn detect_active_uncached() -> Result<Jdk> {
    let java_home = std::env::var_os("JAVA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if let Some(home) = &java_home {
        let javac = home.join("bin").join(executable_name("javac"));
        if javac.is_file() {
            let java = home.join("bin").join(executable_name("java"));
            if let Some((version, version_output)) = run_version(&java, &javac) {
                return Ok(Jdk {
                    java,
                    javac,
                    version,
                    version_output,
                });
            }
        }
    }
    // Fall back to executables on PATH.
    let java = PathBuf::from(executable_name("java"));
    let javac = PathBuf::from(executable_name("javac"));
    let Some((version, version_output)) = run_version(&java, &javac) else {
        return Err(anyhow!(
            "no JDK found: set JAVA_HOME or put java/javac on PATH (JDK 27 is fully supported)"
        ));
    };
    let _ = java_home;
    Ok(Jdk {
        java,
        javac,
        version,
        version_output,
    })
}

/// The active JDK, cached for the lifetime of the process.
pub fn active_jdk() -> Result<Jdk> {
    static ACTIVE: OnceLock<Option<Jdk>> = OnceLock::new();
    let slot = ACTIVE.get_or_init(|| detect_active_uncached().ok());
    slot.clone()
        .ok_or_else(|| anyhow!("no JDK found: set JAVA_HOME or put java/javac on PATH"))
}

fn candidate_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("JAVA_HOME") {
        roots.push(PathBuf::from(home));
    }
    let home = crate::util::home_dir();
    roots.push(home.join(".gradle/jdks"));
    roots.push(home.join(".sdkman/candidates/java"));
    roots.push(PathBuf::from("/usr/lib/jvm"));
    roots.push(PathBuf::from("/usr/java"));
    roots.push(PathBuf::from("/opt"));
    roots.push(PathBuf::from("/opt/java"));
    roots.push(home.join("Library/Java/JavaVirtualMachines"));
    if cfg!(windows) {
        roots.push(PathBuf::from("C:/Program Files/Java"));
        roots.push(PathBuf::from("C:/Program Files/Eclipse Adoptium"));
    }
    roots
}

fn scan_jdk_runs(root: &Path, out: &mut Vec<Jdk>, depth: usize) {
    if depth > 3 || !root.is_dir() {
        return;
    }
    if let Some(jdk) = jdk_from_home(root) {
        out.push(jdk);
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        if let Some(jdk) = jdk_from_home(&dir) {
            out.push(jdk);
        } else {
            // macOS bundles place the actual home under Contents/Home.
            let nested = dir.join("Contents/Home");
            if let Some(jdk) = jdk_from_home(&nested) {
                out.push(jdk);
            } else if depth < 2 {
                scan_jdk_runs(&dir, out, depth + 1);
            }
        }
    }
}

/// Find an installed JDK with the given major version. Results are cached so
/// repeated toolchain lookups across tasks do not spawn `java -version` again.
pub fn find_installed_jdk(major: u32) -> Option<Jdk> {
    static FOUND: OnceLock<Mutex<HashMap<u32, Option<Jdk>>>> = OnceLock::new();
    let cache = FOUND.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = cache.lock().unwrap().get(&major) {
        return cached.clone();
    }
    let found = find_installed_jdk_uncached(major);
    cache.lock().unwrap().insert(major, found.clone());
    found
}

fn find_installed_jdk_uncached(major: u32) -> Option<Jdk> {
    for env_key in [
        format!("GLASEW_JDK_{}", major),
        format!("JDK_{}_HOME", major),
    ] {
        if let Some(home) = std::env::var_os(&env_key) {
            if let Some(jdk) = jdk_from_home(Path::new(&home)) {
                if jdk.version == major {
                    return Some(jdk);
                }
            }
        }
    }
    let active = active_jdk().ok();
    if let Some(active) = &active {
        if active.version == major && active.javac.is_file() {
            return Some(active.clone());
        }
    }
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for root in candidate_roots() {
        if seen.insert(root.clone()) {
            scan_jdk_runs(&root, &mut found, 0);
        }
    }
    found.into_iter().find(|j| j.version == major)
}

/// Pick the JDK used to compile a project. Returns the JDK and the
/// `--release` value (if any) to pass to javac.
///
/// * An explicit toolchain uses a matching installed JDK when available;
///   otherwise an older release is compiled by the active (newer) JDK via
///   `--release`. Requesting a newer toolchain than the active JDK without a
///   matching installation is an error.
/// * Without a toolchain, `options.release` or source compatibility selects
///   `--release` on the active JDK.
pub fn jdk_for_compile(
    toolchain: Option<u32>,
    release: Option<u32>,
    source_compatibility: Option<u32>,
    target_compatibility: Option<u32>,
) -> Result<(Jdk, Option<u32>, Option<(u32, u32)>)> {
    let active = active_jdk()?;
    if let Some(major) = toolchain {
        if let Some(jdk) = find_installed_jdk(major) {
            return Ok((jdk, release.or(Some(major)), None));
        }
        if major <= active.version {
            return Ok((active, release.or(Some(major)), None));
        }
        return Err(anyhow!(
            "no JDK {} found for Java toolchain {} (active JDK is {}). Install JDK {} or set GLASEW_JDK_{} to its home directory",
            major,
            major,
            active.version,
            major,
            major
        ));
    }
    if let Some(rel) = release {
        if rel > active.version {
            if let Some(jdk) = find_installed_jdk(rel) {
                return Ok((jdk, Some(rel), None));
            }
            return Err(anyhow!(
                "release {} is newer than the active JDK {} and no matching JDK installation was found",
                rel,
                active.version
            ));
        }
        return Ok((active, Some(rel), None));
    }
    // `-source` / `-target` without a release flag.
    match (source_compatibility, target_compatibility) {
        (Some(s), Some(t)) if s == t => {
            if s <= active.version {
                Ok((active, Some(s), None))
            } else {
                Err(anyhow!(
                    "sourceCompatibility {} is newer than the active JDK {}",
                    s,
                    active.version
                ))
            }
        }
        (s, t) => {
            if s.map(|v| v > active.version).unwrap_or(false)
                || t.map(|v| v > active.version).unwrap_or(false)
            {
                return Err(anyhow!(
                    "source/target compatibility is newer than the active JDK {}",
                    active.version
                ));
            }
            Ok((active, None, s.zip(t)))
        }
    }
}

/// JDK used to run tests or an application. For an explicit toolchain the
/// matching installed JDK is preferred; otherwise the active JVM is used.
pub fn jdk_for_runtime(toolchain: Option<u32>) -> Result<Jdk> {
    if let Some(major) = toolchain {
        if let Some(jdk) = find_installed_jdk(major) {
            return Ok(jdk);
        }
    }
    active_jdk()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_versions() {
        assert_eq!(
            parse_major_from_output("openjdk version \"27.0.1.1\" 2026-10-20"),
            Some(27)
        );
        assert_eq!(
            parse_major_from_output("openjdk version \"1.8.0_392\""),
            Some(8)
        );
        assert_eq!(parse_major_from_output("javac 21.0.5"), Some(21));
        assert_eq!(parse_major_from_output("java version \"17\""), Some(17));
    }
}
