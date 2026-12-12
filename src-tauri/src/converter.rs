use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::Duration;

use crate::error::{ffmpeg_not_found_error, AppError, AppResult};

/// Containers that may support direct HTML5 playback, depending on their codecs.
const WEB_FORMATS: &[&str] = &["mp4", "webm", "ogg", "ogv", "m4v"];

/// Maximum number of stderr bytes retained from FFmpeg for error reporting.
const MAX_STDERR_CAPTURE_BYTES: usize = 64 * 1024;

/// Deterministic 64-bit FNV-1a hash (stable across Rust versions and runs).
fn fnv1a_64(bytes: &[u8]) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn path_bytes_for_hash(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().as_bytes().to_vec()
    }
}

/// RAII guard that removes a temporary conversion output file unless disarmed
/// after atomic rename into place.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("TempFileGuard still armed")
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref path) = self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Generate a unique temporary path in `output_dir` that does NOT end in
/// `.converted.mp4`, so partial writes can never poison the cache or race
/// with `cleanup.rs`.
fn unique_temp_output_path(output_path: &Path) -> AppResult<PathBuf> {
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let parent = output_path
        .parent()
        .ok_or_else(|| AppError::Clip("Output path has no parent directory".to_string()))?;
    let file_name = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| AppError::Clip("Invalid output filename".to_string()))?;
    Ok(parent.join(format!(".{}.{}.{}.converting.tmp", file_name, pid, seq)))
}

/// Parsed primary stream info returned by `ffprobe` for playback and stream-copy eligibility.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamProbe {
    video_codec: Option<String>,
    video_pix_fmt: Option<String>,
    audio_codec: Option<String>,
}

impl StreamProbe {
    fn is_direct_playback_compatible(&self, extension: &str) -> bool {
        let video = (self.video_codec.as_deref(), self.video_pix_fmt.as_deref());
        match extension {
            "mp4" | "m4v" => self.is_web_stream_copy_compatible(),
            "webm" => {
                let video_ok = matches!(
                    video,
                    (Some("vp8"), Some("yuv420p"))
                        | (Some("vp9" | "av1"), Some("yuv420p" | "yuv420p10le"))
                );
                video_ok && matches!(self.audio_codec.as_deref(), None | Some("vorbis" | "opus"))
            }
            "ogg" | "ogv" => {
                matches!(video, (Some("theora"), Some("yuv420p")))
                    && matches!(self.audio_codec.as_deref(), None | Some("vorbis" | "opus"))
            }
            _ => false,
        }
    }

    /// Returns true only when the primary video stream is 8-bit 4:2:0 H.264
    /// and the optional primary audio stream is AAC or MP3. FFprobe reports
    /// full-range 4:2:0 as `yuvj420p`; it uses the same supported H.264 profile.
    fn is_web_stream_copy_compatible(&self) -> bool {
        let video_ok = matches!(
            (self.video_codec.as_deref(), self.video_pix_fmt.as_deref()),
            (Some("h264"), Some("yuv420p" | "yuvj420p"))
        );
        let audio_ok = match self.audio_codec.as_deref() {
            None => true,
            Some("aac") | Some("mp3") => true,
            Some(_) => false,
        };
        video_ok && audio_ok
    }

    fn parse_ffprobe_output(output: &str) -> Self {
        let mut video_codec: Option<String> = None;
        let mut video_pix_fmt: Option<String> = None;
        let mut audio_codec: Option<String> = None;

        let mut in_stream = false;
        let mut cur_type: Option<String> = None;
        let mut cur_codec: Option<String> = None;
        let mut cur_pix_fmt: Option<String> = None;

        for raw_line in output.lines() {
            let line = raw_line.trim();
            if line == "[STREAM]" {
                in_stream = true;
                cur_type = None;
                cur_codec = None;
                cur_pix_fmt = None;
                continue;
            }
            if line == "[/STREAM]" {
                if in_stream {
                    match cur_type.as_deref() {
                        Some("video") if video_codec.is_none() => {
                            video_codec = cur_codec.take();
                            video_pix_fmt = cur_pix_fmt.take();
                        }
                        Some("audio") if audio_codec.is_none() => {
                            audio_codec = cur_codec.take();
                        }
                        _ => {}
                    }
                }
                in_stream = false;
                continue;
            }
            if !in_stream {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let val = v.trim().to_ascii_lowercase();
                match k.trim() {
                    "codec_type" => cur_type = Some(val),
                    "codec_name" => cur_codec = Some(val),
                    "pix_fmt" => cur_pix_fmt = Some(val),
                    _ => {}
                }
            }
        }

        Self {
            video_codec,
            video_pix_fmt,
            audio_codec,
        }
    }
}

/// Conversion progress update
#[derive(Debug, Clone)]
pub enum ConversionStatus {
    /// Conversion started, total duration in seconds
    Started { duration: f64 },
    /// Progress update, percentage 0-100
    Progress(f64),
    /// Conversion completed successfully
    Completed { output_path: PathBuf },
    /// Conversion failed
    Failed(String),
    /// Stream copy failed, falling back to transcode (slower)
    FallbackToTranscode,
}

/// Video converter that transforms non-web formats into MP4
pub struct Converter;

