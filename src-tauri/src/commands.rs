use std::path::PathBuf;
use std::sync::Arc;

use tauri::{Emitter, State};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio::time::Duration;

use crate::clipper::{ClipResult, Clipper};
use crate::controller::Controller;
use crate::converter::{ConversionStatus, Converter};
use crate::settings::Settings;
use crate::storage::Clip;
use crate::video_server::VideoServer;

const CONVERSION_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);
const CLIP_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Response from opening a video, including playback path, authenticated stream
/// URL, and probed metadata.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OpenVideoResponse {
    /// Path to the video file to play (may be converted)
    pub play_path: String,
    /// Original canonicalized source path (for clipping and clip history)
    pub source_path: String,
    /// Ready authenticated local HTTP URL from `VideoServer`
    pub stream_url: String,
    /// Video duration in seconds
    pub duration: f64,
    /// Whether conversion was performed
    pub converted: bool,
}

/// Wrapper around a `tokio::task::JoinHandle` that aborts the spawned task on
/// drop. Prevents orphaned FFmpeg tasks when a command future is cancelled or
/// times out.
struct AbortOnDrop<T> {
    handle: JoinHandle<T>,
}

impl<T> AbortOnDrop<T> {
    fn new(handle: JoinHandle<T>) -> Self {
        Self { handle }
    }

