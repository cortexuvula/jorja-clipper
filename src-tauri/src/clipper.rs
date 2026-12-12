use crate::error::{ffmpeg_not_found_error, AppError, AppResult};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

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

/// Distinguishes permanent spawn/IO failures (do not retry transcode) from
/// stream-copy muxing failures (eligible for transcode fallback).
enum ClipRunError {
    Permanent(AppError),
    Retryable(AppError),
}

impl ClipRunError {
    fn into_app_error(self) -> AppError {
        match self {
            Self::Permanent(e) | Self::Retryable(e) => e,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipResult {
    pub success: bool,
    pub path: String,
    pub start_time: f64,
    pub end_time: f64,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Clipper {
    pub buffer_before: f64,
    pub buffer_after: f64,
}

impl Clipper {
    pub fn new(buffer_before: f64, buffer_after: f64) -> Self {
        Self {
            buffer_before,
            buffer_after,
        }
    }

    /// Calculate `[start, end]` clip bounds clamped to `[0.0, duration]`.
    ///
    /// Returns `(0.0, 0.0)` when any input is non-finite (`NaN`/`Infinity`) or
    /// `duration <= 0.0`, so `validate_times` reliably rejects invalid inputs.
    pub fn calculate_times(&self, current_pos: f64, duration: f64) -> (f64, f64) {
        if !current_pos.is_finite()
            || !duration.is_finite()
            || !self.buffer_before.is_finite()
            || !self.buffer_after.is_finite()
            || duration <= 0.0
        {
            return (0.0, 0.0);
        }
        let start = (current_pos - self.buffer_before).max(0.0);
        let end = (current_pos + self.buffer_after).min(duration);
        (start, end)
    }

    /// Validate that the clip has finite, non-negative bounds and positive duration.
    pub fn validate_times(start: f64, end: f64) -> Result<(), String> {
        if !start.is_finite() || !end.is_finite() {
            return Err("Invalid clip: start and end times must be finite numbers.".to_string());
        }
        if start < 0.0 {
            return Err(format!(
                "Invalid clip: start ({:.1}s) cannot be negative.",
                start
            ));
        }
        if end <= start {
            return Err(format!(
                "Invalid clip: start ({:.1}s) >= end ({:.1}s). Adjust position or buffer settings.",
                start, end,
            ));
        }
        // Use tolerance for floating-point precision (e.g. 10.1 - 10.0 ≈ 0.0999...)
        if end - start < 0.099 {
            return Err("Clip duration too short (minimum 0.1s)".to_string());
        }
        Ok(())
    }

    pub fn output_path(
        &self,
        video_path: &Path,
        clip_number: i32,
        output_dir: Option<&Path>,
    ) -> AppResult<PathBuf> {
        let clips_dir = Self::clips_dir_for(video_path, output_dir)?;
        std::fs::create_dir_all(&clips_dir)?;

        let clip_filename = format!("{}_{:05}.mp4", Self::clip_prefix(video_path)?, clip_number);
        Ok(clips_dir.join(clip_filename))
    }

    /// Build the per-video prefix used for clip filenames.
    ///
    /// Format: `{stem}_clip_{hash}` where `{hash}` is 16 lowercase hex chars
    /// from a deterministic 64-bit FNV-1a hash of the video's canonical path.
    /// Including the hash disambiguates two videos that share a filename stem
    /// (e.g. two `game.mp4` files in different folders) when the user has
    /// configured a shared `output_dir`. The hash is stable across Rust
    /// versions and restarts, so reopening a video continues its numbering.
    fn clip_prefix(video_path: &Path) -> AppResult<String> {
        let stem = video_path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| AppError::Ffmpeg("Video has no filename".to_string()))?;

        let abs = std::fs::canonicalize(video_path).unwrap_or_else(|_| video_path.to_path_buf());
        let hash = fnv1a_64(&path_bytes_for_hash(&abs));
        Ok(format!("{}_clip_{:016x}", stem, hash))
    }

    /// Resolve which output directory would be used for clips of `video_path`.
    fn clips_dir_for(video_path: &Path, output_dir: Option<&Path>) -> AppResult<PathBuf> {
        Ok(match output_dir {
            Some(dir) => dir.to_path_buf(),
            None => video_path
                .parent()
                .ok_or_else(|| AppError::Ffmpeg("Video has no parent directory".to_string()))?
                .join("clips"),
        })
    }

    /// Determine the next clip number for `video_path` by scanning the output
    /// directory for existing `{prefix}_NNNNN.mp4` files for *this* video.
    ///
    /// Returns `1` if the directory does not yet exist (`ErrorKind::NotFound`),
    /// and propagates any other I/O error (e.g. `PermissionDenied`) rather than
    /// silently resetting to `1` and overwriting existing clips.
    pub fn next_clip_number(&self, video_path: &Path, output_dir: Option<&Path>) -> AppResult<i32> {
        let clips_dir = Self::clips_dir_for(video_path, output_dir)?;
        let prefix = format!("{}_", Self::clip_prefix(video_path)?);
        let mut max_number: i32 = 0;

        match std::fs::read_dir(&clips_dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    let os_name = entry.file_name();
                    let Some(file_name) = os_name.to_str() else {
                        continue;
                    };
                    if !file_name.starts_with(&prefix) || !file_name.ends_with(".mp4") {
                        continue;
                    }
                    // middle = "{NNNNN}"
                    let middle = &file_name[prefix.len()..file_name.len() - ".mp4".len()];
                    if let Ok(n) = middle.parse::<i32>() {
                        if n > max_number {
                            max_number = n;
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Output directory does not exist yet -> start numbering at 1
            }
            Err(e) => return Err(AppError::Io(e)),
        }

        Ok(max_number + 1)
    }

    /// Build `(input_args, output_args)` for the fast lossless stream-copy pass.
    fn stream_copy_args(start_time: f64, end_time: f64) -> (Vec<String>, Vec<String>) {
        let input_args = vec![
            "-nostdin".to_string(),
            "-y".to_string(),
            "-ss".to_string(),
            format!("{:.3}", start_time),
            "-to".to_string(),
            format!("{:.3}", end_time),
        ];
        let output_args = vec![
            "-map".to_string(),
            "0:v:0".to_string(),
            "-map".to_string(),
            "0:a:0?".to_string(),
            "-sn".to_string(),
            "-dn".to_string(),
            "-c".to_string(),
            "copy".to_string(),
            "-avoid_negative_ts".to_string(),
            "1".to_string(),
        ];
        (input_args, output_args)
    }

    /// Build `(input_args, output_args)` for the transcode fallback pass.
    ///
    /// Uses fast input-side seeking (`-ss <start>` before `-i`) paired with
    /// `-t <duration>` so FFmpeg seeks directly to the cut point instead of
    /// decoding from `00:00:00`, while re-encoding frame-accurately to
    /// web-compatible H.264 `yuv420p` + AAC with `+faststart`.
    fn transcode_fallback_args(start_time: f64, end_time: f64) -> (Vec<String>, Vec<String>) {
        let clip_duration = (end_time - start_time).max(0.0);
        let input_args = vec![
            "-nostdin".to_string(),
            "-y".to_string(),
            "-ss".to_string(),
            format!("{:.3}", start_time),
        ];
        let output_args = vec![
            "-t".to_string(),
            format!("{:.3}", clip_duration),
            "-map".to_string(),
            "0:v:0".to_string(),
            "-map".to_string(),
            "0:a:0?".to_string(),
            "-sn".to_string(),
            "-dn".to_string(),
            "-c:v".to_string(),
            "libx264".to_string(),
            "-vf".to_string(),
            "pad=ceil(iw/2)*2:ceil(ih/2)*2".to_string(),
            "-pix_fmt".to_string(),
            "yuv420p".to_string(),
            "-preset".to_string(),
            "fast".to_string(),
            "-crf".to_string(),
            "23".to_string(),
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            "128k".to_string(),
            "-movflags".to_string(),
            "+faststart".to_string(),
        ];
        (input_args, output_args)
    }

    pub async fn save_clip(
        &self,
        video_path: &Path,
        start_time: f64,
        end_time: f64,
        output_path: &Path,
    ) -> AppResult<ClipResult> {
        Self::validate_times(start_time, end_time).map_err(AppError::Clip)?;

        // Convert paths to strings, returning a graceful error for non-UTF8 paths
        let video_path_str = video_path.to_str().ok_or_else(|| {
            AppError::Ffmpeg("Video path contains non-UTF8 characters".to_string())
        })?;
        let output_path_str = output_path.to_str().ok_or_else(|| {
            AppError::Ffmpeg("Output path contains non-UTF8 characters".to_string())
        })?;

        // Fail fast on missing/unreadable input instead of running both passes.
        let in_meta = tokio::fs::metadata(video_path).await.map_err(|e| {
            AppError::Ffmpeg(format!(
                "Cannot access input video '{}': {}",
                video_path.display(),
                e
            ))
        })?;
        if !in_meta.is_file() {
            return Err(AppError::Ffmpeg(format!(
                "Input path is not a regular file: {}",
                video_path.display()
            )));
        }

        // Pass 1: fast lossless stream copy. Input-seeking (-ss/-to before -i)
        // with -c copy can occasionally land mid-GOP and produce a tiny or
        // video-less clip; validate the output and fall back to transcode only
        // for muxing/validation failures (never on permanent spawn/IO errors).
        let (copy_in, copy_out) = Self::stream_copy_args(start_time, end_time);
        let copy_run = Self::run_clip_ffmpeg(
            video_path_str,
            output_path_str,
            output_path,
            &copy_in,
            &copy_out,
            "saving clip (stream copy)",
        )
        .await;

        let needs_transcode_retry = match copy_run {
            Ok(()) => {
                match Self::clip_has_valid_duration(output_path, start_time, end_time).await {
                    Ok(valid) => !valid,
                    Err(e) => {
                        // Preserve a non-empty lossless clip when ffprobe cannot be
                        // launched instead of forcing a potentially lossy retry.
                        eprintln!(
                            "[clipper] Warning: {}; accepting non-empty stream-copy clip",
                            e
                        );
                        false
                    }
                }
            }
            Err(ClipRunError::Permanent(e)) => return Err(e),
            Err(ClipRunError::Retryable(_)) => true,
        };

        if needs_transcode_retry {
            // Remove any partial/degenerate output from the stream-copy attempt.
            let _ = tokio::fs::remove_file(output_path).await;

            let (tc_in, tc_out) = Self::transcode_fallback_args(start_time, end_time);
            Self::run_clip_ffmpeg(
                video_path_str,
                output_path_str,
                output_path,
                &tc_in,
                &tc_out,
                "saving clip (transcode fallback)",
            )
            .await
            .map_err(ClipRunError::into_app_error)?;

            // FFmpeg can exit successfully with only audio when the requested
            // interval is past the final video frame. A retry must produce
            // usable video before it can be recorded as a saved highlight.
            let validation_error =
                match Self::clip_has_valid_duration(output_path, start_time, end_time).await {
                    Ok(true) => None,
                    Ok(false) => Some(AppError::Clip(format!(
                        "The selected interval ({:.3}s–{:.3}s) did not produce a valid video clip. Select an interval containing video frames.",
                        start_time, end_time
                    ))),
                    Err(error) => Some(error),
                };
            if let Some(error) = validation_error {
                let _ = tokio::fs::remove_file(output_path).await;
                return Err(error);
            }
        }

        Ok(ClipResult {
            success: true,
            path: output_path.to_string_lossy().to_string(),
            start_time,
            end_time,
            error: None,
        })
    }

    /// Run a single ffmpeg invocation to extract a clip.
    ///
    /// `input_args` are placed before `-i <video>`, `output_args` after it,
    /// and the output path is appended last. Distinguishes permanent spawn/IO
    /// failures from retryable muxing failures.
    async fn run_clip_ffmpeg(
        video_path_str: &str,
        output_path_str: &str,
        output_path: &Path,
        input_args: &[String],
        output_args: &[String],
        operation: &str,
    ) -> Result<(), ClipRunError> {
        let mut cmd = Command::new(crate::util::resolve_binary("ffmpeg"));
        cmd.args(input_args)
            .arg("-i")
            .arg(video_path_str)
            .args(output_args)
            .arg(output_path_str)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Prevent console window from appearing on Windows
        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

        let output = cmd.output().await.map_err(|e| {
            let err = if e.kind() == std::io::ErrorKind::NotFound {
                ffmpeg_not_found_error(operation)
            } else {
                AppError::Ffmpeg(format!("Failed to run FFmpeg: {}", e))
            };
            ClipRunError::Permanent(err)
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);

            // Clean up partial output
            let _ = tokio::fs::remove_file(output_path).await;

            let err = AppError::Ffmpeg(format!("FFmpeg failed: {}", stderr));
            // Treat obvious permanent filesystem errors as non-retryable.
            let lower = stderr.to_ascii_lowercase();
            if lower.contains("no such file or directory")
                || lower.contains("permission denied")
                || lower.contains("no space left on device")
            {
                return Err(ClipRunError::Permanent(err));
            }

            return Err(ClipRunError::Retryable(err));
        }

        Ok(())
    }

    /// Probe the produced clip with `ffprobe` to verify it contains a valid
    /// video stream and a plausible duration.
    ///
    /// A probe launch failure is distinct from an invalid clip: the lossless
    /// pass may preserve its output, but transcode output must be verified.
    async fn clip_has_valid_duration(
        output_path: &Path,
        start_time: f64,
        end_time: f64,
    ) -> AppResult<bool> {
        let Some(out_str) = output_path.to_str() else {
            return Ok(false);
        };
        let Ok(meta) = tokio::fs::metadata(output_path).await else {
            return Ok(false);
        };
        if !meta.is_file() || meta.len() == 0 {
            return Ok(false);
        }

        let mut cmd = Command::new(crate::util::resolve_binary("ffprobe"));
        cmd.args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_type,nb_frames:format=duration",
            "-of",
            "default=noprint_wrappers=1",
            "-i",
            out_str,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        // Prevent console window from appearing on Windows
        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

        let output = cmd.output().await.map_err(|e| {
            AppError::Ffmpeg(format!(
                "Could not run ffprobe to verify the saved clip: {}",
                e
            ))
        })?;
        if !output.status.success() {
            return Ok(false);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(Self::parse_clip_probe_valid(&stdout, start_time, end_time))
    }

    /// Parse `ffprobe` output for video stream presence, non-zero frame count
    /// (when reported), and duration >= floor.
    fn parse_clip_probe_valid(stdout: &str, start_time: f64, end_time: f64) -> bool {
        let mut has_video_stream = false;
        let mut zero_frames = false;
        let mut duration: Option<f64> = None;

        for raw_line in stdout.lines() {
            let line = raw_line.trim();
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "codec_type" if v.trim().eq_ignore_ascii_case("video") => {
                        has_video_stream = true;
                    }
                    "nb_frames" => {
                        if let Ok(frames) = v.trim().parse::<u64>() {
                            if frames == 0 {
                                zero_frames = true;
                            }
                        }
                    }
                    "duration" => {
                        if let Ok(d) = v.trim().parse::<f64>() {
                            if d.is_finite() {
                                duration = Some(d);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if !has_video_stream || zero_frames {
            return false;
        }
        let Some(measured) = duration else {
            return false;
        };

        let requested = (end_time - start_time).max(0.0);
        let floor = (requested * 0.5).max(0.1);
        measured >= floor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_calculate_times() {
        let clipper = Clipper::new(5.0, 5.0);

        let (start, end) = clipper.calculate_times(30.0, 120.0);
        assert_eq!(start, 25.0);
        assert_eq!(end, 35.0);

        // Test clamping at start
        let (start, end) = clipper.calculate_times(2.0, 120.0);
        assert_eq!(start, 0.0);
        assert_eq!(end, 7.0);

        // Test clamping at end
        let (start, end) = clipper.calculate_times(118.0, 120.0);
        assert_eq!(start, 113.0);
        assert_eq!(end, 120.0);
    }

    #[test]
    fn test_calculate_and_validate_times_reject_non_finite() {
        let clipper = Clipper::new(5.0, 5.0);

        assert_eq!(clipper.calculate_times(f64::NAN, 120.0), (0.0, 0.0));
        assert_eq!(clipper.calculate_times(10.0, f64::NAN), (0.0, 0.0));
        assert_eq!(clipper.calculate_times(f64::INFINITY, 120.0), (0.0, 0.0));
        assert_eq!(
            clipper.calculate_times(f64::NEG_INFINITY, 120.0),
            (0.0, 0.0)
        );
        assert_eq!(clipper.calculate_times(10.0, f64::INFINITY), (0.0, 0.0));
        assert_eq!(clipper.calculate_times(10.0, 0.0), (0.0, 0.0));
        assert_eq!(clipper.calculate_times(10.0, -5.0), (0.0, 0.0));

        assert!(Clipper::validate_times(f64::NAN, 10.0).is_err());
        assert!(Clipper::validate_times(0.0, f64::NAN).is_err());
        assert!(Clipper::validate_times(0.0, f64::INFINITY).is_err());
        assert!(Clipper::validate_times(f64::NEG_INFINITY, 10.0).is_err());
        assert!(Clipper::validate_times(-1.0, 5.0).is_err());
    }

    #[test]
    fn test_validate_times() {
        assert!(Clipper::validate_times(10.0, 20.0).is_ok());
        assert!(Clipper::validate_times(10.0, 10.0).is_err());
        assert!(Clipper::validate_times(20.0, 10.0).is_err());
        assert!(Clipper::validate_times(10.0, 10.05).is_err());
        assert!(Clipper::validate_times(10.0, 10.1).is_ok());
    }

    #[test]
    fn test_stream_copy_and_transcode_seek_args() {
        let (copy_in, copy_out) = Clipper::stream_copy_args(3600.0, 3610.0);
        assert!(copy_in.contains(&"-nostdin".to_string()));
        assert!(copy_in.windows(2).any(|w| w == ["-ss", "3600.000"]));
        assert!(copy_in.windows(2).any(|w| w == ["-to", "3610.000"]));
        assert!(copy_out.windows(2).any(|w| w == ["-map", "0:v:0"]));
        assert!(copy_out.windows(2).any(|w| w == ["-map", "0:a:0?"]));
        assert!(copy_out.contains(&"-sn".to_string()));
        assert!(copy_out.contains(&"-dn".to_string()));

        // Transcode fallback must put -ss BEFORE -i (in input_args) and -t duration
        // AFTER -i (in output_args) so long videos seek immediately instead of
        // decoding from 00:00:00.
        let (tc_in, tc_out) = Clipper::transcode_fallback_args(3600.0, 3610.0);
        assert!(tc_in.contains(&"-nostdin".to_string()));
        assert!(tc_in.windows(2).any(|w| w == ["-ss", "3600.000"]));
        assert!(!tc_out.contains(&"-ss".to_string()));
        assert!(tc_out.windows(2).any(|w| w == ["-t", "10.000"]));
        assert!(tc_out.windows(2).any(|w| w == ["-map", "0:v:0"]));
        assert!(tc_out.windows(2).any(|w| w == ["-map", "0:a:0?"]));
        assert!(tc_out.contains(&"-sn".to_string()));
        assert!(tc_out.contains(&"-dn".to_string()));
        assert!(tc_out.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
        assert!(tc_out.windows(2).any(|w| w == ["-movflags", "+faststart"]));
    }

    #[test]
    fn test_parse_clip_probe_valid() {
        // Valid video stream + sufficient duration
        assert!(Clipper::parse_clip_probe_valid(
            "codec_type=video\nnb_frames=25\nduration=1.000000\n",
            5.0,
            6.0
        ));

        // Audio-only (no video stream) must be rejected
        assert!(!Clipper::parse_clip_probe_valid(
            "duration=2.000000\n",
            0.0,
            2.0
        ));

        // Zero video frames must be rejected
        assert!(!Clipper::parse_clip_probe_valid(
            "codec_type=video\nnb_frames=0\nduration=2.000000\n",
            0.0,
            2.0
        ));

        // Too short (< 50% of requested) must be rejected
        assert!(!Clipper::parse_clip_probe_valid(
            "codec_type=video\nnb_frames=5\nduration=0.200000\n",
            0.0,
            5.0
        ));
    }

    #[test]
    fn test_clip_prefix_deterministic_fnv1a_16_hex_chars() {
        let p = Path::new("/videos/game.mp4");
        let prefix1 = Clipper::clip_prefix(p).unwrap();
        let prefix2 = Clipper::clip_prefix(p).unwrap();
        assert_eq!(prefix1, prefix2);

        let hash_part = prefix1.strip_prefix("game_clip_").unwrap();
        assert_eq!(hash_part.len(), 16);
        assert!(hash_part.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_output_path() {
        let clipper = Clipper::new(5.0, 5.0);
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let video_path = tmp_dir.path().join("game.mp4");

        let output = clipper.output_path(&video_path, 1, None).unwrap();

        assert!(output.to_str().unwrap().contains("clips"));
        assert!(
            output.to_str().unwrap().contains("game_clip_"),
            "filename should start with stem prefix: {}",
            output.display()
        );
        assert!(output.to_str().unwrap().ends_with("_00001.mp4"));
    }

    #[test]
    fn test_next_clip_number_empty_dir() {
        let clipper = Clipper::new(5.0, 5.0);
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let video_path = tmp_dir.path().join("game.mp4");

        assert_eq!(clipper.next_clip_number(&video_path, None).unwrap(), 1);
    }

    #[test]
    fn test_next_clip_number_propagates_non_not_found_error() {
        let clipper = Clipper::new(5.0, 5.0);
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let video_path = tmp_dir.path().join("game.mp4");
        // Create a regular file where the clips directory would be so read_dir
        // returns NotADirectory (not NotFound) — must propagate Err instead of 1.
        let not_a_dir = tmp_dir.path().join("not_a_dir");
        std::fs::write(&not_a_dir, b"file").unwrap();

        let result = clipper.next_clip_number(&video_path, Some(&not_a_dir));
        assert!(
            result.is_err(),
            "non-NotFound read_dir errors must propagate"
        );
    }

    #[test]
    fn test_next_clip_number_picks_max_plus_one() {
        let clipper = Clipper::new(5.0, 5.0);
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let video_path = tmp_dir.path().join("game.mp4");

        for n in [1, 2, 5] {
            let p = clipper.output_path(&video_path, n, None).unwrap();
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
        }

        assert_eq!(clipper.next_clip_number(&video_path, None).unwrap(), 6);
    }

    #[test]
    fn test_next_clip_number_ignores_other_videos_and_non_clips() {
        let clipper = Clipper::new(5.0, 5.0);
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let clips_dir = tmp_dir.path().join("clips");
        std::fs::create_dir_all(&clips_dir).unwrap();
        let video_path = tmp_dir.path().join("game.mp4");

        std::fs::write(clips_dir.join("other_clip_00009.mp4"), "x").unwrap();
        std::fs::write(clips_dir.join("game_converted.mp4"), "x").unwrap();

        assert_eq!(clipper.next_clip_number(&video_path, None).unwrap(), 1);
    }

    #[test]
    fn test_clip_numbering_disambiguates_same_stem_in_shared_output_dir() {
        let clipper = Clipper::new(5.0, 5.0);
        let shared_dir = tempfile::TempDir::new().unwrap();
        let out = shared_dir.path().to_path_buf();

        let dir_a = tempfile::TempDir::new().unwrap();
        let dir_b = tempfile::TempDir::new().unwrap();
        let video_a = dir_a.path().join("game.mp4");
        let video_b = dir_b.path().join("game.mp4");

        let a1 = clipper.output_path(&video_a, 1, Some(&out)).unwrap();
        let b1 = clipper.output_path(&video_b, 1, Some(&out)).unwrap();
        assert_ne!(
            a1, b1,
            "same-stem videos in a shared output dir must produce distinct clip filenames"
        );

        std::fs::write(&a1, "x").unwrap();
        assert_eq!(clipper.next_clip_number(&video_a, Some(&out)).unwrap(), 2);
        assert_eq!(clipper.next_clip_number(&video_b, Some(&out)).unwrap(), 1);
    }

    #[tokio::test]
    async fn test_save_clip_with_invalid_video() {
        let clipper = Clipper::new(5.0, 5.0);
        let video_path = Path::new("/nonexistent/video.mp4");
        let output_path = Path::new("/tmp/test_clip.mp4");

        let result = clipper.save_clip(video_path, 0.0, 10.0, output_path).await;
        assert!(result.is_err());
    }

    #[test]
    fn test_calculate_times_edge_cases() {
        let clipper = Clipper::new(5.0, 5.0);

        let (start, end) = clipper.calculate_times(0.0, 120.0);
        assert_eq!(start, 0.0);
        assert_eq!(end, 5.0);

        let (start, end) = clipper.calculate_times(120.0, 120.0);
        assert_eq!(start, 115.0);
        assert_eq!(end, 120.0);

        let (start, end) = clipper.calculate_times(5.0, 10.0);
        assert_eq!(start, 0.0);
        assert_eq!(end, 10.0);
    }

    #[test]
    fn test_calculate_times_custom_buffers() {
        let clipper = Clipper::new(10.0, 20.0);
        let (start, end) = clipper.calculate_times(50.0, 120.0);
        assert_eq!(start, 40.0);
        assert_eq!(end, 70.0);
    }

    #[test]
    fn test_validate_times_boundary() {
        assert!(Clipper::validate_times(10.0, 10.11).is_ok());
        assert!(Clipper::validate_times(10.0, 10.099).is_ok());
        assert!(Clipper::validate_times(10.0, 10.098).is_err());
    }

    #[test]
    fn test_output_path_with_custom_dir() {
        let clipper = Clipper::new(5.0, 5.0);
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let video_path = Path::new("/test/video.mp4");

        let output = clipper
            .output_path(video_path, 42, Some(tmp_dir.path()))
            .unwrap();

        assert!(output.starts_with(tmp_dir.path()));
        assert!(
            output.to_str().unwrap().contains("video_clip_"),
            "filename should contain stem prefix: {}",
            output.display()
        );
        assert!(output.to_str().unwrap().ends_with("_00042.mp4"));
    }

    #[test]
    fn test_output_path_creates_directory() {
        let clipper = Clipper::new(5.0, 5.0);
        let base_dir = tempfile::TempDir::new().unwrap();
        let nested_dir = base_dir.path().join("new_dir");

        let video_path = Path::new("/test/video.mp4");
        let result = clipper.output_path(video_path, 1, Some(&nested_dir));

        assert!(result.is_ok());
        assert!(nested_dir.exists());
    }

    #[test]
    fn test_clip_result_serialization() {
        let result = ClipResult {
            success: true,
            path: "/test/clip.mp4".to_string(),
            start_time: 10.5,
            end_time: 20.3,
            error: None,
        };

        let json = serde_json::to_string(&result).unwrap();
        let deserialized: ClipResult = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.success, result.success);
        assert_eq!(deserialized.path, result.path);
        assert_eq!(deserialized.start_time, result.start_time);
    }

    #[test]
    fn test_clipper_clone() {
        let clipper = Clipper::new(5.0, 10.0);
        let cloned = clipper.clone();

        assert_eq!(cloned.buffer_before, 5.0);
        assert_eq!(cloned.buffer_after, 10.0);
    }

    #[tokio::test]
    async fn test_clip_has_valid_duration_accepts_real_short_clip() {
        use tempfile::TempDir;
        use tokio::process::Command;

        let temp_dir = TempDir::new().unwrap();
        let clip_path = temp_dir.path().join("short.mp4");

        let out = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=160x120:d=0.5",
                "-c:v",
                "libx264",
                "-t",
                "0.5",
                clip_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "ffmpeg should produce a test clip");

        assert!(
            Clipper::clip_has_valid_duration(&clip_path, 0.0, 0.5)
                .await
                .unwrap(),
            "a valid short clip must not be flagged as degenerate"
        );
    }

    #[tokio::test]
    async fn test_clip_has_valid_duration_rejects_corrupt_and_empty() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();

        let empty = temp_dir.path().join("empty.mp4");
        std::fs::write(&empty, b"").unwrap();
        assert!(
            !Clipper::clip_has_valid_duration(&empty, 0.0, 2.0)
                .await
                .unwrap(),
            "empty file should be flagged as invalid"
        );

        let corrupt = temp_dir.path().join("corrupt.mp4");
        std::fs::write(&corrupt, b"not a video at all").unwrap();
        assert!(
            !Clipper::clip_has_valid_duration(&corrupt, 0.0, 2.0)
                .await
                .unwrap(),
            "corrupt file should be flagged as invalid"
        );
    }

    #[tokio::test]
    async fn test_save_clip_with_real_video() {
        use tempfile::TempDir;
        use tokio::process::Command;

        let temp_dir = TempDir::new().unwrap();
        let video_path = temp_dir.path().join("test_video.mp4");
        let output_path = temp_dir.path().join("output_clip.mp4");

        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x240:d=10",
                "-c:v",
                "libx264",
                "-t",
                "10",
                video_path.to_str().unwrap(),
            ])
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!("Failed to create test video");
        }

        let clipper = Clipper::new(2.0, 2.0);
        let result = clipper.save_clip(&video_path, 5.0, 7.0, &output_path).await;

        assert!(result.is_ok(), "Should succeed: {:?}", result.err());
        let clip_result = result.unwrap();

        assert!(clip_result.success);
        assert_eq!(clip_result.path, output_path.to_str().unwrap());
        assert_eq!(clip_result.start_time, 5.0);
        assert_eq!(clip_result.end_time, 7.0);
        assert!(clip_result.error.is_none());
        assert!(output_path.exists(), "Output clip should exist");
    }

    async fn create_vp8_opus_video(path: &Path, dimensions: &str, video_seconds: u32) {
        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc=size={dimensions}:rate=10:duration={video_seconds}"),
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=10",
                "-c:v",
                "libvpx",
                "-deadline",
                "realtime",
                "-cpu-used",
                "8",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "libopus",
            ])
            .arg(path)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "Failed to create VP8/Opus fixture: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn test_save_clip_transcode_rejects_interval_after_video_ends() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let video_path = temp_dir.path().join("short_video_long_audio.webm");
        let output_path = temp_dir.path().join("clip.mp4");
        create_vp8_opus_video(&video_path, "160x120", 2).await;

        // VP8 cannot be copied into MP4, so this exercises the transcode
        // fallback. Audio is still present at 6–10s, but video ended at 2s.
        let error = Clipper::new(2.0, 2.0)
            .save_clip(&video_path, 6.0, 10.0, &output_path)
            .await
            .expect_err("an audio-only transcode must not be saved as a highlight");

        assert!(
            error
                .to_string()
                .contains("did not produce a valid video clip"),
            "Unexpected error: {error}"
        );
        assert!(!output_path.exists(), "invalid transcode must be removed");
    }

    #[tokio::test]
    async fn test_save_clip_transcode_pads_odd_dimensions() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let video_path = temp_dir.path().join("odd_dimensions.webm");
        let output_path = temp_dir.path().join("clip.mp4");
        create_vp8_opus_video(&video_path, "161x121", 3).await;

        let result = Clipper::new(1.0, 1.0)
            .save_clip(&video_path, 0.5, 2.5, &output_path)
            .await
            .expect("odd dimensions must be padded before H.264 encoding");
        assert!(result.success);

        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,width,height,pix_fmt",
                "-of",
                "json",
            ])
            .arg(&output_path)
            .output()
            .await
            .unwrap();
        assert!(probe.status.success());
        let metadata: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let video = &metadata["streams"][0];
        assert_eq!(video["codec_name"], "h264");
        assert_eq!(video["width"], 162);
        assert_eq!(video["height"], 122);
        assert_eq!(video["pix_fmt"], "yuv420p");
    }

    #[tokio::test]
    async fn test_save_clip_with_corrupted_video() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let video_path = temp_dir.path().join("corrupted_video.mp4");
        let output_path = temp_dir.path().join("output_clip.mp4");

        std::fs::write(&video_path, b"This is not a valid video file").unwrap();

        let clipper = Clipper::new(2.0, 2.0);
        let result = clipper.save_clip(&video_path, 1.0, 3.0, &output_path).await;
        assert!(result.is_err(), "Should fail for corrupted video");
    }

    #[tokio::test]
    async fn test_save_clip_with_nonexistent_video() {
        let clipper = Clipper::new(2.0, 2.0);

        let result = clipper
            .save_clip(
                Path::new("/nonexistent/video.mp4"),
                1.0,
                3.0,
                Path::new("/tmp/output.mp4"),
            )
            .await;

        assert!(result.is_err());
    }

    #[test]
    fn test_output_path_with_special_characters_in_filename() {
        use tempfile::TempDir;

        let clipper = Clipper::new(5.0, 5.0);
        let temp_dir = TempDir::new().unwrap();

        let video_path = temp_dir.path().join("my video (2024) [HD].mp4");
        let result = clipper.output_path(&video_path, 1, None);

        assert!(result.is_ok());
        let output_path = result.unwrap();
        assert!(output_path
            .to_str()
            .unwrap()
            .contains("my video (2024) [HD]"));
    }

    #[test]
    fn test_output_path_with_unicode_filename() {
        use tempfile::TempDir;

        let clipper = Clipper::new(5.0, 5.0);
        let temp_dir = TempDir::new().unwrap();

        let video_path = temp_dir.path().join("视频文件.mp4");
        let result = clipper.output_path(&video_path, 1, None);

        assert!(result.is_ok());
        let output_path = result.unwrap();
        assert!(output_path.to_str().unwrap().contains("视频文件"));
    }

    #[test]
    fn test_output_path_with_different_clip_numbers() {
        use tempfile::TempDir;

        let clipper = Clipper::new(5.0, 5.0);
        let temp_dir = TempDir::new().unwrap();
        let video_path = temp_dir.path().join("video.mp4");

        for i in 1..=5 {
            let result = clipper.output_path(&video_path, i, None);
            assert!(result.is_ok());
            let output_path = result.unwrap();
            assert!(
                output_path
                    .to_str()
                    .unwrap()
                    .ends_with(&format!("_{:05}.mp4", i)),
                "expected clip number suffix _{:05}.mp4 in {}",
                i,
                output_path.display()
            );
        }
    }

    #[test]
    fn test_clipper_new_with_zero_buffers() {
        let clipper = Clipper::new(0.0, 0.0);
        assert_eq!(clipper.buffer_before, 0.0);
        assert_eq!(clipper.buffer_after, 0.0);
    }

    #[test]
    fn test_clipper_new_with_large_buffers() {
        let clipper = Clipper::new(120.0, 120.0);
        assert_eq!(clipper.buffer_before, 120.0);
        assert_eq!(clipper.buffer_after, 120.0);
    }
}
