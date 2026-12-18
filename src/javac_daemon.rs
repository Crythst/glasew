//! Persistent javac daemon (Unix).
//!
//! Starting a fresh javac JVM for every compile task dominates clean/compile
//! times on large projects (JVM startup + class loading + JIT warm-up).
//! `glasew` therefore starts a tiny helper JVM that keeps the JDK's
//! `JavaCompiler` in memory and serves compilation requests over a loopback
//! socket. The daemon exits automatically after an idle timeout.
//!
//! If anything goes wrong (disabled, Windows, startup failure) the caller falls
//! back to running the JDK's `javac` executable directly.

use crate::jdk::Jdk;
use crate::util;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const HELPER_SOURCE: &str = include_str!("javac_helper/GlasewJavacServer.java");
const HELPER_VERSION: u32 = 1;
const DAEMON_IDLE_SECONDS: u64 = 1800;

fn daemon_disabled() -> bool {
    std::env::var("GLASEW_NO_JAVAC_DAEMON")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

fn idle_seconds() -> u64 {
    std::env::var("GLASEW_JAVAC_DAEMON_IDLE")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v >= 5)
        .unwrap_or(DAEMON_IDLE_SECONDS)
}

fn daemon_xmx() -> String {
    std::env::var("GLASEW_JAVAC_DAEMON_XMX")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "2G".to_string())
}

struct DaemonPaths {
    cache_dir: PathBuf,
    helper_dir: PathBuf,
    port_file: PathBuf,
    lock_file: PathBuf,
}

fn daemon_paths(jdk: &Jdk) -> DaemonPaths {
    let cache_dir = util::glasew_cache_dir().join("javac-daemon");
    let key = util::sha1_hex(
        format!(
            "{}|{}|{}|{}|{}",
            HELPER_VERSION,
            jdk.version,
            jdk.java.to_string_lossy(),
            jdk.javac.to_string_lossy(),
            std::env::consts::ARCH
        )
        .as_bytes(),
    );
    let key = &key[..16];
    DaemonPaths {
        helper_dir: cache_dir.join("helper"),
        port_file: cache_dir.join(format!("server-{}.port", key)),
        lock_file: cache_dir.join(format!("server-{}.lock", key)),
        cache_dir,
    }
}

/// Ensure the helper class is compiled into the cache directory.
fn ensure_helper(jdk: &Jdk, paths: &DaemonPaths) -> bool {
    let source_path = paths.helper_dir.join("GlasewJavacServer.java");
    let class_path = paths.helper_dir.join("GlasewJavacServer.class");
    let source_unchanged = fs::read_to_string(&source_path)
        .map(|existing| existing == HELPER_SOURCE)
        .unwrap_or(false);
    if source_unchanged && class_path.is_file() {
        return true;
    }
    if fs::create_dir_all(&paths.helper_dir).is_err() {
        return false;
    }
    if fs::write(&source_path, HELPER_SOURCE).is_err() {
        return false;
    }
    let output = std::process::Command::new(&jdk.javac)
        .arg("-proc:none")
        .arg("-nowarn")
        .arg("-d")
        .arg(&paths.helper_dir)
        .arg(&source_path)
        .output();
    matches!(output, Ok(out) if out.status.success() && class_path.is_file())
}

fn read_port(path: &Path) -> Option<u16> {
    let text = fs::read_to_string(path).ok()?;
    text.lines().next()?.trim().parse::<u16>().ok()
}

fn request(port: u16, args: &[String], sources: &[PathBuf]) -> std::io::Result<(i32, String)> {
    use std::net::{SocketAddr, TcpStream};
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1800)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let count = (args.len() + sources.len()) as i32;
    stream.write_all(&count.to_be_bytes())?;
    for arg in args {
        write_string(&mut stream, arg)?;
    }
    for source in sources {
        write_string(&mut stream, &source.to_string_lossy())?;
    }
    stream.flush()?;
    let mut buf4 = [0u8; 4];
    stream.read_exact(&mut buf4)?;
    let exit = i32::from_be_bytes(buf4);
    stream.read_exact(&mut buf4)?;
    let len = i32::from_be_bytes(buf4);
    if len < 0 || len > 256 * 1024 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid compiler output length",
        ));
    }
    let mut output = vec![0u8; len as usize];
    stream.read_exact(&mut output)?;
    Ok((exit, String::from_utf8_lossy(&output).to_string()))
}

fn write_string(stream: &mut impl Write, value: &str) -> std::io::Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() > i32::MAX as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "argument too long",
        ));
    }
    stream.write_all(&(bytes.len() as i32).to_be_bytes())?;
    stream.write_all(bytes)
}

#[cfg(unix)]
fn spawn_daemon(jdk: &Jdk, paths: &DaemonPaths) -> bool {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let _ = fs::remove_file(&paths.port_file);
    let output = Command::new(&jdk.java)
        .arg("-Xms128m")
        .arg(format!("-Xmx{}", daemon_xmx()))
        .arg("-cp")
        .arg(&paths.helper_dir)
        .arg("GlasewJavacServer")
        .arg(&paths.port_file)
        .arg(idle_seconds().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(&paths.cache_dir)
        .process_group(0)
        .spawn();
    matches!(output, Ok(_))
}

#[cfg(not(unix))]
fn spawn_daemon(_jdk: &Jdk, _paths: &DaemonPaths) -> bool {
    false
}

fn wait_for_port(paths: &DaemonPaths, timeout: Duration) -> Option<u16> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(port) = read_port(&paths.port_file) {
            return Some(port);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    read_port(&paths.port_file)
}

fn ensure_daemon_started(jdk: &Jdk, paths: &DaemonPaths) -> Option<u16> {
    use std::fs::OpenOptions;
    // If another glasew is already starting the daemon, wait for its port file.
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&paths.lock_file)
    {
        Ok(_lock) => {
            let spawned = spawn_daemon(jdk, paths);
            let port = if spawned {
                wait_for_port(paths, Duration::from_secs(10))
            } else {
                None
            };
            let _ = fs::remove_file(&paths.lock_file);
            port
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            // Stale lock from a crashed process: clean it up after a short wait.
            let port = wait_for_port(paths, Duration::from_secs(5));
            if port.is_none() {
                if let Ok(meta) = fs::metadata(&paths.lock_file) {
                    if meta
                        .modified()
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .map(|age| age > Duration::from_secs(15))
                        .unwrap_or(false)
                    {
                        let _ = fs::remove_file(&paths.lock_file);
                    }
                }
            }
            port
        }
        Err(_) => None,
    }
}

/// Attempt to compile through the persistent javac daemon. Returns `None` when
/// the daemon is unavailable for any reason, so the caller can run javac
/// directly as a fallback.
pub fn try_compile(jdk: &Jdk, args: &[String], sources: &[PathBuf]) -> Option<(i32, String)> {
    if daemon_disabled() {
        return None;
    }
    let paths = daemon_paths(jdk);
    if fs::create_dir_all(&paths.cache_dir).is_err() {
        return None;
    }
    // Fast path: an existing daemon is already serving.
    if let Some(port) = read_port(&paths.port_file) {
        if let Ok(result) = request(port, args, sources) {
            return Some(result);
        }
    }
    if !ensure_helper(jdk, &paths) {
        return None;
    }
    let port = ensure_daemon_started(jdk, &paths)?;
    match request(port, args, sources) {
        Ok(result) => Some(result),
        Err(_) => None,
    }
}
