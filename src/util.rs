//! Small shared helpers: logging, hashing, globbing, atomic file writes and a
//! dependency-free parallel map built on scoped threads.

use anyhow::{Context, Result};
use sha1::{Digest, Sha1};
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const QUIET: u8 = 0;
const NORMAL: u8 = 1;
const INFO: u8 = 2;

const COLOR_AUTO: u8 = 0;
const COLOR_ALWAYS: u8 = 1;
const COLOR_NEVER: u8 = 2;

static LOG_LEVEL: AtomicU8 = AtomicU8::new(NORMAL);
static COLOR_MODE: AtomicU8 = AtomicU8::new(COLOR_AUTO);
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Select color output: `auto` (default), `always` or `never`.
pub fn set_color_mode(mode: &str) -> Result<()> {
    let value = match mode.to_ascii_lowercase().as_str() {
        "auto" | "tty" => COLOR_AUTO,
        "always" | "force" | "on" => COLOR_ALWAYS,
        "never" | "off" | "none" => COLOR_NEVER,
        _ => anyhow::bail!(
            "invalid color mode '{}' (expected auto, always or never)",
            mode
        ),
    };
    COLOR_MODE.store(value, Ordering::Relaxed);
    Ok(())
}

fn auto_colors(is_terminal: bool) -> bool {
    if let Ok(mode) = std::env::var("GLASEW_COLOR") {
        match mode.to_ascii_lowercase().as_str() {
            "always" | "force" | "on" | "1" => return true,
            "never" | "off" | "none" | "0" => return false,
            _ => {}
        }
    }
    if let Some(v) = std::env::var_os("NO_COLOR") {
        if !v.is_empty() {
            return false;
        }
    }
    if let Some(v) = std::env::var_os("CLICOLOR_FORCE") {
        let v = v.to_string_lossy();
        if !v.is_empty() && v != "0" {
            return true;
        }
    }
    if std::env::var_os("CLICOLOR")
        .map(|v| v == "0")
        .unwrap_or(false)
    {
        return false;
    }
    if std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false) {
        return false;
    }
    is_terminal
}

fn colors_enabled(is_terminal: bool) -> bool {
    match COLOR_MODE.load(Ordering::Relaxed) {
        COLOR_ALWAYS => true,
        COLOR_NEVER => false,
        _ => auto_colors(is_terminal),
    }
}

/// Wrap `text` with an ANSI SGR style when stdout is a color-capable terminal.
pub fn color_stdout(code: &str, text: impl AsRef<str>) -> String {
    let text = text.as_ref();
    if colors_enabled(std::io::stdout().is_terminal()) {
        format!("\x1b[{}m{}\x1b[0m", code, text)
    } else {
        text.to_string()
    }
}

/// Wrap `text` with an ANSI SGR style when stderr is a color-capable terminal.
pub fn color_stderr(code: &str, text: impl AsRef<str>) -> String {
    let text = text.as_ref();
    if colors_enabled(std::io::stderr().is_terminal()) {
        format!("\x1b[{}m{}\x1b[0m", code, text)
    } else {
        text.to_string()
    }
}

pub fn write_stdout(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = lock.write_fmt(args);
}

pub fn write_stderr(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_fmt(args);
}

