use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tauri::Manager;

/// Cache for resolved binary paths
static FFMPEG_PATH: OnceLock<PathBuf> = OnceLock::new();
static FFPROBE_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Returns true if `path` exists, resolves to a regular file (not a directory),
/// and on Unix has at least one executable bit set.
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Core resolution logic factored out so tests can supply custom sidecar,
/// `$PATH`, and fallback directories without mutating global environment state.
fn resolve_binary_with(
    name: &str,
    sidecar: Option<PathBuf>,
    path_env: Option<&OsStr>,
    fallback_dirs: &[&Path],
) -> PathBuf {
    // Reject empty names or explicit paths immediately — callers who pass a
    // path (relative or absolute) expect it back verbatim.
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return PathBuf::from(name);
    }

    // 1. Sidecar binary (bundled with the app)
    if let Some(sidecar_path) = sidecar {
        if is_executable_file(&sidecar_path) {
            println!(
                "[binary] {} resolved to sidecar: {}",
                name,
                sidecar_path.display()
            );
            return sidecar_path;
        }
    }

    // 2. System PATH (so user-configured PATH takes precedence over Homebrew)
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                println!(
                    "[binary] {} resolved to system PATH: {}",
                    name,
                    candidate.display()
                );
                return candidate;
            }
            #[cfg(windows)]
            if !name.to_ascii_lowercase().ends_with(".exe") {
                let exe_candidate = dir.join(format!("{}.exe", name));
                if is_executable_file(&exe_candidate) {
                    println!(
                        "[binary] {} resolved to system PATH: {}",
                        name,
                        exe_candidate.display()
                    );
                    return exe_candidate;
                }
            }
        }
    }

    // 3. Well-known fallback directories (e.g. macOS Homebrew when launched
    // from Finder/Dock without the user's shell PATH)
    for dir in fallback_dirs {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            println!(
                "[binary] {} resolved to fallback: {}",
                name,
                candidate.display()
            );
            return candidate;
        }
    }

    // 4. Final fallback: bare name
    println!("[binary] {} falling back to bare name", name);
    PathBuf::from(name)
}

/// Resolve a binary name to a full path.
///
/// Resolution order:
/// 1. Sidecar binary (bundled with the app)
/// 2. System `$PATH`
/// 3. macOS Homebrew fallback (`/opt/homebrew/bin`, `/usr/local/bin`)
/// 4. Bare binary name
///
/// If `name` is empty or contains a path separator (`/` or `\`), it is
/// returned as-is without searching.
pub fn resolve_binary(name: &str) -> PathBuf {
    #[cfg(target_os = "macos")]
    let fallbacks: &[&Path] = &[Path::new("/opt/homebrew/bin"), Path::new("/usr/local/bin")];
    #[cfg(not(target_os = "macos"))]
    let fallbacks: &[&Path] = &[];

    let path_env = std::env::var_os("PATH");
    resolve_binary_with(name, get_sidecar_path(name), path_env.as_deref(), fallbacks)
}

/// Get the sidecar path for a binary.
///
/// This checks if we've initialized the sidecar paths during app startup.
fn get_sidecar_path(name: &str) -> Option<PathBuf> {
    match name {
        "ffmpeg" => FFMPEG_PATH.get().cloned(),
        "ffprobe" => FFPROBE_PATH.get().cloned(),
        _ => None,
    }
}

/// Initialize sidecar paths during app startup.
///
/// Call this from main.rs with the app handle to resolve sidecar paths.
/// This should be called once during app initialization.
pub fn init_sidecar_paths(app: &tauri::AppHandle) {
    let resolver = app.path();

    // Resolve ffmpeg sidecar path
    if let Ok(resource_dir) = resolver.resource_dir() {
        let binaries_dir = resource_dir.join("binaries");
        let ffmpeg_path = binaries_dir.join(ffmpeg_sidecar_name());
        let _ = FFMPEG_PATH.set(ffmpeg_path);

        // Resolve ffprobe sidecar path
        let ffprobe_path = binaries_dir.join(ffprobe_sidecar_name());
        let _ = FFPROBE_PATH.set(ffprobe_path);
    }
}

