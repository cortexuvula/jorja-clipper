use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::Mutex;
use tokio::time::interval;

use crate::controller::Controller;

/// Compute the cutoff timestamp for file expiration without panicking on
/// overflow or clock skew (e.g. system clock near `UNIX_EPOCH`).
fn compute_cutoff(now: SystemTime, max_age_days: u64) -> Option<SystemTime> {
    let max_age_secs = max_age_days.saturating_mul(24 * 60 * 60);
    now.checked_sub(Duration::from_secs(max_age_secs))
}

/// Clean up converted video files older than the specified age.
///
/// This runs as a background task to prevent accumulation of temporary
/// converted files during long application sessions. Before removing any
/// candidate file, it re-checks the controller's `last_play_path` so a file
/// that was opened mid-sweep is never deleted out from under the player.
pub async fn start_cleanup_task(
    clips_dir: PathBuf,
    max_age_days: u64,
    controller: Arc<Mutex<Controller>>,
) {
    let mut interval = interval(Duration::from_secs(3600)); // Run every hour

    loop {
        interval.tick().await;
        cleanup_old_files_with_guard(&clips_dir, max_age_days, || {
            let controller = Arc::clone(&controller);
            async move {
                let ctrl = controller.lock().await;
                ctrl.last_play_path.clone()
            }
        })
        .await;
    }
}

#[cfg(test)]
async fn cleanup_old_files(clips_dir: &Path, max_age_days: u64, protected: Option<&Path>) {
    let protected_owned = protected.map(Path::to_path_buf);
    cleanup_old_files_with_guard(clips_dir, max_age_days, || {
        let p = protected_owned.clone();
        async move { p }
    })
    .await;
}

async fn cleanup_old_files_with_guard<F, Fut>(
    clips_dir: &Path,
    max_age_days: u64,
    mut get_protected: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<PathBuf>>,
{
    let Some(cutoff) = compute_cutoff(SystemTime::now(), max_age_days) else {
        // Clock skew near UNIX_EPOCH or huge max_age_days: nothing can be older.
        return;
    };

    let mut entries = match tokio::fs::read_dir(clips_dir).await {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("[cleanup] Failed to read clips directory: {}", e);
            return;
        }
    };

    let mut consecutive_errors = 0u32;
    const MAX_CONSECUTIVE_ERRORS: u32 = 5;

    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => {
                consecutive_errors = 0;
                entry
            }
            Ok(None) => break,
            Err(e) => {
                consecutive_errors += 1;
                eprintln!("[cleanup] Failed to read directory entry: {}", e);
                if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                    eprintln!("[cleanup] Aborting sweep after consecutive read_dir errors");
                    break;
                }
                continue;
            }
        };

        // Use DirEntry::file_type (lstat semantics): skips directories and
        // symlinks without following them or blocking a Tokio worker thread.
        let file_type = match entry.file_type().await {
            Ok(ft) => ft,
            Err(e) => {
                eprintln!(
                    "[cleanup] Failed to read file type for {}: {}",
                    entry.path().display(),
                    e
                );
                continue;
            }
        };

        if !file_type.is_file() {
            continue;
        }

        // Check only the filename (works even if parent path contains non-UTF-8).
        let is_converted = entry
            .file_name()
            .to_string_lossy()
            .ends_with(".converted.mp4");

        if !is_converted {
            continue;
        }

        let path = entry.path();

        // Check file age without following symlinks.
        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(m) => m,
            Err(e) => {
                eprintln!(
                    "[cleanup] Failed to read metadata for {}: {}",
                    path.display(),
                    e
                );
                continue;
            }
        };

        let modified = match metadata.modified() {
            Ok(m) => m,
            Err(e) => {
                eprintln!(
                    "[cleanup] Failed to get modified time for {}: {}",
                    path.display(),
                    e
                );
                continue;
            }
        };

        if modified >= cutoff {
            continue;
        }

        // Re-check protected `last_play_path` immediately before deletion to
        // close the TOCTOU window if the user just opened this cached file.
        if let Some(protected_path) = get_protected().await {
            if files_equal(&path, &protected_path).await {
                continue;
            }
        }

        // Re-check mtime once more right before deletion in case a cache hit
        // refreshed mtime while the video was opening (before last_play_path
        // was committed in Phase 3).
        if let Ok(fresh_meta) = tokio::fs::symlink_metadata(&path).await {
            if let Ok(fresh_mtime) = fresh_meta.modified() {
                if fresh_mtime >= cutoff {
                    continue;
                }
            }
        }

        match tokio::fs::remove_file(&path).await {
            Ok(_) => println!("[cleanup] Removed old converted file: {}", path.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("[cleanup] Failed to remove {}: {}", path.display(), e),
        }
    }
}