#[macro_export]
macro_rules! outln {
    () => {
        $crate::util::write_stdout(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::util::write_stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}

#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::util::write_stdout(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! errln {
    () => {
        $crate::util::write_stderr(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::util::write_stderr(format_args!("{}\n", format_args!($($arg)*)))
    };
}

pub fn set_log_level(quiet: bool, info: bool) {
    let level = if quiet {
        QUIET
    } else if info {
        INFO
    } else {
        NORMAL
    };
    LOG_LEVEL.store(level, Ordering::Relaxed);
}

pub fn info_enabled() -> bool {
    LOG_LEVEL.load(Ordering::Relaxed) >= INFO
}

pub fn info(msg: impl AsRef<str>) {
    if LOG_LEVEL.load(Ordering::Relaxed) >= INFO {
        let msg = msg.as_ref();
        if let Some(rest) = msg.strip_prefix("glasew:") {
            crate::outln!(
                "{} {}",
                color_stdout("1;36", "glasew:"),
                color_stdout("2", rest.trim_start())
            );
        } else {
            crate::outln!("{}", color_stdout("2", msg));
        }
    }
}

pub fn warn(msg: impl AsRef<str>) {
    if LOG_LEVEL.load(Ordering::Relaxed) >= NORMAL {
        crate::errln!("{} {}", color_stderr("1;33", "warning:"), msg.as_ref());
    }
}

pub fn sha1_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hash_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    Ok(sha1_hex(&bytes))
}

/// A cheap, deterministic description of a classpath entry. Files are
/// described by their length and mtime, directories by a recursive listing.
/// Source files are hashed by content separately by the compile task.
pub fn fingerprint_path(path: &Path) -> String {
    let mut hasher = Sha1::new();
    if !path.exists() {
        hasher.update(b"missing:");
        hasher.update(path.to_string_lossy().as_bytes());
        return hex(&hasher.finalize());
    }
    if path.is_file() {
        hash_file_meta(&mut hasher, path, Path::new(""));
    } else if path.is_dir() {
        let mut files = Vec::new();
        collect_files(path, &mut files);
        files.sort();
        for file in files {
            if let Ok(rel) = file.strip_prefix(path) {
                hash_file_meta(&mut hasher, &file, rel);
            }
        }
    }
    hex(&hasher.finalize())
}

fn hash_file_meta(hasher: &mut Sha1, path: &Path, rel: &Path) {
    hasher.update(rel.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    if let Ok(meta) = fs::metadata(path) {
        hasher.update(meta.len().to_le_bytes());
        if let Ok(modified) = meta.modified() {
            if let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) {
                hasher.update(dur.as_secs().to_le_bytes());
                hasher.update(dur.subsec_nanos().to_le_bytes());
            }
        }
    }
    hasher.update(b"\n");
}

pub fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let tmp = temp_sibling(path);
    fs::write(&tmp, bytes).with_context(|| format!("failed to write {}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("failed to move file into {}", path.display()));
    }
    Ok(())
}

pub fn temp_sibling(path: &Path) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "tmp".to_string());
    let tmp_name = format!(".{}.{}.{}.tmp", name, std::process::id(), n);
    path.with_file_name(tmp_name)
}

/// Prefer a hard link (zero extra disk space) and fall back to copying.
pub fn hardlink_or_copy(src: &Path, dst: &Path) -> Result<()> {
    if dst.exists() {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let tmp = temp_sibling(dst);
    let _ = fs::remove_file(&tmp);
    let linked = fs::hard_link(src, &tmp).is_ok();
    if !linked {
        fs::copy(src, &tmp)
            .with_context(|| format!("failed to copy {} to {}", src.display(), tmp.display()))?;
    }
    match fs::rename(&tmp, dst) {
        Ok(()) => Ok(()),
        Err(_) if dst.exists() => {
            let _ = fs::remove_file(&tmp);
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err).with_context(|| format!("failed to install cached file {}", dst.display()))
        }
    }
}

/// Run `f` over `items` using at most `workers` threads. Results keep input
/// order. The closure must be `Sync`; it is shared by reference.
pub fn parallel_map<T, R, F>(items: &[T], workers: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let workers = workers.max(1).min(items.len());
    if workers == 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<(usize, R)>();
        for _ in 0..workers {
            let tx = tx.clone();
            let next = &next;
            let f = &f;
            scope.spawn(move || loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                if idx >= items.len() {
                    break;
                }
                let value = f(&items[idx]);
                if tx.send((idx, value)).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        let mut slots: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
        for (idx, value) in rx {
            slots[idx] = Some(value);
        }
        slots
            .into_iter()
            .map(|slot| slot.expect("worker finished without producing a result"))
            .collect()
    })
}

pub fn default_workers() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 16)
}