impl Converter {
    /// Check whether a container may support direct playback. This does not
    /// inspect its codecs; use `can_play_directly` before skipping conversion.
    pub fn is_web_compatible(path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| WEB_FORMATS.contains(&ext.to_ascii_lowercase().as_str()))
            .unwrap_or(false)
    }

    /// Check the container and primary video/audio streams before direct playback.
    /// A familiar extension alone does not guarantee that the webview can decode
    /// its contents (for example, MPEG-4 Part 2 video in an MP4 container).
    pub async fn can_play_directly(path: &Path) -> AppResult<bool> {
        if !Self::is_web_compatible(path) {
            return Ok(false);
        }
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        Ok(Self::probe_streams(path)
            .await?
            .is_direct_playback_compatible(&extension))
    }

    /// Convert a video file to MP4 format.
    ///
    /// Probes stream compatibility first: uses fast lossless stream copy only
    /// for web-compatible H.264 `yuv420p` video + AAC/MP3 audio; otherwise
    /// transcodes to H.264 `yuv420p` + AAC with `+faststart`. Writes to a
    /// unique temporary file and atomically renames into place on success.
    pub async fn convert_to_mp4(
        input_path: &Path,
        output_dir: &Path,
        progress_tx: mpsc::Sender<ConversionStatus>,
    ) -> AppResult<PathBuf> {
        let output_path = Self::get_output_path(input_path, output_dir)?;

        // Verify the input file exists and is readable before any work.
        let in_meta = tokio::fs::metadata(input_path).await.map_err(|e| {
            AppError::Clip(format!(
                "Cannot access input video '{}': {}",
                input_path.display(),
                e
            ))
        })?;
        if !in_meta.is_file() {
            return Err(AppError::Clip(format!(
                "Input path is not a regular file: {}",
                input_path.display()
            )));
        }

        // Cache: if a valid converted file already exists and is at least as
        // new as the input, refresh its mtime (so cleanup.rs won't evict a
        // recently opened cached video) and reuse it immediately.
        if Self::is_valid_cached_output(&output_path, input_path) {
            Self::refresh_mtime(&output_path);
            let _ = progress_tx
                .send(ConversionStatus::Completed {
                    output_path: output_path.clone(),
                })
                .await;
            return Ok(output_path);
        }

        // Probe input duration for progress calculation. Non-web containers
        // (e.g. .ts/.mkv) frequently lack a format duration ("N/A"), so treat
        // non-fatal probe failures as 0.0 (indeterminate progress) rather than
        // aborting conversion.
        let duration = match Self::get_duration(input_path).await {
            Ok(d) if d.is_finite() && d > 0.0 => d,
            Ok(_) => 0.0,
            Err(AppError::Ffmpeg(msg)) if msg.contains("FFmpeg not found") => {
                let err = AppError::Ffmpeg(msg);
                let _ = progress_tx
                    .send(ConversionStatus::Failed(err.to_string()))
                    .await;
                return Err(err);
            }
            Err(_) => 0.0,
        };

        let _ = progress_tx
            .send(ConversionStatus::Started { duration })
            .await;

        // Only attempt lossless stream-copy when streams are actually playable
        // in HTML5 <video> (H.264 yuv420p + AAC/MP3).
        let can_stream_copy = match Self::probe_streams(input_path).await {
            Ok(probe) => probe.is_web_stream_copy_compatible(),
            Err(_) => false,
        };

        if can_stream_copy {
            match Self::convert_with_stream_copy(input_path, &output_path, duration, &progress_tx)
                .await
            {
                Ok(()) => {
                    let _ = progress_tx
                        .send(ConversionStatus::Completed {
                            output_path: output_path.clone(),
                        })
                        .await;
                    return Ok(output_path);
                }
                Err(AppError::Ffmpeg(msg)) if msg.contains("FFmpeg not found") => {
                    let err = AppError::Ffmpeg(msg);
                    let _ = progress_tx
                        .send(ConversionStatus::Failed(err.to_string()))
                        .await;
                    return Err(err);
                }
                Err(e) => {
                    eprintln!(
                        "[converter] Stream copy failed ({}), falling back to transcode",
                        e
                    );
                    let _ = progress_tx
                        .send(ConversionStatus::FallbackToTranscode)
                        .await;
                }
            }
        } else {
            let _ = progress_tx
                .send(ConversionStatus::FallbackToTranscode)
                .await;
        }

        // Transcode (slower but universally web-compatible). On failure emit a
        // Failed status so the frontend conversion overlay clears instead of hanging.
        if let Err(e) =
            Self::convert_with_transcode(input_path, &output_path, duration, &progress_tx).await
        {
            let _ = progress_tx
                .send(ConversionStatus::Failed(e.to_string()))
                .await;
            return Err(e);
        }

        let _ = progress_tx
            .send(ConversionStatus::Completed {
                output_path: output_path.clone(),
            })
            .await;

        Ok(output_path)
    }

    /// Best-effort touch of `mtime` on a cache hit so `cleanup.rs` treats
    /// recently opened videos as fresh.
    fn refresh_mtime(path: &Path) {
        let res = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|f| f.set_modified(SystemTime::now()));
        if let Err(e) = res {
            eprintln!(
                "[converter] Failed to refresh mtime for {}: {}",
                path.display(),
                e
            );
        }
    }

    /// Returns true if `output_path` is a usable cached conversion: it exists,
    /// is a non-empty regular file, and was modified at or after the input's mtime.
    fn is_valid_cached_output(output_path: &Path, input_path: &Path) -> bool {
        let (Ok(out_meta), Ok(in_meta)) = (
            std::fs::metadata(output_path),
            std::fs::metadata(input_path),
        ) else {
            return false;
        };
        if !out_meta.is_file() || out_meta.len() == 0 {
            return false;
        }
        match (out_meta.modified(), in_meta.modified()) {
            (Ok(out_m), Ok(in_m)) => out_m >= in_m,
            _ => false,
        }
    }

    /// Compute the deterministic, collision-resistant cache output path:
    /// `{stem}_{fnv1a_64_hex}.converted.mp4`.
    fn get_output_path(input_path: &Path, output_dir: &Path) -> AppResult<PathBuf> {
        let stem = input_path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| AppError::Clip("Invalid input filename".to_string()))?;

        let canonical =
            std::fs::canonicalize(input_path).unwrap_or_else(|_| input_path.to_path_buf());
        let hash = fnv1a_64(&path_bytes_for_hash(&canonical));
        let output_filename = format!("{}_{:016x}.converted.mp4", stem, hash);
        Ok(output_dir.join(output_filename))
    }

    /// Probe primary video/audio codecs and pixel format via `ffprobe`.
    async fn probe_streams(input_path: &Path) -> AppResult<StreamProbe> {
        let input_str = input_path
            .to_str()
            .ok_or_else(|| AppError::Clip("Invalid input path".to_string()))?;

        let mut cmd = Command::new(crate::util::resolve_binary("ffprobe"));
        cmd.args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,pix_fmt",
            "-of",
            "default=noprint_wrappers=0",
            "-i",
            input_str,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

        let output = cmd.output().await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ffmpeg_not_found_error("probing video streams")
            } else {
                AppError::Clip(format!("Failed to run ffprobe: {}", e))
            }
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(AppError::Clip(format!(
                "ffprobe stream probe failed: {}",
                stderr.trim()
            )));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(StreamProbe::parse_ffprobe_output(&stdout))
    }

    /// Get video duration in seconds using ffprobe
    pub async fn get_duration(input_path: &Path) -> AppResult<f64> {
        let input_str = input_path
            .to_str()
            .ok_or_else(|| AppError::Clip("Invalid input path".to_string()))?;

        let mut cmd = Command::new(crate::util::resolve_binary("ffprobe"));
        cmd.args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            "-i",
            input_str,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        // Prevent console window from appearing on Windows
        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

        let output = cmd.output().await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ffmpeg_not_found_error("getting video duration")
            } else {
                AppError::Clip(format!("Failed to run ffprobe: {}", e))
            }
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(AppError::Clip(if detail.is_empty() {
                "ffprobe failed".to_string()
            } else {
                format!("ffprobe failed: {}", detail)
            }));
        }

        let duration_str = String::from_utf8_lossy(&output.stdout);
        let duration: f64 = duration_str
            .trim()
            .parse()
            .map_err(|_| AppError::Clip("Failed to parse duration".to_string()))?;

        if !duration.is_finite() || duration < 0.0 {
            return Err(AppError::Clip("Invalid video duration".to_string()));
        }

        Ok(duration)
    }

    /// Run FFmpeg writing into a unique temporary file, parsing real-time
    /// newline-delimited `-progress pipe:1` output while concurrently draining
    /// stderr into a bounded buffer, and atomically renaming into `output_path`
    /// only after FFmpeg exits 0.
    async fn run_ffmpeg(
        input_path: &Path,
        output_path: &Path,
        args: &[&str],
        duration: f64,
        progress_tx: &mpsc::Sender<ConversionStatus>,
        operation: &str,
    ) -> AppResult<()> {
        let input_str = input_path
            .to_str()
            .ok_or_else(|| AppError::Clip("Invalid input path".to_string()))?;

        let temp_path = unique_temp_output_path(output_path)?;
        let temp_str = temp_path
            .to_str()
            .ok_or_else(|| AppError::Clip("Invalid temporary output path".to_string()))?
            .to_string();

        // Guard automatically cleans up `temp_path` on error, timeout, or drop.
        let mut temp_guard = TempFileGuard::new(temp_path);

        let mut cmd_args = vec!["-nostdin", "-i", input_str];
        cmd_args.extend_from_slice(args);
        cmd_args.extend_from_slice(&[
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
            "-progress",
            "pipe:1",
            "-nostats",
            "-y",
            &temp_str,
        ]);

        let mut cmd = Command::new(crate::util::resolve_binary("ffmpeg"));
        cmd.args(&cmd_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Prevent console window from appearing on Windows
        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ffmpeg_not_found_error(operation)
            } else {
                AppError::Clip(format!("Failed to spawn ffmpeg: {}", e))
            }
        })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AppError::Clip("Failed to capture ffmpeg stdout".to_string()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| AppError::Clip("Failed to capture ffmpeg stderr".to_string()))?;

        // Drain stdout (-progress pipe:1) and stderr concurrently so neither
        // pipe buffer can deadlock FFmpeg.
        let (progress_res, stderr_bytes) = tokio::join!(
            Self::read_progress_stream(stdout, duration, progress_tx),
            Self::drain_bounded(stderr, MAX_STDERR_CAPTURE_BYTES),
        );

        let status = child
            .wait()
            .await
            .map_err(|e| AppError::Clip(format!("Failed to wait for ffmpeg: {}", e)))?;

        if !status.success() {
            let stderr_text = String::from_utf8_lossy(&stderr_bytes);
            let detail = stderr_text.trim();
            return Err(AppError::Clip(if detail.is_empty() {
                format!("ffmpeg {} failed", operation)
            } else {
                format!("ffmpeg {} failed: {}", operation, detail)
            }));
        }

        // Propagate any I/O failure encountered while reading progress stdout.
        progress_res?;

        // Atomically move the finalized MP4 into the cache path.
        if let Err(e) = tokio::fs::rename(temp_guard.path(), output_path).await {
            #[cfg(windows)]
            {
                let _ = tokio::fs::remove_file(output_path).await;
                tokio::fs::rename(temp_guard.path(), output_path)
                    .await
                    .map_err(|e2| {
                        AppError::Clip(format!(
                            "Failed to finalize converted file {}: {} (initial: {})",
                            output_path.display(),
                            e2,
                            e
                        ))
                    })?;
            }
            #[cfg(not(windows))]
            {
                return Err(AppError::Clip(format!(
                    "Failed to finalize converted file {}: {}",
                    output_path.display(),
                    e
                )));
            }
        }
        temp_guard.disarm();

        // Emit 100% progress ONLY after FFmpeg succeeded and output is finalized.
        let _ = progress_tx.send(ConversionStatus::Progress(100.0)).await;

        Ok(())
    }

    /// Convert using stream copy (fast, no re-encoding)
    async fn convert_with_stream_copy(
        input_path: &Path,
        output_path: &Path,
        duration: f64,
        progress_tx: &mpsc::Sender<ConversionStatus>,
    ) -> AppResult<()> {
        Self::run_ffmpeg(
            input_path,
            output_path,
            &[
                "-map", "0:v:0", "-map", "0:a:0?", "-sn", "-dn", "-c", "copy",
            ],
            duration,
            progress_tx,
            "stream copy",
        )
        .await
    }

    /// Convert using transcode, padding odd dimensions for H.264 4:2:0 output.
    async fn convert_with_transcode(
        input_path: &Path,
        output_path: &Path,
        duration: f64,
        progress_tx: &mpsc::Sender<ConversionStatus>,
    ) -> AppResult<()> {
        Self::run_ffmpeg(
            input_path,
            output_path,
            &[
                "-map",
                "0:v:0",
                "-map",
                "0:a:0?",
                "-sn",
                "-dn",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-vf",
                "pad=ceil(iw/2)*2:ceil(ih/2)*2",
                "-preset",
                "fast",
                "-crf",
                "23",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
            ],
            duration,
            progress_tx,
            "transcode",
        )
        .await
    }

    /// Drain an async reader completely until EOF, retaining at most `max_bytes`.
    async fn drain_bounded<R: tokio::io::AsyncRead + Unpin>(
        mut reader: R,
        max_bytes: usize,
    ) -> Vec<u8> {
        let mut captured = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if captured.len() < max_bytes {
                        let remaining = max_bytes - captured.len();
                        let take = n.min(remaining);
                        captured.extend_from_slice(&chunk[..take]);
                    }
                }
            }
        }
        captured
    }

    /// Parse newline-delimited `-progress pipe:1` output using lossy UTF-8 so
    /// arbitrary bytes in metadata never abort conversion.
    async fn read_progress_stream<R: tokio::io::AsyncRead + Unpin>(
        stdout: R,
        duration: f64,
        progress_tx: &mpsc::Sender<ConversionStatus>,
    ) -> AppResult<()> {
        let mut reader = BufReader::new(stdout);
        let mut line_buf = Vec::new();
        let mut last_progress_time = std::time::Instant::now()
            .checked_sub(Duration::from_millis(100))
            .unwrap_or_else(std::time::Instant::now);

        loop {
            line_buf.clear();
            let n = reader.read_until(b'\n', &mut line_buf).await?;
            if n == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&line_buf);
            if let Some(current_time) = Self::parse_progress_line(&line) {
                let progress = Self::compute_progress_percent(current_time, duration);
                // Throttle updates to max 10 per second
                if last_progress_time.elapsed() >= Duration::from_millis(100) {
                    let _ = progress_tx.send(ConversionStatus::Progress(progress)).await;
                    last_progress_time = std::time::Instant::now();
                }
            }
        }

        Ok(())
    }

    /// Parse a single `-progress pipe:1` key=value line into elapsed seconds.
    fn parse_progress_line(line: &str) -> Option<f64> {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("out_time_us=") {
            if let Ok(us) = val.trim().parse::<i64>() {
                return Some((us as f64 / 1_000_000.0).max(0.0));
            }
        } else if let Some(val) = trimmed.strip_prefix("out_time_ms=") {
            // Note: FFmpeg's `out_time_ms` in `-progress` is in microseconds.
            if let Ok(us) = val.trim().parse::<i64>() {
                return Some((us as f64 / 1_000_000.0).max(0.0));
            }
        } else if let Some(val) = trimmed.strip_prefix("out_time=") {
            if let Ok(secs) = Self::parse_ffmpeg_time(val) {
                return Some(secs.max(0.0));
            }
        }
        None
    }

    fn compute_progress_percent(current_time: f64, duration: f64) -> f64 {
        if duration.is_finite() && duration > 0.0 && current_time.is_finite() {
            (current_time / duration * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        }
    }

    /// Parse FFmpeg time format (`[-][HH:MM:]SS[.mmm]`).
    fn parse_ffmpeg_time(time_str: &str) -> AppResult<f64> {
        let trimmed = time_str.trim();
        if trimmed.is_empty() {
            return Err(AppError::Clip("Empty time string".to_string()));
        }

        let (negative, rest) = match trimmed.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, trimmed),
        };

        let parts: Vec<&str> = rest.split(':').collect();

        let total = match parts.len() {
            3 => {
                if parts[0].starts_with('-')
                    || parts[1].starts_with('-')
                    || parts[2].starts_with('-')
                {
                    return Err(AppError::Clip(
                        "Invalid negative time component".to_string(),
                    ));
                }
                let hours: f64 = parts[0]
                    .parse()
                    .map_err(|_| AppError::Clip("Invalid hours".to_string()))?;
                let minutes: f64 = parts[1]
                    .parse()
                    .map_err(|_| AppError::Clip("Invalid minutes".to_string()))?;
                let seconds: f64 = parts[2]
                    .parse()
                    .map_err(|_| AppError::Clip("Invalid seconds".to_string()))?;
                if !hours.is_finite() || !minutes.is_finite() || !seconds.is_finite() {
                    return Err(AppError::Clip("Non-finite time value".to_string()));
                }
                hours * 3600.0 + minutes * 60.0 + seconds
            }
            1 => {
                if parts[0].starts_with('-') {
                    return Err(AppError::Clip("Invalid seconds".to_string()));
                }
                let seconds: f64 = parts[0]
                    .parse()
                    .map_err(|_| AppError::Clip("Invalid seconds".to_string()))?;
                if !seconds.is_finite() {
                    return Err(AppError::Clip("Non-finite time value".to_string()));
                }
                seconds
            }
            _ => return Err(AppError::Clip("Invalid time format".to_string())),
        };

        Ok(if negative { -total } else { total })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn write_video_fixture(path: &Path, args: &[&str]) {
        let output = Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(args)
            .arg(path)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "Failed to create {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn test_mpeg4_mp4_requires_conversion() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let input = temp_dir.path().join("mpeg4.mp4");
        write_video_fixture(
            &input,
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x120:rate=10:duration=1",
                "-c:v",
                "mpeg4",
            ],
        )
        .await;

        assert!(Converter::is_web_compatible(&input));
        assert!(!Converter::can_play_directly(&input).await.unwrap());
        let (tx, _rx) = mpsc::channel(100);
        let output = Converter::convert_to_mp4(&input, temp_dir.path(), tx)
            .await
            .unwrap();
        assert!(Converter::can_play_directly(&output).await.unwrap());
        let probe = Converter::probe_streams(&output).await.unwrap();
        assert_eq!(probe.video_codec.as_deref(), Some("h264"));
        assert_eq!(probe.video_pix_fmt.as_deref(), Some("yuv420p"));
        assert!((0.9..=1.1).contains(&Converter::get_duration(&output).await.unwrap()));
    }

    #[tokio::test]
    async fn test_direct_playback_preserves_h264_and_webm_with_audio() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        for (extension, video_codec, audio_codec) in
            [("mp4", "libx264", "aac"), ("webm", "libvpx", "libopus")]
        {
            let input = temp_dir.path().join(format!("compatible.{}", extension));
            write_video_fixture(
                &input,
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=160x120:rate=10:duration=1",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=1",
                    "-c:v",
                    video_codec,
                    "-pix_fmt",
                    "yuv420p",
                    "-c:a",
                    audio_codec,
                ],
            )
            .await;
            assert!(
                Converter::can_play_directly(&input).await.unwrap(),
                "{} should retain direct playback",
                input.display()
            );
            if extension == "mp4" {
                let m4v = temp_dir.path().join("compatible.M4V");
                std::fs::copy(&input, &m4v).unwrap();
                assert!(Converter::can_play_directly(&m4v).await.unwrap());
            }
        }
    }

    #[test]
    fn test_direct_playback_rejects_incompatible_stream_combinations() {
        let mut probe = StreamProbe {
            video_codec: Some("vp9".to_string()),
            video_pix_fmt: Some("yuv420p10le".to_string()),
            audio_codec: Some("opus".to_string()),
        };
        assert!(probe.is_direct_playback_compatible("webm"));
        assert!(!probe.is_direct_playback_compatible("mp4"));
        probe.video_codec = Some("av1".to_string());
        assert!(probe.is_direct_playback_compatible("webm"));
        probe.video_pix_fmt = Some("yuv444p".to_string());
        assert!(!probe.is_direct_playback_compatible("webm"));
        probe.video_codec = Some("theora".to_string());
        probe.video_pix_fmt = Some("yuv420p".to_string());
        probe.audio_codec = Some("vorbis".to_string());
        assert!(probe.is_direct_playback_compatible("ogg"));
        assert!(probe.is_direct_playback_compatible("ogv"));
        probe.audio_codec = Some("ac3".to_string());
        assert!(!probe.is_direct_playback_compatible("ogg"));
        probe.video_codec = Some("h264".to_string());
        assert!(!probe.is_direct_playback_compatible("mp4"));
        probe.audio_codec = None;
        assert!(probe.is_direct_playback_compatible("mp4"));
        probe.video_codec = None;
        assert!(!probe.is_direct_playback_compatible("mp4"));
    }

    #[tokio::test]
    async fn test_convert_odd_dimensions_pads_to_even_size() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let input = temp_dir.path().join("odd-sized.avi");
        write_video_fixture(
            &input,
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=321x241:rate=10:duration=1",
                "-c:v",
                "mjpeg",
                "-pix_fmt",
                "yuvj444p",
            ],
        )
        .await;
        let (tx, _rx) = mpsc::channel(100);
        let output = Converter::convert_to_mp4(&input, temp_dir.path(), tx)
            .await
            .unwrap();
        assert!(Converter::can_play_directly(&output).await.unwrap());
        let probe = Command::new(crate::util::resolve_binary("ffprobe"))
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height",
                "-of",
                "csv=p=0",
            ])
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        assert_eq!(String::from_utf8_lossy(&probe.stdout).trim(), "322,242");
        assert!((0.9..=1.1).contains(&Converter::get_duration(&output).await.unwrap()));
    }

    #[test]
    fn test_is_web_compatible_mp4() {
        assert!(Converter::is_web_compatible(Path::new("video.mp4")));
        assert!(Converter::is_web_compatible(Path::new("/path/to/clip.MP4")));
        assert!(Converter::is_web_compatible(Path::new("test.Mp4")));
    }

    #[test]
    fn test_is_web_compatible_webm() {
        assert!(Converter::is_web_compatible(Path::new("video.webm")));
        assert!(Converter::is_web_compatible(Path::new("clip.WEBM")));
    }

    #[test]
    fn test_is_web_compatible_ogg() {
        assert!(Converter::is_web_compatible(Path::new("video.ogg")));
        assert!(Converter::is_web_compatible(Path::new("clip.ogv")));
    }

    #[test]
    fn test_is_web_compatible_m4v() {
        assert!(Converter::is_web_compatible(Path::new("video.m4v")));
    }

    #[test]
    fn test_is_web_compatible_non_web_formats() {
        assert!(!Converter::is_web_compatible(Path::new("video.mkv")));
        assert!(!Converter::is_web_compatible(Path::new("clip.avi")));
        assert!(!Converter::is_web_compatible(Path::new("test.mov")));
        assert!(!Converter::is_web_compatible(Path::new("file.ts")));
        assert!(!Converter::is_web_compatible(Path::new("video.wmv")));
        assert!(!Converter::is_web_compatible(Path::new("clip.flv")));
    }

    #[test]
    fn test_is_web_compatible_no_extension() {
        assert!(!Converter::is_web_compatible(Path::new("noextension")));
        assert!(!Converter::is_web_compatible(Path::new("")));
    }

    #[test]
    fn test_parse_ffmpeg_time_hhmmss() {
        let result = Converter::parse_ffmpeg_time("01:30:45.50").unwrap();
        assert!((result - (3600.0 + 1800.0 + 45.5)).abs() < 0.01);
    }

    #[test]
    fn test_parse_ffmpeg_time_hhmmss_zero() {
        let result = Converter::parse_ffmpeg_time("00:00:00.00").unwrap();
        assert!((result - 0.0).abs() < 0.01);
    }

    #[test]
    fn test_parse_ffmpeg_time_seconds_only() {
        let result = Converter::parse_ffmpeg_time("123.456").unwrap();
        assert!((result - 123.456).abs() < 0.001);
    }

    #[test]
    fn test_parse_ffmpeg_time_invalid_format() {
        assert!(Converter::parse_ffmpeg_time("01:30").is_err());
        assert!(Converter::parse_ffmpeg_time("invalid").is_err());
    }

    #[test]
    fn test_parse_ffmpeg_time_invalid_values() {
        assert!(Converter::parse_ffmpeg_time("abc:30:45.00").is_err());
        assert!(Converter::parse_ffmpeg_time("01:abc:45.00").is_err());
        assert!(Converter::parse_ffmpeg_time("01:30:abc").is_err());
        assert!(Converter::parse_ffmpeg_time("NaN").is_err());
        assert!(Converter::parse_ffmpeg_time("inf").is_err());
    }

    #[test]
    fn test_get_output_path_normal() {
        let input = Path::new("/videos/my_video.mkv");
        let output_dir = Path::new("/output");

        let result = Converter::get_output_path(input, output_dir).unwrap();
        assert_eq!(result.parent(), Some(output_dir));
        let name = result.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("my_video_"), "got {}", name);
        assert!(name.ends_with(".converted.mp4"), "got {}", name);
        // Deterministic across repeated calls
        assert_eq!(
            result,
            Converter::get_output_path(input, output_dir).unwrap()
        );
    }

    #[test]
    fn test_get_output_path_complex_name() {
        let input = Path::new("/home/user/Videos/2024-game-highlights.avi");
        let output_dir = Path::new("/tmp/clips");

        let result = Converter::get_output_path(input, output_dir).unwrap();
        assert_eq!(result.parent(), Some(output_dir));
        let name = result.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("2024-game-highlights_"), "got {}", name);
        assert!(name.ends_with(".converted.mp4"), "got {}", name);
    }

    #[test]
    fn test_get_output_path_avoids_cache_collisions() {
        let output_dir = Path::new("/cache");
        let dir_a = Converter::get_output_path(Path::new("/dirA/game.mkv"), output_dir).unwrap();
        let dir_b = Converter::get_output_path(Path::new("/dirB/game.mkv"), output_dir).unwrap();
        let diff_ext = Converter::get_output_path(Path::new("/dirA/game.avi"), output_dir).unwrap();

        assert_ne!(
            dir_a, dir_b,
            "same filename in different dirs must not collide"
        );
        assert_ne!(
            dir_a, diff_ext,
            "same stem with different extension must not collide"
        );

        // Verify 16 hex chars between stem_ and .converted.mp4
        let name = dir_a.file_name().unwrap().to_str().unwrap();
        let hex_part = name
            .strip_prefix("game_")
            .unwrap()
            .strip_suffix(".converted.mp4")
            .unwrap();
        assert_eq!(hex_part.len(), 16);
        assert!(hex_part.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_get_output_path_invalid_input() {
        let input = Path::new("");
        let output_dir = Path::new("/output");

        let result = Converter::get_output_path(input, output_dir);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_ffmpeg_time_edge_cases() {
        assert_eq!(Converter::parse_ffmpeg_time("123").unwrap(), 123.0);
        assert_eq!(Converter::parse_ffmpeg_time("0").unwrap(), 0.0);
        assert_eq!(
            Converter::parse_ffmpeg_time("01:02:03.456").unwrap(),
            3723.456
        );
        let result = Converter::parse_ffmpeg_time("99:59:59.999").unwrap();
        assert!((result - 359999.999).abs() < 0.001);
    }

    #[test]
    fn test_parse_ffmpeg_time_invalid_parts() {
        assert!(Converter::parse_ffmpeg_time("01:02:03:04").is_err());
        assert!(Converter::parse_ffmpeg_time("").is_err());
        assert!(Converter::parse_ffmpeg_time("::").is_err());
    }

    #[test]
    fn test_parse_ffmpeg_time_negative_values() {
        // Leading negative sign negates the entire timestamp (e.g. -00:01:00.00 == -60.0)
        let result = Converter::parse_ffmpeg_time("-00:01:00.00").unwrap();
        assert!((result - (-60.0)).abs() < 0.001, "got {}", result);

        let result = Converter::parse_ffmpeg_time("-01:02:03.456").unwrap();
        assert!((result - (-3723.456)).abs() < 0.001, "got {}", result);

        // Negative seconds-only timestamp
        let result = Converter::parse_ffmpeg_time("-5.25").unwrap();
        assert!((result - (-5.25)).abs() < 0.001);

        // Negative inner components are rejected as malformed
        assert!(Converter::parse_ffmpeg_time("01:-2:03.456").is_err());
        assert!(Converter::parse_ffmpeg_time("01:02:-3.456").is_err());
    }

    #[test]
    fn test_parse_progress_line_and_clamping() {
        assert_eq!(
            Converter::parse_progress_line("out_time_us=2500000\n"),
            Some(2.5)
        );
        assert_eq!(
            Converter::parse_progress_line("out_time_us=-500000\n"),
            Some(0.0)
        );
        assert_eq!(
            Converter::parse_progress_line("out_time_ms=1500000\n"),
            Some(1.5)
        );
        assert_eq!(
            Converter::parse_progress_line("out_time=00:00:03.500000\n"),
            Some(3.5)
        );
        assert_eq!(
            Converter::parse_progress_line("out_time=-00:01:00.00\n"),
            Some(0.0)
        );
        assert_eq!(Converter::parse_progress_line("out_time=N/A\n"), None);
        assert_eq!(Converter::parse_progress_line("progress=continue\n"), None);

        assert_eq!(Converter::compute_progress_percent(-5.0, 10.0), 0.0);
        assert_eq!(Converter::compute_progress_percent(5.0, 10.0), 50.0);
        assert_eq!(Converter::compute_progress_percent(15.0, 10.0), 100.0);
        assert_eq!(Converter::compute_progress_percent(5.0, 0.0), 0.0);
        assert_eq!(Converter::compute_progress_percent(f64::NAN, 10.0), 0.0);
    }

    #[test]
    fn test_stream_probe_compatibility() {
        let compatible = StreamProbe::parse_ffprobe_output(
            "[STREAM]\ncodec_name=h264\ncodec_type=video\npix_fmt=yuv420p\n[/STREAM]\n\
             [STREAM]\ncodec_name=aac\ncodec_type=audio\n[/STREAM]\n",
        );
        assert!(compatible.is_web_stream_copy_compatible());

        let video_only = StreamProbe::parse_ffprobe_output(
            "[STREAM]\ncodec_name=h264\ncodec_type=video\npix_fmt=yuv420p\n[/STREAM]\n",
        );
        assert!(video_only.is_web_stream_copy_compatible());

        let full_range = StreamProbe::parse_ffprobe_output(
            "[STREAM]\ncodec_name=h264\ncodec_type=video\npix_fmt=yuvj420p\n[/STREAM]\n",
        );
        assert!(full_range.is_web_stream_copy_compatible());
        assert!(full_range.is_direct_playback_compatible("mp4"));

        let hevc = StreamProbe::parse_ffprobe_output(
            "[STREAM]\ncodec_name=hevc\ncodec_type=video\npix_fmt=yuv420p\n[/STREAM]\n",
        );
        assert!(!hevc.is_web_stream_copy_compatible());

        let h264_10bit = StreamProbe::parse_ffprobe_output(
            "[STREAM]\ncodec_name=h264\ncodec_type=video\npix_fmt=yuv420p10le\n[/STREAM]\n",
        );
        assert!(!h264_10bit.is_web_stream_copy_compatible());

        let ac3_audio = StreamProbe::parse_ffprobe_output(
            "[STREAM]\ncodec_name=h264\ncodec_type=video\npix_fmt=yuv420p\n[/STREAM]\n\
             [STREAM]\ncodec_name=ac3\ncodec_type=audio\n[/STREAM]\n",
        );
        assert!(!ac3_audio.is_web_stream_copy_compatible());
    }

    #[test]
    fn test_temp_file_guard_cleans_up_on_drop_and_preserves_when_disarmed() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path_a = temp_dir.path().join(".a.converting.tmp");
        std::fs::write(&path_a, b"partial").unwrap();
        {
            let _guard = TempFileGuard::new(path_a.clone());
        }
        assert!(
            !path_a.exists(),
            "armed guard must remove temp file on drop"
        );

        let path_b = temp_dir.path().join(".b.converting.tmp");
        std::fs::write(&path_b, b"final").unwrap();
        {
            let mut guard = TempFileGuard::new(path_b.clone());
            guard.disarm();
        }
        assert!(path_b.exists(), "disarmed guard must not remove file");
    }

    #[test]
    fn test_parse_ffmpeg_time_overflow_values() {
        let result = Converter::parse_ffmpeg_time("01:99:03.456");
        assert!(result.is_ok());
        let expected = 3600.0 + 99.0 * 60.0 + 3.456;
        assert!((result.unwrap() - expected).abs() < 0.001);
    }

    #[test]
    fn test_is_web_compatible_case_sensitivity() {
        assert!(Converter::is_web_compatible(Path::new("video.MP4")));
        assert!(Converter::is_web_compatible(Path::new("video.WEBM")));
        assert!(Converter::is_web_compatible(Path::new("video.OGG")));
        assert!(Converter::is_web_compatible(Path::new("video.M4V")));
    }

    #[test]
    fn test_is_web_compatible_with_path() {
        assert!(Converter::is_web_compatible(Path::new(
            "/home/user/videos/test.mp4"
        )));
        assert!(Converter::is_web_compatible(Path::new(
            "C:\\Users\\test\\video.webm"
        )));
        assert!(!Converter::is_web_compatible(Path::new(
            "/home/user/videos/test.mkv"
        )));
    }

    #[test]
    fn test_get_output_path_with_special_characters() {
        let input = Path::new("/videos/my video (2024).mkv");
        let output_dir = Path::new("/output");

        let result = Converter::get_output_path(input, output_dir).unwrap();
        assert_eq!(result.parent(), Some(output_dir));
        let name = result.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("my video (2024)_"));
        assert!(name.ends_with(".converted.mp4"));
    }

    #[test]
    fn test_get_output_path_unicode() {
        let input = Path::new("/videos/видео.mkv");
        let output_dir = Path::new("/output");

        let result = Converter::get_output_path(input, output_dir).unwrap();
        assert_eq!(result.parent(), Some(output_dir));
        let name = result.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("видео_"));
        assert!(name.ends_with(".converted.mp4"));
    }

    #[tokio::test]
    async fn test_get_duration_real_video() {
        use tempfile::TempDir;
        use tokio::process::Command;

        let temp_dir = TempDir::new().unwrap();
        let test_video = temp_dir.path().join("test_video.mp4");

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=320x240:d=5",
                "-c:v",
                "libx264",
                "-t",
                "5",
                test_video.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            eprintln!(
                "FFmpeg output: {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            panic!("Failed to create test video");
        }

        let duration = Converter::get_duration(&test_video).await.unwrap();
        assert!(
            (4.5..=5.5).contains(&duration),
            "Expected ~5 seconds, got {}",
            duration
        );
    }

    #[tokio::test]
    async fn test_convert_to_mp4_web_format() {
        use tempfile::TempDir;
        use tokio::process::Command;
        use tokio::sync::mpsc;

        let temp_dir = TempDir::new().unwrap();
        let input_video = temp_dir.path().join("input.mp4");
        let output_dir = temp_dir.path().join("output");
        std::fs::create_dir_all(&output_dir).unwrap();

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x240:d=2",
                "-c:v",
                "libx264",
                "-t",
                "2",
                input_video.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!("Failed to create test video");
        }

        let (tx, mut rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&input_video, &output_dir, tx).await;
        assert!(result.is_ok(), "Conversion failed: {:?}", result.err());

        let output_path = result.unwrap();
        assert!(output_path.exists(), "Output file should exist");
        assert!(output_path.to_str().unwrap().ends_with(".converted.mp4"));

        let mut received_started = false;
        let mut received_completed = false;

        while let Ok(status) = rx.try_recv() {
            match status {
                ConversionStatus::Started { .. } => received_started = true,
                ConversionStatus::Completed { .. } => received_completed = true,
                _ => {}
            }
        }

        assert!(received_started, "Should receive Started status");
        assert!(received_completed, "Should receive Completed status");
    }

    #[tokio::test]
    async fn test_convert_to_mp4_cache_hit_refreshes_mtime() {
        use tempfile::TempDir;
        use tokio::process::Command;
        use tokio::sync::mpsc;

        let temp_dir = TempDir::new().unwrap();
        let input_video = temp_dir.path().join("cached.mkv");
        let output_dir = temp_dir.path().join("cache");
        std::fs::create_dir_all(&output_dir).unwrap();

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x120:d=1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                input_video.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();
        assert!(output.status.success());

        // First conversion creates the cached file
        let (tx1, _rx1) = mpsc::channel(100);
        let cached_path = Converter::convert_to_mp4(&input_video, &output_dir, tx1)
            .await
            .unwrap();

        // Backdate both input (10 days ago) and cached output (8 days ago) so it
        // is still a valid cache hit (out_m >= in_m) but older than 7 days.
        let ten_days_ago = SystemTime::now() - Duration::from_secs(10 * 24 * 60 * 60);
        let eight_days_ago = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&input_video)
            .unwrap()
            .set_modified(ten_days_ago)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&cached_path)
            .unwrap()
            .set_modified(eight_days_ago)
            .unwrap();

        // Re-opening hits the cache and must refresh cached_path's mtime
        let (tx2, mut rx2) = mpsc::channel(100);
        let hit_path = Converter::convert_to_mp4(&input_video, &output_dir, tx2)
            .await
            .unwrap();
        assert_eq!(hit_path, cached_path);

        let refreshed_mtime = std::fs::metadata(&cached_path).unwrap().modified().unwrap();
        assert!(
            refreshed_mtime > eight_days_ago + Duration::from_secs(60),
            "cache hit should refresh cached file mtime"
        );

        // Cache hit must emit Completed without Started
        let mut saw_started = false;
        let mut saw_completed = false;
        while let Ok(s) = rx2.try_recv() {
            match s {
                ConversionStatus::Started { .. } => saw_started = true,
                ConversionStatus::Completed { .. } => saw_completed = true,
                _ => {}
            }
        }
        assert!(!saw_started);
        assert!(saw_completed);
    }

    #[tokio::test]
    async fn test_convert_to_mp4_non_web_format() {
        use tempfile::TempDir;
        use tokio::process::Command;
        use tokio::sync::mpsc;

        let temp_dir = TempDir::new().unwrap();
        let input_video = temp_dir.path().join("input.mkv");
        let output_dir = temp_dir.path().join("output");
        std::fs::create_dir_all(&output_dir).unwrap();

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=320x240:d=2",
                "-c:v",
                "libx264",
                "-t",
                "2",
                input_video.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!("Failed to create test video");
        }

        let (tx, _rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&input_video, &output_dir, tx).await;
        assert!(result.is_ok(), "Conversion failed: {:?}", result.err());

        let output_path = result.unwrap();
        assert!(output_path.exists(), "Output file should exist");

        let output = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=format_name",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
                "-i",
                output_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        let format = String::from_utf8_lossy(&output.stdout);
        assert!(
            format.contains("mp4"),
            "Output should be MP4 format, got: {}",
            format
        );
    }

    #[tokio::test]
    async fn test_get_duration_invalid_file() {
        let non_existent = Path::new("/nonexistent/video.mp4");
        let result = Converter::get_duration(non_existent).await;
        assert!(result.is_err(), "Should fail for non-existent file");
    }

    #[tokio::test]
    async fn test_get_duration_corrupted_file() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let corrupted_file = temp_dir.path().join("corrupted.mp4");
        std::fs::write(&corrupted_file, b"This is not a valid video file").unwrap();

        let result = Converter::get_duration(&corrupted_file).await;
        assert!(result.is_err(), "Should fail for corrupted file");
    }

    #[tokio::test]
    async fn test_get_duration_empty_file() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let empty_file = temp_dir.path().join("empty.mp4");
        std::fs::write(&empty_file, b"").unwrap();

        let result = Converter::get_duration(&empty_file).await;
        assert!(result.is_err(), "Should fail for empty file");
    }

    #[tokio::test]
    async fn test_convert_to_mp4_with_transcode_fallback() {
        use tempfile::TempDir;
        use tokio::process::Command;
        use tokio::sync::mpsc;

        let temp_dir = TempDir::new().unwrap();
        let input_video = temp_dir.path().join("input_vp9.webm");
        let output_dir = temp_dir.path().join("output");
        std::fs::create_dir_all(&output_dir).unwrap();

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=320x240:d=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-c:v",
                "libvpx-vp9",
                "-c:a",
                "libopus",
                "-t",
                "2",
                input_video.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            eprintln!(
                "FFmpeg output: {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            panic!("Failed to create test video with VP9 codec");
        }

        let (tx, mut rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&input_video, &output_dir, tx).await;
        assert!(
            result.is_ok(),
            "Conversion should succeed: {:?}",
            result.err()
        );

        let output_path = result.unwrap();
        assert!(output_path.exists(), "Output file should exist");

        // Verify the transcoded output is web-compatible H.264 yuv420p + AAC
        let probe = Converter::probe_streams(&output_path).await.unwrap();
        assert!(
            probe.is_web_stream_copy_compatible(),
            "Transcoded output should be H.264 yuv420p + AAC, got {:?}",
            probe
        );

        let mut statuses = vec![];
        while let Ok(status) = rx.try_recv() {
            statuses.push(format!("{:?}", status));
        }

        assert!(
            statuses.iter().any(|s| s.contains("FallbackToTranscode")),
            "VP9+Opus should trigger transcode fallback, got {:?}",
            statuses
        );
        assert!(
            statuses.iter().any(|s| s.contains("Completed")),
            "Should receive Completed status"
        );
    }

    #[tokio::test]
    async fn test_convert_to_mp4_nonexistent_input() {
        use tempfile::TempDir;
        use tokio::sync::mpsc;

        let temp_dir = TempDir::new().unwrap();
        let nonexistent_video = temp_dir.path().join("nonexistent.mp4");
        let output_dir = temp_dir.path().join("output");
        std::fs::create_dir_all(&output_dir).unwrap();

        let (tx, _rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&nonexistent_video, &output_dir, tx).await;
        assert!(result.is_err(), "Should fail for non-existent input file");
    }

    #[tokio::test]
    async fn test_convert_to_mp4_with_progress_updates() {
        use tempfile::TempDir;
        use tokio::process::Command;
        use tokio::sync::mpsc;

        let temp_dir = TempDir::new().unwrap();
        let input_video = temp_dir.path().join("long_video.mp4");
        let output_dir = temp_dir.path().join("output");
        std::fs::create_dir_all(&output_dir).unwrap();

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=640x480:d=10",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-t",
                "10",
                input_video.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!("Failed to create test video");
        }

        let (tx, mut rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&input_video, &output_dir, tx).await;
        assert!(
            result.is_ok(),
            "Conversion should succeed: {:?}",
            result.err()
        );

        let mut progress_updates = vec![];
        while let Ok(status) = rx.try_recv() {
            if let ConversionStatus::Progress(percent) = status {
                progress_updates.push(percent);
            }
        }

        assert!(
            !progress_updates.is_empty(),
            "Should receive progress updates"
        );
        assert!(
            progress_updates
                .last()
                .map(|&p| (p - 100.0).abs() < 0.1)
                .unwrap_or(false),
            "Last progress should be 100%"
        );
    }

    #[tokio::test]
    async fn test_convert_to_mp4_with_corrupted_video_leaves_no_poisoned_cache() {
        use std::fs;
        use tempfile::tempdir;

        let temp_dir = tempdir().unwrap();
        let input_path = temp_dir.path().join("corrupted.mkv");
        let output_dir = temp_dir.path().join("cache");
        fs::create_dir_all(&output_dir).unwrap();

        fs::write(&input_path, b"This is not a valid video file").unwrap();

        let (tx, mut rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&input_path, &output_dir, tx).await;
        assert!(result.is_err());

        // Cache directory must contain neither a .converted.mp4 nor leftover temp files
        let entries: Vec<_> = fs::read_dir(&output_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            entries.is_empty(),
            "Failed conversion must leave cache directory clean, found: {:?}",
            entries
        );

        // Must NOT emit Progress(100.0) on failure
        while let Ok(status) = rx.try_recv() {
            if let ConversionStatus::Progress(p) = status {
                assert!(p < 100.0, "Must not emit 100% progress on failure");
            }
        }
    }

    #[tokio::test]
    async fn test_convert_with_invalid_output_directory() {
        use tempfile::tempdir;
        use tokio::process::Command;

        let temp_dir = tempdir().unwrap();
        let input_path = temp_dir.path().join("input.mp4");
        let output_dir = temp_dir.path().join("nonexistent").join("nested");

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=320x240:rate=1",
                "-c:v",
                "libx264",
                input_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!(
                "Failed to create test video: {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let (tx, _rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&input_path, &output_dir, tx).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_convert_to_mp4_with_existing_output_directory() {
        use tempfile::TempDir;
        use tokio::process::Command;

        let temp_dir = TempDir::new().unwrap();
        let input_path = temp_dir.path().join("input.mp4");
        let output_dir = temp_dir.path().join("output_subdir");
        std::fs::create_dir_all(&output_dir).unwrap();

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=320x240:d=2",
                "-c:v",
                "libx264",
                input_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!("Failed to create test video");
        }

        let (tx, _rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&input_path, &output_dir, tx).await;
        assert!(
            result.is_ok(),
            "Conversion should succeed: {:?}",
            result.err()
        );

        let output_path = result.unwrap();
        assert!(output_path.exists(), "Output file should exist");
        assert!(
            output_path.starts_with(&output_dir),
            "Output should be in the specified directory"
        );
    }

    #[tokio::test]
    async fn test_get_duration_very_short_video() {
        use tempfile::TempDir;
        use tokio::process::Command;

        let temp_dir = TempDir::new().unwrap();
        let video_path = temp_dir.path().join("short_video.mp4");

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=320x240:d=0.1",
                "-c:v",
                "libx264",
                "-t",
                "0.1",
                video_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!("Failed to create test video");
        }

        let duration = Converter::get_duration(&video_path).await.unwrap();
        assert!(duration >= 0.0);
        assert!(duration < 1.0);
    }

    #[tokio::test]
    async fn test_get_duration_longer_video() {
        use tempfile::TempDir;
        use tokio::process::Command;

        let temp_dir = TempDir::new().unwrap();
        let video_path = temp_dir.path().join("longer_video.mp4");

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x240:d=30",
                "-c:v",
                "libx264",
                "-t",
                "30",
                video_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!("Failed to create test video");
        }

        let duration = Converter::get_duration(&video_path).await.unwrap();
        assert!((29.0..=31.0).contains(&duration));
    }

    #[tokio::test]
    async fn test_convert_to_mp4_with_audio() {
        use tempfile::TempDir;
        use tokio::process::Command;

        let temp_dir = TempDir::new().unwrap();
        let input_path = temp_dir.path().join("input_with_audio.mp4");
        let output_dir = temp_dir.path().join("output");
        std::fs::create_dir_all(&output_dir).unwrap();

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=320x240:d=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-c:v",
                "libx264",
                "-c:a",
                "aac",
                input_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!("Failed to create test video with audio");
        }

        let (tx, _rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&input_path, &output_dir, tx).await;
        assert!(
            result.is_ok(),
            "Conversion should succeed: {:?}",
            result.err()
        );

        let output_path = result.unwrap();
        assert!(output_path.exists(), "Output file should exist");
    }

    #[tokio::test]
    async fn test_convert_to_mp4_webm_format() {
        use tempfile::TempDir;
        use tokio::process::Command;

        let temp_dir = TempDir::new().unwrap();
        let input_path = temp_dir.path().join("input.webm");
        let output_dir = temp_dir.path().join("output");
        std::fs::create_dir_all(&output_dir).unwrap();

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=320x240:d=2",
                "-c:v",
                "libvpx-vp9",
                input_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!("Failed to create WebM test video");
        }

        assert!(Converter::can_play_directly(&input_path).await.unwrap());
        let (tx, _rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&input_path, &output_dir, tx).await;
        assert!(
            result.is_ok(),
            "Conversion should succeed: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn test_convert_to_mp4_ogg_format() {
        use tempfile::TempDir;
        use tokio::process::Command;

        let temp_dir = TempDir::new().unwrap();
        let input_path = temp_dir.path().join("input.ogg");
        let output_dir = temp_dir.path().join("output");
        std::fs::create_dir_all(&output_dir).unwrap();

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x240:d=2",
                "-c:v",
                "libtheora",
                "-q:v",
                "5",
                input_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            eprintln!("Skipping OGG test - codec not available");
            return;
        }

        assert!(Converter::can_play_directly(&input_path).await.unwrap());
        let (tx, _rx) = mpsc::channel(100);
        let result = Converter::convert_to_mp4(&input_path, &output_dir, tx).await;
        assert!(
            result.is_ok(),
            "Conversion should succeed: {:?}",
            result.err()
        );
    }
}