/// Compare two paths for equality, canonicalizing both asynchronously so that
/// different textual forms of the same file (e.g. relative vs absolute, or
/// symlinked parent directories) compare equal without blocking Tokio workers.
async fn files_equal(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (
        tokio::fs::canonicalize(a).await,
        tokio::fs::canonicalize(b).await,
    ) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    #[test]
    fn test_compute_cutoff_handles_overflow_and_clock_skew() {
        // Huge max_age_days must not panic
        assert!(compute_cutoff(SystemTime::now(), u64::MAX).is_none());
        assert!(compute_cutoff(SystemTime::UNIX_EPOCH, u64::MAX).is_none());

        // System clock at UNIX_EPOCH with non-zero max_age_days must not panic
        // (returns Some(pre-1970) on platforms with signed SystemTime, or None).
        if let Some(t) = compute_cutoff(SystemTime::UNIX_EPOCH, 7) {
            assert!(t < SystemTime::UNIX_EPOCH);
        }

        // Zero days at UNIX_EPOCH returns UNIX_EPOCH
        assert_eq!(
            compute_cutoff(SystemTime::UNIX_EPOCH, 0),
            Some(SystemTime::UNIX_EPOCH)
        );

        // Normal 7-day cutoff succeeds
        let now = SystemTime::now();
        let cutoff = compute_cutoff(now, 7).unwrap();
        assert!(cutoff < now);
    }

    #[tokio::test]
    async fn test_cleanup_removes_old_converted_files() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let old_file = clips_dir.join("old_video.converted.mp4");
        let new_file = clips_dir.join("new_video.converted.mp4");
        let non_converted = clips_dir.join("original.mp4");

        fs::write(&old_file, "old content").unwrap();
        fs::write(&new_file, "new content").unwrap();
        fs::write(&non_converted, "original content").unwrap();

        let old_time = SystemTime::now() - Duration::from_secs(10 * 24 * 60 * 60);
        fs::OpenOptions::new()
            .write(true)
            .open(&old_file)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        cleanup_old_files(&clips_dir, 7, None).await;

        assert!(!old_file.exists());
        assert!(new_file.exists());
        assert!(non_converted.exists());
    }

    #[tokio::test]
    async fn test_cleanup_ignores_non_converted_files() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let files = vec![
            "video.mp4",
            "clip.mkv",
            "test.avi",
            "converted.mp4", // Missing leading dot
        ];

        for filename in &files {
            let path = clips_dir.join(filename);
            fs::write(&path, "content").unwrap();

            let old_time = SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60);
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
        }

        cleanup_old_files(&clips_dir, 7, None).await;

        for filename in &files {
            assert!(
                clips_dir.join(filename).exists(),
                "{} should not be deleted",
                filename
            );
        }
    }

    #[tokio::test]
    async fn test_cleanup_handles_missing_directory() {
        let nonexistent = PathBuf::from("/nonexistent/path/that/does/not/exist");
        cleanup_old_files(&nonexistent, 7, None).await;
    }

    #[tokio::test]
    async fn test_cleanup_respects_age_threshold() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let file_5_days = clips_dir.join("5days.converted.mp4");
        let file_10_days = clips_dir.join("10days.converted.mp4");
        let file_20_days = clips_dir.join("20days.converted.mp4");

        fs::write(&file_5_days, "5 days old").unwrap();
        fs::write(&file_10_days, "10 days old").unwrap();
        fs::write(&file_20_days, "20 days old").unwrap();

        let now = SystemTime::now();
        fs::OpenOptions::new()
            .write(true)
            .open(&file_5_days)
            .unwrap()
            .set_modified(now - Duration::from_secs(5 * 24 * 60 * 60))
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file_10_days)
            .unwrap()
            .set_modified(now - Duration::from_secs(10 * 24 * 60 * 60))
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file_20_days)
            .unwrap()
            .set_modified(now - Duration::from_secs(20 * 24 * 60 * 60))
            .unwrap();

        cleanup_old_files(&clips_dir, 7, None).await;

        assert!(file_5_days.exists());
        assert!(!file_10_days.exists());
        assert!(!file_20_days.exists());
    }

    #[tokio::test]
    async fn test_cleanup_ignores_directories() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let fake_dir = clips_dir.join("fake.converted.mp4");
        std::fs::create_dir(&fake_dir).unwrap();

        tokio::time::sleep(Duration::from_millis(30)).await;
        cleanup_old_files(&clips_dir, 0, None).await;

        assert!(fake_dir.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_cleanup_ignores_symlinks() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let target = temp_dir.path().join("real_video.mp4");
        fs::write(&target, "important video").unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60);
        fs::File::open(&target)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        let link = clips_dir.join("link.converted.mp4");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        cleanup_old_files(&clips_dir, 7, None).await;

        // Symlink and its target must both remain untouched
        assert!(link.symlink_metadata().is_ok());
        assert!(target.exists());
    }

    #[tokio::test]
    async fn test_cleanup_handles_empty_directory() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();
        cleanup_old_files(&clips_dir, 7, None).await;
    }

    #[tokio::test]
    async fn test_cleanup_with_zero_max_age() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let file = clips_dir.join("test.converted.mp4");
        std::fs::write(&file, "content").unwrap();

        // Sleep briefly so the file's mtime is strictly older than the cutoff
        // even on filesystems with coarse timestamp resolution.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        cleanup_old_files(&clips_dir, 0, None).await;

        assert!(!file.exists());
    }

    #[tokio::test]
    async fn test_cleanup_with_large_max_age() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let file = clips_dir.join("old.converted.mp4");
        std::fs::write(&file, "content").unwrap();

        let old_time = SystemTime::now() - Duration::from_secs(365 * 24 * 60 * 60);
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        cleanup_old_files(&clips_dir, 730, None).await;
        assert!(file.exists());

        // Extreme max_age_days must not panic
        cleanup_old_files(&clips_dir, u64::MAX, None).await;
        assert!(file.exists());
    }

    #[tokio::test]
    async fn test_cleanup_mixed_files() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let old_converted = clips_dir.join("old.converted.mp4");
        let new_converted = clips_dir.join("new.converted.mp4");
        let old_regular = clips_dir.join("old.mp4");
        let new_regular = clips_dir.join("new.mp4");

        std::fs::write(&old_converted, "old converted").unwrap();
        std::fs::write(&new_converted, "new converted").unwrap();
        std::fs::write(&old_regular, "old regular").unwrap();
        std::fs::write(&new_regular, "new regular").unwrap();

        let old_time = SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60);
        fs::OpenOptions::new()
            .write(true)
            .open(&old_converted)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&old_regular)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        cleanup_old_files(&clips_dir, 7, None).await;

        assert!(!old_converted.exists());
        assert!(new_converted.exists());
        assert!(old_regular.exists());
        assert!(new_regular.exists());
    }

    #[tokio::test]
    async fn test_cleanup_preserves_new_files() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let file = clips_dir.join("new.converted.mp4");
        std::fs::write(&file, "content").unwrap();

        cleanup_old_files(&clips_dir, 7, None).await;

        assert!(file.exists());
    }

    #[tokio::test]
    async fn test_cleanup_protects_currently_open_file() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let protected_file = clips_dir.join("playing.converted.mp4");
        std::fs::write(&protected_file, "content").unwrap();

        let deletable_file = clips_dir.join("stale.converted.mp4");
        std::fs::write(&deletable_file, "content").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        cleanup_old_files(&clips_dir, 0, Some(&protected_file)).await;

        assert!(
            protected_file.exists(),
            "protected converted file must not be deleted"
        );
        assert!(
            !deletable_file.exists(),
            "non-protected old file should be removed"
        );
    }

    #[tokio::test]
    async fn test_cleanup_rechecks_protected_before_removal() {
        let temp_dir = TempDir::new().unwrap();
        let clips_dir = temp_dir.path().to_path_buf();

        let file = clips_dir.join("just_opened.converted.mp4");
        std::fs::write(&file, "content").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        // Verify that the pre-delete guard callback is actually invoked right
        // before removal and protects the file when it becomes active.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let file_clone = file.clone();

        cleanup_old_files_with_guard(&clips_dir, 0, move || {
            let calls_ref = Arc::clone(&calls_ref);
            let file_clone = file_clone.clone();
            async move {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                Some(file_clone)
            }
        })
        .await;

        assert!(calls.load(Ordering::SeqCst) >= 1);
        assert!(
            file.exists(),
            "file protected at pre-delete re-check must survive"
        );
    }
}