/// Match one path segment against a glob with `*` and `?`.
fn match_segment(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = p;
            p += 1;
            mark = t;
        } else if star != usize::MAX {
            p = star + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

/// Ant-style glob matching: `*` within a segment, `?` one character and `**`
/// across any number of directories.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pattern = pattern.replace('\\', "/");
    let path = path.replace('\\', "/");
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    glob_segments(&pat_segs, &path_segs)
}

fn glob_segments(pattern: &[&str], path: &[&str]) -> bool {
    match (pattern.first(), path.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            glob_segments(&pattern[1..], path)
                || (!path.is_empty() && glob_segments(pattern, &path[1..]))
        }
        (Some(p), Some(t)) => {
            match_segment(p.as_bytes(), t.as_bytes()) && glob_segments(&pattern[1..], &path[1..])
        }
        _ => false,
    }
}

/// Very small shell-like splitter for `--args "a 'b c'"`.
pub fn split_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut has_token = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    escaped = true;
                } else {
                    current.push(ch);
                }
                has_token = true;
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    has_token = true;
                }
                '\\' => {
                    escaped = true;
                    has_token = true;
                }
                c if c.is_whitespace() => {
                    if has_token {
                        args.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                c => {
                    current.push(c);
                    has_token = true;
                }
            },
        }
    }
    if has_token {
        args.push(current);
    }
    args
}

pub fn format_duration(d: Duration) -> String {
    if d.as_secs() >= 1 {
        format!("{:.2}s", d.as_secs_f64())
    } else {
        format!("{}ms", d.as_millis())
    }
}

pub fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn gradle_user_home() -> PathBuf {
    if let Some(dir) = std::env::var_os("GRADLE_USER_HOME") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    home_dir().join(".gradle")
}

/// Cache directory shared by all glasew builds. Can be overridden with
/// `GLASEW_CACHE_DIR`; defaults to `$XDG_CACHE_HOME/glasew` or
/// `~/.cache/glasew`.
pub fn glasew_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("GLASEW_CACHE_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("glasew");
        }
    }
    home_dir().join(".cache/glasew")
}

/// Maven local repository, honouring `~/.m2/settings.xml`'s
/// `<localRepository>` when present.
pub fn maven_local_repo() -> PathBuf {
    let m2 = home_dir().join(".m2");
    let settings = m2.join("settings.xml");
    if let Ok(text) = fs::read_to_string(&settings) {
        if let Some(start) = text.find("<localRepository>") {
            let rest = &text[start + "<localRepository>".len()..];
            if let Some(end) = rest.find("</localRepository>") {
                let value = rest[..end].trim();
                if !value.is_empty() {
                    let expanded = if let Some(after) = value.strip_prefix("~/") {
                        home_dir().join(after)
                    } else {
                        PathBuf::from(value)
                    };
                    return expanded;
                }
            }
        }
    }
    m2.join("repository")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("**/*.jar", "a.jar"));
        assert!(glob_match("**/*.jar", "a/b/c.jar"));
        assert!(glob_match("libs/*.jar", "libs/a.jar"));
        assert!(!glob_match("libs/*.jar", "libs/sub/a.jar"));
        assert!(glob_match("**/test/**", "src/test/java/A.java"));
        assert!(glob_match("*.txt", "a.txt"));
    }

    #[test]
    fn shell_split() {
        assert_eq!(split_args("a 'b c' \"d e\""), vec!["a", "b c", "d e"]);
        assert_eq!(split_args("").len(), 0);
    }

    #[test]
    fn base64_basic() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
    }

    #[test]
    fn color_modes() {
        set_color_mode("always").unwrap();
        assert_eq!(color_stdout("32", "ok"), "\x1b[32mok\x1b[0m");
        assert_eq!(color_stderr("31", "bad"), "\x1b[31mbad\x1b[0m");
        set_color_mode("never").unwrap();
        assert_eq!(color_stdout("32", "ok"), "ok");
        assert_eq!(color_stderr("31", "bad"), "bad");
        set_color_mode("auto").unwrap();
        assert!(set_color_mode("purple").is_err());
    }
}