/// Compute the target-triple sidecar filename for a given tool, OS, and arch.
fn sidecar_name_for(tool: &str, os: &str, arch: &str) -> String {
    match os {
        "macos" => match arch {
            "aarch64" => format!("{}-aarch64-apple-darwin", tool),
            "x86_64" => format!("{}-x86_64-apple-darwin", tool),
            other => format!("{}-{}-apple-darwin", tool, other),
        },
        "windows" => match arch {
            "aarch64" => format!("{}-aarch64-pc-windows-msvc.exe", tool),
            "x86_64" => format!("{}-x86_64-pc-windows-msvc.exe", tool),
            other => format!("{}-{}-pc-windows-msvc.exe", tool, other),
        },
        "linux" => match arch {
            "aarch64" => format!("{}-aarch64-unknown-linux-gnu", tool),
            "x86_64" => format!("{}-x86_64-unknown-linux-gnu", tool),
            other => format!("{}-{}-unknown-linux-gnu", tool, other),
        },
        other_os => format!("{}-{}-{}", tool, arch, other_os),
    }
}

/// Get the sidecar binary name for a given tool (ffmpeg or ffprobe).
fn sidecar_name(tool: &str) -> String {
    sidecar_name_for(tool, std::env::consts::OS, std::env::consts::ARCH)
}

/// Get the FFmpeg sidecar binary name.
pub fn ffmpeg_sidecar_name() -> String {
    sidecar_name("ffmpeg")
}

/// Get the ffprobe sidecar binary name.
pub fn ffprobe_sidecar_name() -> String {
    sidecar_name("ffprobe")
}

/// Compute the application config directory from candidate base directories.
fn app_config_dir_from(config_dir: Option<PathBuf>, home_dir: Option<PathBuf>) -> PathBuf {
    let base = config_dir.or_else(|| {
        home_dir.map(|h| {
            eprintln!("[warn] Platform config dir unavailable; using ~/.config as fallback");
            h.join(".config")
        })
    });
    let base = base.unwrap_or_else(|| {
        eprintln!(
            "[warn] Could not resolve config or home directory; using current working directory"
        );
        PathBuf::from(".")
    });
    base.join("jorja-clipper")
}

