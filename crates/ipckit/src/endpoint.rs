//! Container- and headless-safe local IPC endpoint resolution.
//!
//! Hardened for rootless Docker, Kubernetes, OpenShift arbitrary-UID pods, and
//! cloud sandboxes where:
//! - `$HOME` and `$USERPROFILE` may be unset or empty,
//! - the process UID has no `/etc/passwd` entry, and
//! - deep workspace or volume mount paths can overflow POSIX
//!   `sockaddr_un.sun_path` (`<= 103` usable bytes across Linux, macOS, and BSD).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Safe cross-POSIX byte budget for `sockaddr_un.sun_path` (excluding NUL).
///
/// macOS/BSD define `sun_path` as 104 bytes (`103` usable bytes before the
/// trailing NUL); Linux defines 108 bytes (`107` usable). Using `103` avoids
/// `SUN_LEN` overflow across all Unix targets.
pub const SUN_PATH_SAFE_MAX_BYTES: usize = 103;

fn non_empty_trimmed(val: Option<&OsStr>) -> Option<PathBuf> {
    let raw = val?;
    let lossy = raw.to_string_lossy();
    let trimmed = lossy.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        // Root directory `/`
        Some(PathBuf::from("/"))
    } else {
        Some(PathBuf::from(stripped))
    }
}

#[cfg(unix)]
fn current_uid_fallback_tag() -> String {
    // SAFETY: `geteuid` is async-signal-safe, infallible, and never consults
    // `/etc/passwd` or NSS modules, so it succeeds in arbitrary-UID containers.
    let uid = unsafe { libc::geteuid() };
    format!("ipckit-{uid}")
}

#[cfg(not(unix))]
fn current_uid_fallback_tag() -> String {
    "ipckit".to_string()
}

/// Deterministic, side-effect-free tilde expansion with explicit environment
/// inputs (used by [`expand_tilde_safe`] and parallel unit tests).
pub fn expand_tilde_with(
    path: &str,
    home: Option<&OsStr>,
    userprofile: Option<&OsStr>,
    xdg_runtime_dir: Option<&OsStr>,
    temp_dir: &Path,
    uid_tag: &str,
) -> PathBuf {
    let trimmed = path.trim();
    let rest_opt = if trimmed == "~" {
        Some("")
    } else {
        trimmed
            .strip_prefix("~/")
            .or_else(|| trimmed.strip_prefix("~\\"))
    };

    let Some(rest) = rest_opt else {
        return PathBuf::from(trimmed);
    };

    let base = non_empty_trimmed(home)
        .or_else(|| non_empty_trimmed(userprofile))
        .or_else(|| non_empty_trimmed(xdg_runtime_dir))
        .unwrap_or_else(|| {
            let tag = if uid_tag.is_empty() {
                "ipckit"
            } else {
                uid_tag
            };
            temp_dir.join(tag)
        });

    let clean_rest = rest.trim_start_matches(['/', '\\']);
    if clean_rest.is_empty() {
        base
    } else {
        base.join(clean_rest)
    }
}

/// Expand a leading `~` or `~/` without panicking or leaving a relative `./~/`
/// path in rootless containers where `$HOME` and `$USERPROFILE` are unset.
///
/// Fallback chain for `~` / `~/...`:
/// 1. `$HOME` (if set and non-empty)
/// 2. `$USERPROFILE` (if set and non-empty)
/// 3. `$XDG_RUNTIME_DIR` (if set and non-empty)
/// 4. `std::env::temp_dir().join("ipckit-<uid>")` on Unix (or `"ipckit"` on Windows)
pub fn expand_tilde_safe(path: &str) -> PathBuf {
    let home = std::env::var_os("HOME");
    let userprofile = std::env::var_os("USERPROFILE");
    let xdg = std::env::var_os("XDG_RUNTIME_DIR");
    let temp_dir = std::env::temp_dir();
    let uid_tag = current_uid_fallback_tag();
    expand_tilde_with(
        path,
        home.as_deref(),
        userprofile.as_deref(),
        xdg.as_deref(),
        &temp_dir,
        &uid_tag,
    )
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn path_raw_bytes_len(path: &Path) -> usize {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().len()
    }
    #[cfg(not(unix))]
    {
        path.as_os_str().to_string_lossy().len()
    }
}

fn path_hash_input(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.as_os_str().to_string_lossy().into_owned().into_bytes()
    }
}