    fn abort_handle(&self) -> tokio::task::AbortHandle {
        self.handle.abort_handle()
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Core logic for opening a video, separated from Tauri event emission.
///
/// The caller provides a `progress_tx` channel so conversion progress events
/// are forwarded to whichever consumer wires them up (e.g. Tauri events in
/// the `open_video` command, or a channel in tests).
pub async fn open_video_logic(
    controller: Arc<Mutex<Controller>>,
    video_server: Arc<Mutex<VideoServer>>,
    path: PathBuf,
    progress_tx: mpsc::Sender<ConversionStatus>,
) -> Result<OpenVideoResponse, String> {
    open_video_logic_with_timeout(
        controller,
        video_server,
        path,
        progress_tx,
        CONVERSION_TIMEOUT,
    )
    .await
}

async fn open_video_logic_with_timeout(
    controller: Arc<Mutex<Controller>>,
    video_server: Arc<Mutex<VideoServer>>,
    path: PathBuf,
    progress_tx: mpsc::Sender<ConversionStatus>,
    conversion_timeout: Duration,
) -> Result<OpenVideoResponse, String> {
    // Check file exists and is a regular file before any work
    if !path.exists() {
        return Err(format!("Video file does not exist: {}", path.display()));
    }
    if !path.is_file() {
        return Err(format!("Path is not a file: {}", path.display()));
    }

    // Canonicalize so symlinks/relative paths share consistent SQLite history keys
    let source_path = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());

    // Phase 1: Quick check, generation bump, and cancel any prior conversion
    let (generation, clips_dir) = {
        let mut ctrl = controller.lock().await;
        ctrl.open_generation = ctrl.open_generation.wrapping_add(1);
        let generation = ctrl.open_generation;
        if let Some(prev_abort) = ctrl.active_conversion_abort.take() {
            prev_abort.abort();
        }
        (generation, ctrl.clips_dir.clone())
    }; // Lock released here

    // Phase 2: Codec probing, conversion, and duration probing all run without
    // the controller lock and share cancellation/timeout handling. An MP4
    // container alone does not guarantee that its streams are web-compatible.
    let timeout_tx = progress_tx.clone();
    let source_for_task = source_path.clone();
    let mut media_task = AbortOnDrop::new(tokio::task::spawn(async move {
        let converted = !Converter::can_play_directly(&source_for_task).await?;
        let play_path = if converted {
            Converter::convert_to_mp4(&source_for_task, &clips_dir, progress_tx).await?
        } else {
            drop(progress_tx);
            source_for_task
        };
        // Probe the file actually played, since source containers may lack a
        // duration even when the converted MP4 has one.
        let duration = Converter::get_duration(&play_path).await?;
        Ok::<_, crate::error::AppError>((play_path, converted, duration))
    }));

    // Register abort handle unless a newer open_video already superseded us.
    {
        let mut ctrl = controller.lock().await;
        if ctrl.open_generation != generation {
            return Err("Video open superseded by newer request".to_string());
        }
        ctrl.active_conversion_abort = Some(media_task.abort_handle());
    }

    let (play_path, converted, duration) =
        match tokio::time::timeout(conversion_timeout, &mut media_task.handle).await {
            Ok(Ok(Ok(result))) => result,
            Ok(Ok(Err(e))) => {
                clear_conversion_abort_if_current(&controller, generation).await;
                return Err(e.to_string());
            }
            Ok(Err(join_err)) => {
                clear_conversion_abort_if_current(&controller, generation).await;
                if join_err.is_cancelled() {
                    return Err("Video open superseded by newer request".to_string());
                }
                let msg = format!("Video preparation panicked: {:?}", join_err.into_panic());
                let _ = timeout_tx.send(ConversionStatus::Failed(msg.clone())).await;
                return Err(msg);
            }
            Err(_) => {
                // Dropping the task aborts probing/conversion and kills FFmpeg.
                drop(media_task);
                clear_conversion_abort_if_current(&controller, generation).await;
                let msg = "Conversion timed out after 4 hours".to_string();
                let _ = timeout_tx.send(ConversionStatus::Failed(msg.clone())).await;
                return Err(msg);
            }
        };
    drop(timeout_tx);

    // Phase 3: Validate generation, load clips, and start VideoServer BEFORE
    // mutating Controller state so any Phase 3 failure leaves state intact.
    let mut ctrl = controller.lock().await;
    if ctrl.open_generation != generation {
        return Err("Video open superseded by newer request".to_string());
    }

    let clips = ctrl
        .fetch_clips_for_video(&source_path)
        .map_err(|e| e.to_string())?;

    let stream_url = {
        let mut server = video_server.lock().await;
        server.start_with_url(play_path.clone())?
    };

    // Commit state atomically only after every fallible step succeeded
    ctrl.current_video = Some(source_path.clone());
    // Record the file being played so the background cleanup task never
    // deletes the converted MP4 out from under the player.
    ctrl.last_play_path = Some(play_path.clone());
    ctrl.clip_count = clips.len() as i32;
    ctrl.active_conversion_abort = None;

    Ok(OpenVideoResponse {
        play_path: play_path.to_string_lossy().to_string(),
        source_path: source_path.to_string_lossy().to_string(),
        stream_url,
        duration,
        converted,
    })
}

async fn clear_conversion_abort_if_current(controller: &Arc<Mutex<Controller>>, generation: u64) {
    let mut ctrl = controller.lock().await;
    if ctrl.open_generation == generation {
        ctrl.active_conversion_abort = None;
    }
}

/// Open a video file, converting if necessary for web playback.
///
/// Uses a 3-phase approach to avoid holding the controller lock during conversion:
/// 1. Quick check (hold lock briefly to bump generation and cancel prior work)
/// 2. Codec probe, conversion, duration probe (no lock held — can take minutes to hours)
/// 3. Finalize (re-acquire lock, verify generation, start `VideoServer`, commit)
///
/// Emits progress events to the frontend during conversion and awaits event
/// draining before returning so no stray events race after playback begins.
#[tauri::command]
pub async fn open_video(
    app: tauri::AppHandle,
    state: State<'_, Arc<Mutex<Controller>>>,
    video_server: State<'_, Arc<Mutex<VideoServer>>>,
    path: String,
) -> Result<OpenVideoResponse, String> {
    let path = PathBuf::from(&path);

    // Create channel for conversion progress
    let (progress_tx, mut progress_rx) = mpsc::channel::<ConversionStatus>(100);

    // Spawn task to forward progress to frontend via Tauri events
    let app_clone = app.clone();
    let forwarder = tokio::spawn(async move {
        while let Some(status) = progress_rx.recv().await {
            match status {
                ConversionStatus::Started { duration } => {
                    if let Err(e) = app_clone.emit("conversion-started", duration) {
                        eprintln!("[commands] Failed to emit conversion-started: {}", e);
                    }
                }
                ConversionStatus::Progress(percent) => {
                    if let Err(e) = app_clone.emit("conversion-progress", percent) {
                        eprintln!("[commands] Failed to emit conversion-progress: {}", e);
                    }
                }
                ConversionStatus::Completed { output_path } => {
                    if let Err(e) = app_clone.emit(
                        "conversion-completed",
                        output_path.to_string_lossy().to_string(),
                    ) {
                        eprintln!("[commands] Failed to emit conversion-completed: {}", e);
                    }
                }
                ConversionStatus::Failed(error) => {
                    if let Err(e) = app_clone.emit("conversion-failed", error) {
                        eprintln!("[commands] Failed to emit conversion-failed: {}", e);
                    }
                }
                ConversionStatus::FallbackToTranscode => {
                    if let Err(e) = app_clone.emit("conversion-fallback", ()) {
                        eprintln!("[commands] Failed to emit conversion-fallback: {}", e);
                    }
                }
            }
        }
    });

    // Call the core logic; `progress_tx` is moved in and dropped before it returns,
    // allowing the forwarder task to drain all queued events and exit cleanly.
    let result = open_video_logic(
        state.inner().clone(),
        video_server.inner().clone(),
        path,
        progress_tx,
    )
    .await;

    if let Err(e) = forwarder.await {
        eprintln!("[commands] Conversion event forwarder task panicked: {}", e);
    }

    result
}

/// Core logic for saving a clip, separated from Tauri wrapper for testability.
///
/// Uses a 3-phase approach to minimize lock contention:
/// 1. Acquire single-permit `clip_semaphore` (owned RAII permit) + compute paths
/// 2. Run FFmpeg clip extraction in an `AbortOnDrop` task bounded by `CLIP_TIMEOUT`
/// 3. Re-acquire lock to persist clip metadata in SQLite
///
/// Because the permit is an owned `OwnedSemaphorePermit` and the FFmpeg task is
/// wrapped in `AbortOnDrop`, early returns, panics, timeouts, and future
/// cancellations always release the permit and kill FFmpeg without deadlocking.
pub async fn save_clip_logic(
    controller: Arc<Mutex<Controller>>,
    current_pos: f64,
    duration: f64,
) -> Result<ClipResult, String> {
    if !current_pos.is_finite() || !duration.is_finite() || current_pos < 0.0 || duration <= 0.0 {
        return Err(
            "Invalid clip position or duration: must be finite with position >= 0 and duration > 0"
                .to_string(),
        );
    }

    // Phase 1: Quick setup (hold lock briefly)
    let (_permit, clipper, video_path, output_path, start_time, end_time) = {
        let ctrl = controller.lock().await;

        let permit = Arc::clone(&ctrl.clip_semaphore)
            .try_acquire_owned()
            .map_err(|_| "Clip already in progress".to_string())?;

        let video_path = ctrl
            .current_video
            .clone()
            .ok_or_else(|| "No video loaded".to_string())?;

        let (start, end) = ctrl.clipper.calculate_times(current_pos, duration);

        // Validate clip has positive duration (permit drops automatically on error)
        Clipper::validate_times(start, end)?;

        // Both existing files and history rows reserve filenames. A file may
        // have been removed externally before the next history refresh; reusing
        // its path would let the old history entry delete the new highlight.
        let mut clip_number = ctrl
            .clipper
            .next_clip_number(&video_path, ctrl.settings.output_dir.as_deref())
            .map_err(|e| e.to_string())?;
        let output = loop {
            let candidate = ctrl
                .clipper
                .output_path(
                    &video_path,
                    clip_number,
                    ctrl.settings.output_dir.as_deref(),
                )
                .map_err(|e| e.to_string())?;
            let candidate_str = candidate
                .to_str()
                .ok_or_else(|| "Output path contains non-UTF8 characters".to_string())?;
            if !ctrl
                .store
                .contains_clip_path(candidate_str)
                .map_err(|e| e.to_string())?
            {
                break candidate;
            }
            clip_number = clip_number
                .checked_add(1)
                .ok_or_else(|| "Clip numbering exhausted".to_string())?;
        };

        let clipper = ctrl.clipper.clone();

        (permit, clipper, video_path, output, start, end)
    }; // MutexGuard dropped here; `_permit` stays held through Phase 2 & 3

    // Phase 2: FFmpeg execution (no lock held — other commands can proceed)
    let mut clip_task = AbortOnDrop::new(tokio::task::spawn({
        let clipper = clipper.clone();
        let video_path = video_path.clone();
        let output_path = output_path.clone();
        async move {
            clipper
                .save_clip(&video_path, start_time, end_time, &output_path)
                .await
                .map_err(|e| e.to_string())
        }
    }));

    let result = match tokio::time::timeout(CLIP_TIMEOUT, &mut clip_task.handle).await {
        Ok(Ok(r)) => r,
        Ok(Err(join_err)) => {
            if join_err.is_panic() {
                Err(format!(
                    "Clip generation panicked: {:?}",
                    join_err.into_panic()
                ))
            } else {
                Err(format!("Clip task cancelled: {}", join_err))
            }
        }
        Err(_) => {
            drop(clip_task);
            Err("Clip generation timed out after 10 minutes".to_string())
        }
    };

    // Phase 3: Update state (re-acquire lock)
    if let Ok(ref clip_result) = result {
        if clip_result.success {
            let video_path_str = video_path.to_str().ok_or_else(|| {
                let msg = "Video path contains non-UTF8 characters".to_string();
                eprintln!("[commands] Failed to record clip in SQLite: {}", msg);
                msg
            })?;

            let mut ctrl = controller.lock().await;
            if let Err(e) =
                ctrl.store
                    .add_clip(video_path_str, &clip_result.path, start_time, end_time)
            {
                eprintln!("[commands] Failed to save clip metadata to SQLite: {}", e);
                return Err(format!(
                    "Clip saved to disk, but failed to record in database: {}",
                    e
                ));
            }
            if ctrl.current_video.as_deref() == Some(video_path.as_path()) {
                ctrl.clip_count += 1;
            }
        }
    }

    result
}

#[tauri::command]
pub async fn save_clip(
    state: State<'_, Arc<Mutex<Controller>>>,
    current_pos: f64,
    duration: f64,
) -> Result<ClipResult, String> {
    save_clip_logic(state.inner().clone(), current_pos, duration).await
}

/// Core logic for getting clips, separated from Tauri wrapper for testability
pub async fn get_clips_logic(controller: Arc<Mutex<Controller>>) -> Result<Vec<Clip>, String> {
    let mut ctrl = controller.lock().await;
    ctrl.get_clips().map_err(|e| e.to_string())
}

/// Return all saved clips for the currently loaded video.
#[tauri::command]
pub async fn get_clips(state: State<'_, Arc<Mutex<Controller>>>) -> Result<Vec<Clip>, String> {
    get_clips_logic(state.inner().clone()).await
}

/// Core logic for deleting a clip, separated from Tauri wrapper for testability
pub async fn delete_clip_logic(controller: Arc<Mutex<Controller>>, id: i64) -> Result<(), String> {
    let ctrl = controller.lock().await;
    ctrl.delete_clip(id).map_err(|e| e.to_string())
}

/// Delete a clip by ID — looks up the authoritative clip path in SQLite,
/// removes the file from disk, and deletes the DB entry.
#[tauri::command]
pub async fn delete_clip(state: State<'_, Arc<Mutex<Controller>>>, id: i64) -> Result<(), String> {
    delete_clip_logic(state.inner().clone(), id).await
}

/// Core logic for starting/refreshing the video server for the currently loaded video.
pub async fn start_video_server_logic(
    controller: Arc<Mutex<Controller>>,
    video_server: Arc<Mutex<VideoServer>>,
) -> Result<String, String> {
    let play_path = {
        let ctrl = controller.lock().await;
        ctrl.last_play_path
            .clone()
            .ok_or_else(|| "No video loaded".to_string())?
    };
    let mut server = video_server.lock().await;
    server.start_with_url(play_path)
}

/// Start (or refresh) the local HTTP server to stream the currently loaded video
/// with range request support and per-session token authentication.
#[tauri::command]
pub async fn start_video_server(
    state: State<'_, Arc<Mutex<Controller>>>,
    video_server: State<'_, Arc<Mutex<VideoServer>>>,
) -> Result<String, String> {
    start_video_server_logic(state.inner().clone(), video_server.inner().clone()).await
}

/// Core logic for getting settings, separated from Tauri wrapper for testability
pub async fn get_settings_logic(controller: Arc<Mutex<Controller>>) -> Result<Settings, String> {
    let ctrl = controller.lock().await;
    Ok(ctrl.settings.clone())
}

/// Load application settings from disk.
///
/// Returns the current settings or defaults if no settings file exists.
#[tauri::command]
pub async fn get_settings(state: State<'_, Arc<Mutex<Controller>>>) -> Result<Settings, String> {
    get_settings_logic(state.inner().clone()).await
}

/// Core logic for saving settings, separated from Tauri wrapper for testability
pub async fn save_settings_logic(
    controller: Arc<Mutex<Controller>>,
    settings: Settings,
) -> Result<(), String> {
    let mut ctrl = controller.lock().await;
    ctrl.update_settings(settings).map_err(|e| e.to_string())
}

/// Save application settings to disk.
///
/// Validates settings before saving (buffer values 0-60 seconds, clip_key single char).
/// Normalizes empty output_dir to None.
#[tauri::command]
pub async fn save_settings(
    state: State<'_, Arc<Mutex<Controller>>>,
    settings: Settings,
) -> Result<(), String> {
    save_settings_logic(state.inner().clone(), settings).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;
    use tokio::process::Command;

    fn create_test_controller() -> (Arc<Mutex<Controller>>, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("config.json");
        let db_path = temp_dir.path().join("test.db");
        let clips_dir = temp_dir.path().join("clips");

        let controller = Controller::with_paths(config_path, db_path, clips_dir).unwrap();
        (Arc::new(Mutex::new(controller)), temp_dir)
    }

    fn create_test_video_server() -> Arc<Mutex<VideoServer>> {
        Arc::new(Mutex::new(VideoServer::new()))
    }

    fn progress_channel() -> (
        mpsc::Sender<ConversionStatus>,
        mpsc::Receiver<ConversionStatus>,
    ) {
        mpsc::channel(100)
    }

    async fn create_test_video(path: &std::path::Path, duration_secs: u32, color: &str) {
        let d_str = duration_secs.to_string();
        let lavfi = format!("color=c={}:s=320x240:d={}", color, duration_secs);
        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                &lavfi,
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-t",
                &d_str,
                path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "Failed to create test video {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn test_get_settings_logic() {
        let (controller, _temp_dir) = create_test_controller();

        let settings = get_settings_logic(controller).await.unwrap();

        assert_eq!(settings.buffer_before, 5.0);
        assert_eq!(settings.buffer_after, 5.0);
        assert_eq!(settings.clip_key, "c");
    }

    #[tokio::test]
    async fn test_save_settings_logic() {
        let (controller, _temp_dir) = create_test_controller();

        let new_settings = Settings {
            buffer_before: 10.0,
            buffer_after: 10.0,
            clip_key: "v".to_string(),
            output_dir: None,
            theme: crate::settings::Theme::Dark,
        };

        let result = save_settings_logic(controller.clone(), new_settings).await;
        assert!(result.is_ok());

        let settings = get_settings_logic(controller).await.unwrap();
        assert_eq!(settings.buffer_before, 10.0);
        assert_eq!(settings.buffer_after, 10.0);
        assert_eq!(settings.clip_key, "v");
    }

    #[tokio::test]
    async fn test_save_settings_logic_normalizes_empty_output_dir() {
        let (controller, _temp_dir) = create_test_controller();

        let settings = Settings {
            buffer_before: 5.0,
            buffer_after: 5.0,
            clip_key: "c".to_string(),
            output_dir: Some(PathBuf::from("   ")),
            theme: crate::settings::Theme::Dark,
        };

        let result = save_settings_logic(controller.clone(), settings).await;
        assert!(result.is_ok());

        let saved_settings = get_settings_logic(controller).await.unwrap();
        assert_eq!(saved_settings.output_dir, None);
    }

    #[tokio::test]
    async fn test_get_clips_logic_empty() {
        let (controller, _temp_dir) = create_test_controller();

        let clips = get_clips_logic(controller).await.unwrap();
        assert_eq!(clips.len(), 0);
    }

    #[tokio::test]
    async fn test_get_clips_logic_with_clips() {
        let (controller, _controller_temp_dir) = create_test_controller();
        let temp_dir = TempDir::new().unwrap();

        let video_path = temp_dir.path().join("test_video.mp4");
        std::fs::write(&video_path, "fake video content").unwrap();

        let clip1_path = temp_dir.path().join("clip1.mp4");
        let clip2_path = temp_dir.path().join("clip2.mp4");
        std::fs::write(&clip1_path, "clip 1 content").unwrap();
        std::fs::write(&clip2_path, "clip 2 content").unwrap();

        {
            let mut ctrl = controller.lock().await;
            ctrl.current_video = Some(video_path.clone());
            ctrl.store
                .add_clip(
                    video_path.to_str().unwrap(),
                    clip1_path.to_str().unwrap(),
                    10.0,
                    20.0,
                )
                .unwrap();
            ctrl.store
                .add_clip(
                    video_path.to_str().unwrap(),
                    clip2_path.to_str().unwrap(),
                    30.0,
                    40.0,
                )
                .unwrap();
        }

        let clips = get_clips_logic(controller).await.unwrap();
        assert_eq!(clips.len(), 2);
    }

    #[tokio::test]
    async fn test_delete_clip_logic_uses_authoritative_db_path() {
        let (controller, _controller_temp_dir) = create_test_controller();
        let temp_dir = TempDir::new().unwrap();

        let video_path = temp_dir.path().join("test_video.mp4");
        std::fs::write(&video_path, "fake video content").unwrap();

        let clip_path = temp_dir.path().join("clip1.mp4");
        std::fs::write(&clip_path, "fake clip content").unwrap();

        let unrelated_file = temp_dir.path().join("do_not_delete.txt");
        std::fs::write(&unrelated_file, "important").unwrap();

        let clip_id = {
            let mut ctrl = controller.lock().await;
            ctrl.current_video = Some(video_path.clone());
            let clip = ctrl
                .store
                .add_clip(
                    video_path.to_str().unwrap(),
                    clip_path.to_str().unwrap(),
                    10.0,
                    20.0,
                )
                .unwrap();
            clip.id
        };

        let result = delete_clip_logic(controller.clone(), clip_id).await;
        assert!(result.is_ok());
        assert!(!clip_path.exists());
        assert!(unrelated_file.exists());

        let clips = get_clips_logic(controller).await.unwrap();
        assert_eq!(clips.len(), 0);
    }

    #[tokio::test]
    async fn test_delete_clip_logic_propagates_fs_error_and_keeps_db_row() {
        let (controller, temp_dir) = create_test_controller();

        let dir_as_clip = temp_dir.path().join("not_a_file_dir");
        std::fs::create_dir(&dir_as_clip).unwrap();

        let clip_id = {
            let ctrl = controller.lock().await;
            ctrl.store
                .add_clip("/test/video.mp4", dir_as_clip.to_str().unwrap(), 0.0, 5.0)
                .unwrap()
                .id
        };

        let result = delete_clip_logic(controller.clone(), clip_id).await;
        assert!(result.is_err());

        // DB row must remain preserved
        let ctrl = controller.lock().await;
        assert!(ctrl.store.get_clip_by_id(clip_id).unwrap().is_some());
    }

    #[tokio::test]
    async fn test_save_clip_logic_no_video_releases_permit() {
        let (controller, _temp_dir) = create_test_controller();

        let result = save_clip_logic(controller.clone(), 10.0, 100.0).await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "No video loaded");

        let ctrl = controller.lock().await;
        assert!(!ctrl.is_clipping());
        assert_eq!(ctrl.clip_semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn test_save_clip_logic_rejects_non_finite_and_invalid_bounds() {
        let (controller, _temp_dir) = create_test_controller();

        let bad_cases = [
            (f64::NAN, 10.0),
            (5.0, f64::NAN),
            (f64::INFINITY, 10.0),
            (5.0, f64::INFINITY),
            (-1.0, 10.0),
            (5.0, 0.0),
            (5.0, -5.0),
        ];

        for (pos, dur) in bad_cases {
            let result = save_clip_logic(controller.clone(), pos, dur).await;
            assert!(
                result.is_err(),
                "Expected error for pos={:?}, dur={:?}",
                pos,
                dur
            );
        }

        let ctrl = controller.lock().await;
        assert_eq!(ctrl.clip_semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn test_save_clip_logic_already_clipping() {
        let (controller, _temp_dir) = create_test_controller();
        let temp_dir = TempDir::new().unwrap();

        let video_path = temp_dir.path().join("test_video.mp4");
        std::fs::write(&video_path, "fake video content").unwrap();

        let held_permit = {
            let mut ctrl = controller.lock().await;
            ctrl.current_video = Some(video_path);
            Arc::clone(&ctrl.clip_semaphore)
                .try_acquire_owned()
                .unwrap()
        };

        let result = save_clip_logic(controller.clone(), 10.0, 100.0).await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "Clip already in progress");

        drop(held_permit);
        let ctrl = controller.lock().await;
        assert!(!ctrl.is_clipping());
    }

    #[tokio::test]
    async fn test_save_clip_logic_cancellation_releases_permit() {
        let (controller, temp_dir) = create_test_controller();

        let video_path = temp_dir.path().join("test_video.mp4");
        create_test_video(&video_path, 6, "blue").await;

        {
            let mut ctrl = controller.lock().await;
            ctrl.current_video = Some(video_path);
        }

        // Start save_clip_logic in a spawned task and abort it quickly to
        // simulate future cancellation mid-Phase 2.
        let handle = tokio::spawn(save_clip_logic(controller.clone(), 3.0, 6.0));
        tokio::time::sleep(Duration::from_millis(10)).await;
        handle.abort();
        let _ = handle.await;

        // Permit MUST be released even after task cancellation!
        let ctrl = controller.lock().await;
        assert!(!ctrl.is_clipping());
        assert_eq!(ctrl.clip_semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn test_open_video_logic_file_not_found() {
        let (controller, _temp_dir) = create_test_controller();
        let video_server = create_test_video_server();
        let (tx, _rx) = progress_channel();

        let result = open_video_logic(
            controller,
            video_server,
            PathBuf::from("/nonexistent/video.mp4"),
            tx,
        )
        .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("does not exist"));
    }

    #[tokio::test]
    async fn test_open_video_logic_rejects_directory() {
        let (controller, temp_dir) = create_test_controller();
        let video_server = create_test_video_server();
        let (tx, _rx) = progress_channel();

        let result = open_video_logic(
            controller.clone(),
            video_server,
            temp_dir.path().to_path_buf(),
            tx,
        )
        .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not a file"));

        let ctrl = controller.lock().await;
        assert!(ctrl.current_video.is_none());
        assert!(ctrl.last_play_path.is_none());
    }

    #[tokio::test]
    async fn test_open_video_logic_failure_preserves_previous_state() {
        let (controller, temp_dir) = create_test_controller();
        let video_server = create_test_video_server();

        // First open a valid video
        let good_video = temp_dir.path().join("good.mp4");
        create_test_video(&good_video, 2, "green").await;
        let canonical_good = std::fs::canonicalize(&good_video).unwrap();

        let (tx1, _rx1) = progress_channel();
        let ok_res = open_video_logic(
            controller.clone(),
            video_server.clone(),
            good_video.clone(),
            tx1,
        )
        .await
        .unwrap();
        assert_eq!(ok_res.source_path, canonical_good.to_string_lossy());

        // Now try to open a corrupt MP4 that fails ffprobe duration check
        let corrupt_video = temp_dir.path().join("corrupt.mp4");
        std::fs::write(&corrupt_video, b"this is definitely not a valid mp4").unwrap();

        let (tx2, _rx2) = progress_channel();
        let err_res =
            open_video_logic(controller.clone(), video_server.clone(), corrupt_video, tx2).await;
        assert!(err_res.is_err());

        // Controller must STILL point to the previously loaded good video
        let ctrl = controller.lock().await;
        assert_eq!(ctrl.current_video, Some(canonical_good.clone()));
        assert_eq!(ctrl.last_play_path, Some(canonical_good));
    }

    #[tokio::test]
    async fn test_open_video_logic_concurrent_generation_guard() {
        let (controller, temp_dir) = create_test_controller();
        let video_server = create_test_video_server();

        // Slow-to-convert non-web MKV (needs conversion) vs fast web-compatible MP4
        let slow_mkv = temp_dir.path().join("slow.mkv");
        let fast_mp4 = temp_dir.path().join("fast.mp4");
        create_test_video(&slow_mkv, 2, "red").await;
        create_test_video(&fast_mp4, 2, "blue").await;
        let canonical_fast = std::fs::canonicalize(&fast_mp4).unwrap();

        let (tx_slow, _rx_slow) = progress_channel();
        let slow_handle = tokio::spawn(open_video_logic(
            controller.clone(),
            video_server.clone(),
            slow_mkv,
            tx_slow,
        ));

        // Wait briefly so slow_handle registers generation 1 and enters conversion
        tokio::time::sleep(Duration::from_millis(15)).await;

        let (tx_fast, _rx_fast) = progress_channel();
        let fast_res =
            open_video_logic(controller.clone(), video_server.clone(), fast_mp4, tx_fast).await;
        assert!(
            fast_res.is_ok(),
            "Newer open_video should succeed: {:?}",
            fast_res.err()
        );

        let slow_res = slow_handle.await.unwrap();
        // Either slow finished before fast started (then fast won after), or slow was superseded.
        // In BOTH cases, the final Controller state MUST be fast_mp4!
        let _ = slow_res;
        let ctrl = controller.lock().await;
        assert_eq!(ctrl.current_video, Some(canonical_fast.clone()));
        assert_eq!(ctrl.last_play_path, Some(canonical_fast));
    }

    #[tokio::test]
    async fn test_open_video_logic_conversion_timeout_emits_failed_status() {
        let (controller, temp_dir) = create_test_controller();
        let video_server = create_test_video_server();

        let video_mkv = temp_dir.path().join("timeout_test.mkv");
        create_test_video(&video_mkv, 2, "yellow").await;

        let (tx, mut rx) = progress_channel();
        // Zero-duration timeout guarantees immediate timeout in Phase 2
        let res = open_video_logic_with_timeout(
            controller.clone(),
            video_server,
            video_mkv,
            tx,
            Duration::from_nanos(1),
        )
        .await;

        assert!(res.is_err());
        assert!(res.unwrap_err().contains("timed out"));

        let mut saw_failed = false;
        while let Some(status) = rx.recv().await {
            if matches!(status, ConversionStatus::Failed(msg) if msg.contains("timed out")) {
                saw_failed = true;
            }
        }
        assert!(
            saw_failed,
            "Conversion timeout must emit ConversionStatus::Failed so UI overlay clears"
        );
    }

    #[tokio::test]
    async fn test_open_video_logic_web_format() {
        let (controller, _temp_dir) = create_test_controller();
        let video_server = create_test_video_server();
        let test_dir = TempDir::new().unwrap();
        let video_path = test_dir.path().join("test_video.mp4");
        create_test_video(&video_path, 2, "black").await;
        let canonical = std::fs::canonicalize(&video_path).unwrap();

        let (tx, _rx) = progress_channel();
        let result =
            open_video_logic(controller.clone(), video_server.clone(), video_path, tx).await;

        assert!(result.is_ok(), "Should succeed: {:?}", result.err());
        let response = result.unwrap();

        assert_eq!(response.source_path, canonical.to_string_lossy());
        assert!(!response.converted, "MP4 should not need conversion");
        assert!(response.stream_url.starts_with("http://127.0.0.1:"));
        assert!(response.stream_url.contains("/video?v="));
        assert!(
            response.duration >= 1.5 && response.duration <= 2.5,
            "Duration should be ~2 seconds"
        );

        let ctrl = controller.lock().await;
        assert_eq!(ctrl.current_video, Some(canonical.clone()));
        assert_eq!(ctrl.last_play_path, Some(canonical));
    }

    #[tokio::test]
    async fn test_open_video_logic_non_web_format() {
        let (controller, _temp_dir) = create_test_controller();
        let video_server = create_test_video_server();
        let test_dir = TempDir::new().unwrap();
        let video_path = test_dir.path().join("test_video.mkv");
        create_test_video(&video_path, 2, "red").await;
        let canonical = std::fs::canonicalize(&video_path).unwrap();

        let (tx, mut rx) = progress_channel();
        let result =
            open_video_logic(controller.clone(), video_server.clone(), video_path, tx).await;

        assert!(result.is_ok(), "Should succeed: {:?}", result.err());
        let response = result.unwrap();

        assert_eq!(response.source_path, canonical.to_string_lossy());
        assert!(response.converted, "MKV should need conversion");
        assert!(response.play_path.ends_with(".converted.mp4"));
        assert!(response.stream_url.starts_with("http://127.0.0.1:"));
        assert!(response.stream_url.contains("/video?v="));
        assert!(
            response.duration >= 1.5 && response.duration <= 2.5,
            "Duration should be ~2 seconds"
        );

        let mut saw_completed = false;
        while let Some(status) = rx.recv().await {
            if matches!(status, ConversionStatus::Completed { .. }) {
                saw_completed = true;
            }
        }
        assert!(saw_completed, "Expected ConversionStatus::Completed event");

        let ctrl = controller.lock().await;
        assert_eq!(ctrl.current_video, Some(canonical));
    }

    #[tokio::test]
    async fn test_open_video_converts_mp4_with_unsupported_codec() {
        let (controller, temp_dir) = create_test_controller();
        let video_server = create_test_video_server();
        let video_path = temp_dir.path().join("mpeg4-part2.mp4");
        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=160x120:d=2",
                "-c:v",
                "mpeg4",
            ])
            .arg(&video_path)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let canonical = std::fs::canonicalize(&video_path).unwrap();

        let (tx, _rx) = progress_channel();
        let response = open_video_logic(controller.clone(), video_server, video_path, tx)
            .await
            .unwrap();
        assert!(response.converted);
        assert!(response.play_path.ends_with(".converted.mp4"));
        assert_eq!(response.source_path, canonical.to_string_lossy());
        assert!(
            Converter::can_play_directly(std::path::Path::new(&response.play_path))
                .await
                .unwrap()
        );
        assert!(response.duration > 1.5 && response.duration < 2.5);

        let ctrl = controller.lock().await;
        assert_eq!(ctrl.current_video, Some(canonical));
        assert_eq!(ctrl.last_play_path, Some(PathBuf::from(response.play_path)));
        assert!(ctrl.active_conversion_abort.is_none());
    }

    #[tokio::test]
    async fn test_start_video_server_logic_no_video_loaded() {
        let (controller, _temp_dir) = create_test_controller();
        let video_server = create_test_video_server();

        let result = start_video_server_logic(controller, video_server).await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "No video loaded");
    }

    #[tokio::test]
    async fn test_start_video_server_logic_uses_controller_play_path() {
        let (controller, temp_dir) = create_test_controller();
        let video_path = temp_dir.path().join("test_video.mp4");
        std::fs::write(&video_path, "fake video content").unwrap();

        {
            let mut ctrl = controller.lock().await;
            ctrl.last_play_path = Some(video_path);
        }

        let video_server = create_test_video_server();
        let result = start_video_server_logic(controller, video_server.clone()).await;

        assert!(result.is_ok(), "Should succeed: {:?}", result.err());
        let url = result.unwrap();

        let token = video_server.lock().await.token().to_string();
        assert!(url.starts_with("http://127.0.0.1:"));
        assert!(url.contains(&format!("/{}/video?v=", token)));
    }

    #[tokio::test]
    async fn test_get_clips_logic_no_video_loaded() {
        let (controller, _temp_dir) = create_test_controller();

        let result = get_clips_logic(controller).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn test_save_settings_logic_with_output_dir() {
        let (controller, temp_dir) = create_test_controller();

        let output_dir = temp_dir.path().join("custom_output");
        std::fs::create_dir_all(&output_dir).unwrap();

        let settings = Settings {
            buffer_before: 3.0,
            buffer_after: 8.0,
            clip_key: "v".to_string(),
            output_dir: Some(output_dir.clone()),
            theme: crate::settings::Theme::Light,
        };

        let result = save_settings_logic(controller.clone(), settings).await;
        assert!(result.is_ok());

        let loaded = get_settings_logic(controller).await.unwrap();
        assert_eq!(loaded.buffer_before, 3.0);
        assert_eq!(loaded.buffer_after, 8.0);
        assert_eq!(loaded.clip_key, "v");
        assert_eq!(loaded.output_dir, Some(output_dir));
        assert_eq!(loaded.theme, crate::settings::Theme::Light);
    }

    #[tokio::test]
    async fn test_save_settings_logic_invalid_buffer_before() {
        let (controller, _temp_dir) = create_test_controller();

        let settings = Settings {
            buffer_before: -1.0,
            buffer_after: 5.0,
            clip_key: "c".to_string(),
            output_dir: None,
            theme: crate::settings::Theme::Dark,
        };

        let result = save_settings_logic(controller, settings).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Buffer before"));
    }

    #[tokio::test]
    async fn test_save_settings_logic_invalid_buffer_after() {
        let (controller, _temp_dir) = create_test_controller();

        let settings = Settings {
            buffer_before: 5.0,
            buffer_after: -1.0,
            clip_key: "c".to_string(),
            output_dir: None,
            theme: crate::settings::Theme::Dark,
        };

        let result = save_settings_logic(controller, settings).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Buffer after"));
    }

    #[tokio::test]
    async fn test_save_settings_logic_invalid_clip_key() {
        let (controller, _temp_dir) = create_test_controller();

        let settings = Settings {
            buffer_before: 5.0,
            buffer_after: 5.0,
            clip_key: "ab".to_string(),
            output_dir: None,
            theme: crate::settings::Theme::Dark,
        };

        let result = save_settings_logic(controller, settings).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Clip key"));
    }

    #[tokio::test]
    async fn test_save_settings_logic_buffer_too_large() {
        let (controller, _temp_dir) = create_test_controller();

        let settings = Settings {
            buffer_before: 120.0,
            buffer_after: 5.0,
            clip_key: "c".to_string(),
            output_dir: None,
            theme: crate::settings::Theme::Dark,
        };

        let result = save_settings_logic(controller, settings).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Buffer before"));
    }

    #[tokio::test]
    async fn test_save_settings_logic_empty_clip_key() {
        let (controller, _temp_dir) = create_test_controller();

        let settings = Settings {
            buffer_before: 5.0,
            buffer_after: 5.0,
            clip_key: "".to_string(),
            output_dir: None,
            theme: crate::settings::Theme::Dark,
        };

        let result = save_settings_logic(controller, settings).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Clip key"));
    }

    #[tokio::test]
    async fn test_save_settings_logic_nonexistent_output_dir() {
        let (controller, _temp_dir) = create_test_controller();

        let settings = Settings {
            buffer_before: 5.0,
            buffer_after: 5.0,
            clip_key: "c".to_string(),
            output_dir: Some(PathBuf::from("/nonexistent/path/that/does/not/exist")),
            theme: crate::settings::Theme::Dark,
        };

        let result = save_settings_logic(controller, settings).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Output directory"));
    }

    #[tokio::test]
    async fn test_get_clips_logic_with_current_video() {
        let (controller, temp_dir) = create_test_controller();

        let video_path = temp_dir.path().join("test_video.mp4");
        create_test_video(&video_path, 2, "blue").await;

        {
            let mut ctrl = controller.lock().await;
            ctrl.current_video = Some(video_path);
        }

        let result = get_clips_logic(controller).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn test_save_settings_logic_max_valid_buffers() {
        let (controller, _temp_dir) = create_test_controller();

        let settings = Settings {
            buffer_before: 60.0,
            buffer_after: 60.0,
            clip_key: "c".to_string(),
            output_dir: None,
            theme: crate::settings::Theme::Dark,
        };

        let result = save_settings_logic(controller.clone(), settings).await;
        assert!(result.is_ok());

        let loaded = get_settings_logic(controller).await.unwrap();
        assert_eq!(loaded.buffer_before, 60.0);
        assert_eq!(loaded.buffer_after, 60.0);
    }

    #[tokio::test]
    async fn test_save_settings_logic_zero_buffers() {
        let (controller, _temp_dir) = create_test_controller();

        let settings = Settings {
            buffer_before: 0.0,
            buffer_after: 0.0,
            clip_key: "c".to_string(),
            output_dir: None,
            theme: crate::settings::Theme::Dark,
        };

        let result = save_settings_logic(controller.clone(), settings).await;
        assert!(result.is_ok());

        let loaded = get_settings_logic(controller).await.unwrap();
        assert_eq!(loaded.buffer_before, 0.0);
        assert_eq!(loaded.buffer_after, 0.0);
    }

    #[tokio::test]
    async fn test_delete_clip_logic_nonexistent_clip() {
        let (controller, _temp_dir) = create_test_controller();

        let result = delete_clip_logic(controller, 999).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_open_video_logic_with_webm_format() {
        let (controller, temp_dir) = create_test_controller();
        let video_server = create_test_video_server();

        let video_path = temp_dir.path().join("test_video.webm");
        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=320x240:d=2",
                "-c:v",
                "libvpx-vp9",
                "-t",
                "2",
                video_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "Failed to create WebM test video");
        let canonical = std::fs::canonicalize(&video_path).unwrap();

        let (tx, _rx) = progress_channel();
        let result = open_video_logic(controller.clone(), video_server, video_path, tx).await;

        assert!(result.is_ok(), "Should succeed: {:?}", result.err());
        let response = result.unwrap();

        assert_eq!(response.source_path, canonical.to_string_lossy());
        assert!(!response.converted);
        assert!(response.stream_url.starts_with("http://127.0.0.1:"));
        assert!(response.duration >= 1.5 && response.duration <= 2.5);
    }

    #[tokio::test]
    async fn test_save_clip_logic_with_valid_video() {
        let (controller, temp_dir) = create_test_controller();

        let video_path = temp_dir.path().join("test_video.mp4");
        create_test_video(&video_path, 10, "red").await;
        let canonical = std::fs::canonicalize(&video_path).unwrap();

        {
            let mut ctrl = controller.lock().await;
            ctrl.current_video = Some(canonical.clone());
        }

        let result = save_clip_logic(controller.clone(), 5.0, 10.0).await;
        assert!(result.is_ok(), "save_clip_logic failed: {:?}", result.err());

        let clip = result.unwrap();
        assert!(clip.success);
        assert!(!clip.path.is_empty());
        assert!(std::path::Path::new(&clip.path).is_file());

        // Verify permit was released and clip was persisted in SQLite
        let mut ctrl = controller.lock().await;
        assert!(!ctrl.is_clipping());
        assert_eq!(ctrl.clip_semaphore.available_permits(), 1);
        assert_eq!(ctrl.clip_count, 1);

        let stored = ctrl.get_clips().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].clip_path, clip.path);
    }

    #[tokio::test]
    async fn test_save_clip_does_not_reuse_externally_deleted_history_path() {
        let (controller, temp_dir) = create_test_controller();
        let video_path = temp_dir.path().join("game.mp4");
        create_test_video(&video_path, 10, "red").await;
        {
            let mut ctrl = controller.lock().await;
            ctrl.current_video = Some(std::fs::canonicalize(video_path).unwrap());
        }

        let first = save_clip_logic(controller.clone(), 2.0, 10.0)
            .await
            .unwrap();
        let old_id = get_clips_logic(controller.clone()).await.unwrap()[0].id;
        std::fs::remove_file(&first.path).unwrap();

        // Save before a history refresh can prune the externally deleted file.
        let second = save_clip_logic(controller.clone(), 7.0, 10.0)
            .await
            .unwrap();
        assert_ne!(first.path, second.path);
        assert!(std::path::Path::new(&second.path).is_file());

        // Even a stale delete action from the old UI row must leave the new
        // highlight intact.
        delete_clip_logic(controller.clone(), old_id).await.unwrap();
        assert!(std::path::Path::new(&second.path).is_file());
        let clips = get_clips_logic(controller).await.unwrap();
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].clip_path, second.path);
    }
}