/// Get the application config directory.
///
/// Falls back from the platform config dir → the user's home/.config → the
/// current working directory, so the app keeps working (with a warning) even
/// in sandboxed/headless contexts where `dirs::config_dir()` returns None.
pub fn app_config_dir() -> PathBuf {
    app_config_dir_from(dirs::config_dir(), dirs::home_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_binary(dir: &Path, name: &str, executable: bool) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = executable;
        path
    }

    #[test]
    fn test_resolve_binary_fallback() {
        // Without initialization, should fall back to system PATH or homebrew paths
        let path = resolve_binary("ffmpeg");
        assert!(!path.as_os_str().is_empty());
    }

    #[test]
    fn test_resolve_binary_unknown_name() {
        let path = resolve_binary("nonexistent-tool");
        assert_eq!(path, Path::new("nonexistent-tool"));
    }

    #[test]
    fn test_get_sidecar_path_unknown_binary() {
        assert!(get_sidecar_path("unknown-tool").is_none());
        assert!(get_sidecar_path("ffmpeg-custom").is_none());
    }

    #[test]
    fn test_get_sidecar_path_ffmpeg() {
        let _ = get_sidecar_path("ffmpeg");
    }

    #[test]
    fn test_get_sidecar_path_ffprobe() {
        let _ = get_sidecar_path("ffprobe");
    }

    #[test]
    fn test_sidecar_names() {
        let ffmpeg_name = ffmpeg_sidecar_name();
        let ffprobe_name = ffprobe_sidecar_name();

        assert!(ffmpeg_name.starts_with("ffmpeg-"));
        assert!(ffprobe_name.starts_with("ffprobe-"));

        #[cfg(target_os = "macos")]
        {
            assert!(ffmpeg_name.contains("apple-darwin"));
            assert!(ffprobe_name.contains("apple-darwin"));
        }
        #[cfg(target_os = "windows")]
        {
            assert!(ffmpeg_name.ends_with(".exe"));
            assert!(ffprobe_name.ends_with(".exe"));
        }
        #[cfg(target_os = "linux")]
        {
            assert!(ffmpeg_name.contains("linux"));
            assert!(ffprobe_name.contains("linux"));
        }
    }

    #[test]
    fn test_sidecar_name_for_all_platforms_and_arches() {
        assert_eq!(
            sidecar_name_for("ffmpeg", "macos", "aarch64"),
            "ffmpeg-aarch64-apple-darwin"
        );
        assert_eq!(
            sidecar_name_for("ffmpeg", "macos", "x86_64"),
            "ffmpeg-x86_64-apple-darwin"
        );
        assert_eq!(
            sidecar_name_for("ffprobe", "linux", "x86_64"),
            "ffprobe-x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            sidecar_name_for("ffprobe", "linux", "aarch64"),
            "ffprobe-aarch64-unknown-linux-gnu"
        );
        assert_eq!(
            sidecar_name_for("ffmpeg", "windows", "x86_64"),
            "ffmpeg-x86_64-pc-windows-msvc.exe"
        );
        assert_eq!(
            sidecar_name_for("ffmpeg", "windows", "aarch64"),
            "ffmpeg-aarch64-pc-windows-msvc.exe"
        );
        assert_eq!(
            sidecar_name_for("ffmpeg", "freebsd", "riscv64"),
            "ffmpeg-riscv64-freebsd"
        );
    }

    #[test]
    fn test_app_config_dir() {
        let config_dir = app_config_dir();
        assert!(config_dir.ends_with("jorja-clipper"));
        assert!(!config_dir.as_os_str().is_empty());
    }

    #[test]
    fn test_app_config_dir_is_absolute() {
        let config_dir = app_config_dir();
        assert!(config_dir.is_absolute() || config_dir == Path::new("./jorja-clipper"));
    }

    #[test]
    fn test_sidecar_name_linux() {
        #[cfg(target_os = "linux")]
        {
            let arch = std::env::consts::ARCH;
            assert_eq!(
                sidecar_name("ffmpeg"),
                format!("ffmpeg-{}-unknown-linux-gnu", arch)
            );
            assert_eq!(
                sidecar_name("ffprobe"),
                format!("ffprobe-{}-unknown-linux-gnu", arch)
            );
            assert_eq!(
                sidecar_name("custom-tool"),
                format!("custom-tool-{}-unknown-linux-gnu", arch)
            );
        }
    }

    #[test]
    fn test_resolve_binary_multiple_calls() {
        let path1 = resolve_binary("ffmpeg");
        let path2 = resolve_binary("ffmpeg");
        assert_eq!(path1, path2);

        let path3 = resolve_binary("ffprobe");
        let path4 = resolve_binary("ffprobe");
        assert_eq!(path3, path4);
    }

    #[test]
    fn test_resolve_binary_empty_name() {
        let path = resolve_binary("");
        assert_eq!(path, Path::new(""));
    }

    #[test]
    fn test_ffmpeg_sidecar_name_format() {
        let name = ffmpeg_sidecar_name();
        assert!(!name.is_empty());
        assert!(name.contains("ffmpeg"));

        #[cfg(target_os = "linux")]
        assert!(name.ends_with("-unknown-linux-gnu"));
    }

    #[test]
    fn test_ffprobe_sidecar_name_format() {
        let name = ffprobe_sidecar_name();
        assert!(!name.is_empty());
        assert!(name.contains("ffprobe"));

        #[cfg(target_os = "linux")]
        assert!(name.ends_with("-unknown-linux-gnu"));
    }

    #[test]
    fn test_resolve_binary_ffmpeg() {
        let path = resolve_binary("ffmpeg");
        assert!(path.to_str().unwrap().contains("ffmpeg") || path == Path::new("ffmpeg"));
    }

    #[test]
    fn test_resolve_binary_ffprobe() {
        let path = resolve_binary("ffprobe");
        assert!(path.to_str().unwrap().contains("ffprobe") || path == Path::new("ffprobe"));
    }

    #[test]
    fn test_app_config_dir_structure() {
        let config_dir = app_config_dir();
        assert!(config_dir.to_str().unwrap().ends_with("jorja-clipper"));
    }

    #[test]
    fn test_resolve_binary_unknown_binary() {
        let path = resolve_binary("unknown_binary_xyz");
        assert_eq!(path.to_str().unwrap(), "unknown_binary_xyz");
    }

    #[test]
    fn test_resolve_binary_empty_string() {
        let path = resolve_binary("");
        assert_eq!(path.to_str().unwrap(), "");
    }

    #[test]
    fn test_resolve_binary_with_extension() {
        let path = resolve_binary("ffmpeg.exe");
        assert!(path.to_str().unwrap().contains("ffmpeg.exe"));
    }

    #[test]
    fn test_app_config_dir_is_absolute_or_relative() {
        let config_dir = app_config_dir();
        let path_str = config_dir.to_str().unwrap();
        assert!(
            config_dir.is_absolute()
                || path_str.starts_with('.')
                || path_str.starts_with("jorja-clipper"),
            "Config dir should be absolute or relative: {}",
            path_str
        );
    }

    #[test]
    fn test_app_config_dir_can_be_created() {
        // Test directory creation in an isolated TempDir — never touch or delete
        // the real user's production app_config_dir().
        let temp_dir = TempDir::new().unwrap();
        let config_dir = app_config_dir_from(Some(temp_dir.path().to_path_buf()), None);
        assert_eq!(config_dir, temp_dir.path().join("jorja-clipper"));

        std::fs::create_dir_all(&config_dir).expect("Should be able to create config directory");
        assert!(
            config_dir.is_dir(),
            "Config directory should exist after creation"
        );

        // Verify fallback chain when platform config_dir is unavailable
        let home_fallback = app_config_dir_from(None, Some(temp_dir.path().to_path_buf()));
        assert_eq!(
            home_fallback,
            temp_dir.path().join(".config").join("jorja-clipper")
        );

        let cwd_fallback = app_config_dir_from(None, None);
        assert_eq!(cwd_fallback, Path::new("./jorja-clipper"));
    }

    #[test]
    fn test_resolve_binary_with_path_separator() {
        let path = resolve_binary("./ffmpeg");
        assert_eq!(path.to_str().unwrap(), "./ffmpeg");

        let win_path = resolve_binary(r"C:\ffmpeg\bin\ffmpeg.exe");
        assert_eq!(win_path.to_str().unwrap(), r"C:\ffmpeg\bin\ffmpeg.exe");
    }

    #[test]
    fn test_resolve_binary_absolute_path() {
        let path = resolve_binary("/usr/bin/ffmpeg");
        assert_eq!(path.to_str().unwrap(), "/usr/bin/ffmpeg");
    }

    #[test]
    fn test_resolve_binary_order_and_file_checks() {
        let sidecar_dir = TempDir::new().unwrap();
        let path_dir = TempDir::new().unwrap();
        let fallback_dir = TempDir::new().unwrap();

        let sidecar_bin = create_test_binary(sidecar_dir.path(), "mytool", true);
        let path_bin = create_test_binary(path_dir.path(), "mytool", true);
        let fallback_bin = create_test_binary(fallback_dir.path(), "mytool", true);

        let joined_path = std::env::join_paths([path_dir.path()]).unwrap();

        // 1. Sidecar wins over PATH and fallback
        let resolved = resolve_binary_with(
            "mytool",
            Some(sidecar_bin.clone()),
            Some(joined_path.as_os_str()),
            &[fallback_dir.path()],
        );
        assert_eq!(resolved, sidecar_bin);

        // 2. PATH wins over Homebrew/fallback when sidecar is absent
        let resolved = resolve_binary_with(
            "mytool",
            None,
            Some(joined_path.as_os_str()),
            &[fallback_dir.path()],
        );
        assert_eq!(resolved, path_bin);

        // 3. Fallback used when neither sidecar nor PATH contains the binary
        let empty_dir = TempDir::new().unwrap();
        let empty_path = std::env::join_paths([empty_dir.path()]).unwrap();
        let resolved = resolve_binary_with(
            "mytool",
            None,
            Some(empty_path.as_os_str()),
            &[fallback_dir.path()],
        );
        assert_eq!(resolved, fallback_bin);

        // 4. Directories with the same name as the binary are ignored
        let dir_only = TempDir::new().unwrap();
        std::fs::create_dir(dir_only.path().join("mytool")).unwrap();
        let dir_path = std::env::join_paths([dir_only.path()]).unwrap();
        let resolved = resolve_binary_with(
            "mytool",
            Some(dir_only.path().join("mytool")),
            Some(dir_path.as_os_str()),
            &[dir_only.path()],
        );
        assert_eq!(resolved, Path::new("mytool"));

        // 5. On Unix, non-executable files are ignored
        #[cfg(unix)]
        {
            let nonexec_dir = TempDir::new().unwrap();
            let nonexec_file = create_test_binary(nonexec_dir.path(), "mytool", false);
            let nonexec_path = std::env::join_paths([nonexec_dir.path()]).unwrap();
            let resolved = resolve_binary_with(
                "mytool",
                Some(nonexec_file),
                Some(nonexec_path.as_os_str()),
                &[nonexec_dir.path()],
            );
            assert_eq!(resolved, Path::new("mytool"));
        }
    }
}