/// Deterministically shorten a Unix domain socket path into `temp_dir` (or
/// `/tmp` if `temp_dir` itself is too deep) whenever its byte length exceeds
/// `max_bytes`.
pub fn shorten_socket_path_with_limit(path: &Path, temp_dir: &Path, max_bytes: usize) -> PathBuf {
    let lossy = path.to_string_lossy();
    if lossy.starts_with(r"\\.\pipe\") || lossy.starts_with('@') || lossy.starts_with('\0') {
        return path.to_path_buf();
    }
    if path_raw_bytes_len(path) <= max_bytes {
        return path.to_path_buf();
    }

    let hash = fnv1a_64(&path_hash_input(path));
    let stem: String = path
        .file_stem()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(16)
        .collect();

    let file_name = if stem.is_empty() {
        format!("ipckit-{hash:016x}.sock")
    } else {
        format!("ipckit-{stem}-{hash:016x}.sock")
    };

    let candidate = temp_dir.join(&file_name);
    if path_raw_bytes_len(&candidate) <= max_bytes {
        return candidate;
    }

    let fallback = PathBuf::from("/tmp").join(&file_name);
    if path_raw_bytes_len(&fallback) <= max_bytes {
        return fallback;
    }

    // Extreme edge case where callers passed a tiny custom `max_bytes` in tests.
    PathBuf::from("/tmp").join(format!("i-{hash:016x}.s"))
}

/// Ensure a Unix socket path fits within [`SUN_PATH_SAFE_MAX_BYTES`] (`103` bytes).
///
/// On Windows, returns `path` unchanged.
pub fn shorten_unix_socket_path(path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        shorten_socket_path_with_limit(path, &std::env::temp_dir(), SUN_PATH_SAFE_MAX_BYTES)
    }
    #[cfg(not(unix))]
    {
        path.to_path_buf()
    }
}

/// Normalize a Windows named pipe endpoint (prefixing `\\.\pipe\` when `name`
/// is a bare pipe identifier rather than a path).
#[cfg(windows)]
pub(crate) fn normalize_windows_pipe_name(endpoint: &str) -> String {
    let trimmed = endpoint.trim();
    if trimmed.starts_with(r"\\.\pipe\") || trimmed.starts_with(r"\\") {
        trimmed.to_string()
    } else {
        format!(r"\\.\pipe\{trimmed}")
    }
}

/// Resolve a local IPC endpoint with optional environment-variable override,
/// container-safe `~/` expansion, and Unix `sun_path` length bounding.
///
/// - `default_endpoint`: Default endpoint (e.g. `r"\\.\pipe\dcc-buddy-v1"` on
///   Windows or `"~/.dcc-mcp/buddy.sock"` on Unix).
/// - `env_override`: Optional environment variable **name** (e.g.
///   `Some("DCC_BUDDY_ENDPOINT")`). When set to a non-empty string in the
///   process environment, its value overrides `default_endpoint`.
pub fn resolve_local_endpoint(default_endpoint: &str, env_override: Option<&str>) -> String {
    let selected = env_override
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .and_then(|name| std::env::var(name).ok())
        .map(|val| val.trim().to_string())
        .filter(|val| !val.is_empty());

    let raw = selected
        .as_deref()
        .unwrap_or_else(|| default_endpoint.trim());
    if raw.starts_with(r"\\.\pipe\") {
        return raw.to_string();
    }

    let expanded = if raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\") {
        expand_tilde_safe(raw)
    } else {
        PathBuf::from(raw)
    };

    let shortened = shorten_unix_socket_path(&expanded);
    shortened.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn expand_tilde_with_rootless_container_fallbacks() {
        let tmp = Path::new("/tmp");

        // 1. HOME and USERPROFILE and XDG_RUNTIME_DIR all unset -> /tmp/ipckit-<uid>/...
        let resolved = expand_tilde_with(
            "~/.dcc-mcp/buddy.sock",
            None,
            None,
            None,
            tmp,
            "ipckit-1000670000",
        );
        assert_eq!(
            resolved,
            PathBuf::from("/tmp/ipckit-1000670000/.dcc-mcp/buddy.sock")
        );
        assert!(
            !resolved.to_string_lossy().contains('~'),
            "expanded path must never retain literal '~': {resolved:?}"
        );

        // 2. Empty HOME ("") + valid XDG_RUNTIME_DIR -> uses XDG_RUNTIME_DIR
        let empty = OsString::from("   ");
        let xdg = OsString::from("/run/user/1000/");
        let resolved_xdg = expand_tilde_with(
            "~/.dcc-mcp/buddy.sock",
            Some(&empty),
            None,
            Some(&xdg),
            tmp,
            "ipckit-1000",
        );
        assert_eq!(
            resolved_xdg,
            PathBuf::from("/run/user/1000/.dcc-mcp/buddy.sock")
        );

        // 3. HOME set -> uses HOME
        let home = OsString::from("/home/studio");
        let resolved_home = expand_tilde_with(
            "~/.dcc-mcp/buddy.sock",
            Some(&home),
            None,
            Some(&xdg),
            tmp,
            "ipckit-1000",
        );
        assert_eq!(
            resolved_home,
            PathBuf::from("/home/studio/.dcc-mcp/buddy.sock")
        );

        // 4. Bare "~"
        let bare = expand_tilde_with("~", None, None, None, tmp, "ipckit-42");
        assert_eq!(bare, PathBuf::from("/tmp/ipckit-42"));

        // 5. Non-tilde path is preserved verbatim
        let pipe = expand_tilde_with(r"\\.\pipe\dcc-buddy-v1", None, None, None, tmp, "ipckit");
        assert_eq!(pipe, PathBuf::from(r"\\.\pipe\dcc-buddy-v1"));
    }

    #[test]
    fn expand_tilde_safe_handles_unset_home_and_userprofile() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");
        let prev_xdg = std::env::var_os("XDG_RUNTIME_DIR");

        std::env::remove_var("HOME");
        std::env::remove_var("USERPROFILE");
        std::env::remove_var("XDG_RUNTIME_DIR");

        let path = expand_tilde_safe("~/.dcc-mcp/buddy.sock");
        let rendered = path.to_string_lossy();
        assert!(
            !rendered.starts_with('~') && !rendered.contains("/~/") && !rendered.contains(r"\~\"),
            "must never produce a literal tilde path: {rendered}"
        );
        assert!(
            path.is_absolute(),
            "fallback path must be absolute: {rendered}"
        );
        assert!(rendered.ends_with("buddy.sock"));

        if let Some(v) = prev_home {
            std::env::set_var("HOME", v);
        }
        if let Some(v) = prev_userprofile {
            std::env::set_var("USERPROFILE", v);
        }
        if let Some(v) = prev_xdg {
            std::env::set_var("XDG_RUNTIME_DIR", v);
        }
    }

    #[test]
    fn shorten_socket_path_deterministically_bounds_sun_len() {
        let deep = PathBuf::from(
            "/var/lib/kubelet/pods/9f8e7d6c-5b4a-3210-fedc-ba9876543210/volumes/kubernetes.io~empty-dir/workspace-home/.dcc-mcp/buddy-daemon.sock",
        );
        assert!(deep.to_string_lossy().len() > SUN_PATH_SAFE_MAX_BYTES);

        let s1 = shorten_socket_path_with_limit(&deep, Path::new("/tmp"), SUN_PATH_SAFE_MAX_BYTES);
        let s2 = shorten_socket_path_with_limit(&deep, Path::new("/tmp"), SUN_PATH_SAFE_MAX_BYTES);
        assert_eq!(s1, s2, "shortening must be deterministic across processes");
        assert!(
            s1.to_string_lossy().len() <= SUN_PATH_SAFE_MAX_BYTES,
            "shortened path exceeds 103 bytes: {} ({})",
            s1.display(),
            s1.to_string_lossy().len()
        );

        let other = PathBuf::from(
            "/var/lib/kubelet/pods/9f8e7d6c-5b4a-3210-fedc-ba9876543210/volumes/kubernetes.io~empty-dir/workspace-home/.dcc-mcp/other-daemon.sock",
        );
        let s_other =
            shorten_socket_path_with_limit(&other, Path::new("/tmp"), SUN_PATH_SAFE_MAX_BYTES);
        assert_ne!(s1, s_other, "distinct endpoints must not collide");

        // Even when temp_dir itself is > 90 bytes, fallback to /tmp keeps <= 103 bytes.
        let huge_tmp = PathBuf::from(
            "/var/folders/deep/container/sandbox/mount/very/long/tmpdir/that/nearly/overflows/sun/path/limit",
        );
        let s_fallback = shorten_socket_path_with_limit(&deep, &huge_tmp, SUN_PATH_SAFE_MAX_BYTES);
        assert!(s_fallback.to_string_lossy().len() <= SUN_PATH_SAFE_MAX_BYTES);
    }

    #[test]
    fn resolve_local_endpoint_honors_env_override() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let env_key = "IPCKIT_TEST_ENDPOINT_OVERRIDE";
        std::env::remove_var(env_key);

        let def = r"\\.\pipe\ipckit-default-test";
        assert_eq!(resolve_local_endpoint(def, Some(env_key)), def);

        std::env::set_var(env_key, r"  \\.\pipe\ipckit-custom-override  ");
        assert_eq!(
            resolve_local_endpoint(def, Some(env_key)),
            r"\\.\pipe\ipckit-custom-override"
        );
        std::env::remove_var(env_key);
    }
}
