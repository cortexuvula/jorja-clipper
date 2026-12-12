use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_CONCURRENT_CONNECTIONS: usize = 32;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_TOTAL_HEADER_BYTES: usize = 32 * 1024;
const STREAM_BUFFER_SIZE: usize = 64 * 1024;

const ALLOWED_ORIGINS: &[&str] = &[
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
    "http://localhost:1420",
    "http://127.0.0.1:1420",
];

pub struct VideoServer {
    port: u16,
    token: String,
    version: u64,
    video_path: Arc<Mutex<Option<PathBuf>>>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<thread::JoinHandle<()>>,
}

impl Default for VideoServer {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoServer {
    pub fn new() -> Self {
        Self {
            port: 0,
            token: generate_session_token(),
            version: 0,
            video_path: Arc::new(Mutex::new(None)),
            shutdown: Arc::new(AtomicBool::new(false)),
            accept_thread: None,
        }
    }

    /// Return the per-session 128-bit random hex token required in request URLs.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Start (or update) the local video server and return the listening port.
    pub fn start(&mut self, video_path: PathBuf) -> Result<u16, String> {
        self.version = self.version.wrapping_add(1);

        // Always update the video path (for both new and existing servers)
        *self
            .video_path
            .lock()
            .map_err(|e| format!("Mutex poisoned: {}", e))? = Some(video_path);

        // If server already running, return existing port
        if self.port != 0 {
            return Ok(self.port);
        }

        // Bind to loopback only on an ephemeral port
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("Failed to bind to port: {}", e))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to configure non-blocking listener: {}", e))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Failed to get local address: {}", e))?
            .port();

        self.port = port;
        self.shutdown.store(false, Ordering::SeqCst);

        let video_path = Arc::clone(&self.video_path);
        let shutdown = Arc::clone(&self.shutdown);
        let token = Arc::new(self.token.clone());
        let active_connections = Arc::new(AtomicUsize::new(0));

        let handle = thread::spawn(move || {
            while !shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if shutdown.load(Ordering::SeqCst) {
                            break;
                        }

                        // Accepted streams can inherit non-blocking mode from the
                        // listener on BSD/macOS; restore blocking mode so socket
                        // timeouts work deterministically.
                        if let Err(e) = stream.set_nonblocking(false) {
                            eprintln!("[video-server] Failed to configure client socket: {}", e);
                            continue;
                        }

                        let Some(permit) = ConnectionPermit::try_acquire(
                            Arc::clone(&active_connections),
                            MAX_CONCURRENT_CONNECTIONS,
                        ) else {
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                            let _ = stream.write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\n\
                                  Cache-Control: no-store\r\n\
                                  Content-Length: 0\r\n\
                                  Connection: close\r\n\r\n",
                            );
                            continue;
                        };

                        let video_path = match video_path.lock() {
                            Ok(guard) => guard.clone(),
                            Err(e) => {
                                eprintln!("[video-server] Mutex poisoned: {}", e);
                                continue;
                            }
                        };
                        let token = Arc::clone(&token);

                        // Handle each request in its own bounded worker thread to
                        // support concurrent range requests from HTML5 <video>.
                        thread::spawn(move || {
                            let _permit = permit;
                            if let Some(path) = video_path {
                                if let Err(e) = handle_request(&mut stream, &path, &token) {
                                    if !is_expected_disconnect(e.as_ref()) {
                                        eprintln!("[video-server] Error handling request: {}", e);
                                    }
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => {
                        if shutdown.load(Ordering::SeqCst) {
                            break;
                        }
                        eprintln!("[video-server] Connection failed: {}", e);
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        });

        self.accept_thread = Some(handle);
        Ok(port)
    }

    /// Start (or update) the local video server and return a ready authenticated
    /// URL containing the per-session token and a monotonic version query param.
    pub fn start_with_url(&mut self, video_path: PathBuf) -> Result<String, String> {
        let port = self.start(video_path)?;
        Ok(format!(
            "http://127.0.0.1:{}/{}/video?v={}",
            port, self.token, self.version
        ))
    }
}

impl Drop for VideoServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

/// RAII permit enforcing a cap on concurrent handler threads.
struct ConnectionPermit {
    counter: Arc<AtomicUsize>,
}

impl ConnectionPermit {
    fn try_acquire(counter: Arc<AtomicUsize>, max: usize) -> Option<Self> {
        loop {
            let current = counter.load(Ordering::Acquire);
            if current >= max {
                return None;
            }
            if counter
                .compare_exchange(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(Self { counter });
            }
        }
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Release);
    }
}

/// Generate a 128-bit random lowercase hex token (32 chars).
///
/// Prefers OS entropy from `/dev/urandom` on Unix, falling back to two
/// independently seeded stdlib `RandomState` hashers mixed with process,
/// timing, and monotonic counter entropy.
fn generate_session_token() -> String {
    #[cfg(unix)]
    if let Ok(mut f) = File::open("/dev/urandom") {
        let mut bytes = [0u8; 16];
        if f.read_exact(&mut bytes).is_ok() {
            let hi = u64::from_be_bytes(bytes[0..8].try_into().unwrap_or([0; 8]));
            let lo = u64::from_be_bytes(bytes[8..16].try_into().unwrap_or([0; 8]));
            return format!("{:016x}{:016x}", hi, lo);
        }
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();

    let s1 = RandomState::new();
    let mut h1 = s1.build_hasher();
    h1.write_u64(seq);
    h1.write_u128(nanos);
    h1.write_u32(pid);
    h1.write_u64(0x9e37_79b9_7f4a_7c15);
    let hi = h1.finish();

    let s2 = RandomState::new();
    let mut h2 = s2.build_hasher();
    h2.write_u64(seq.wrapping_add(1));
    h2.write_u128(nanos.rotate_left(37));
    h2.write_u32(pid ^ 0xa5a5_5a5a);
    h2.write_u64(hi);
    let lo = h2.finish();

    format!("{:016x}{:016x}", hi, lo)
}

/// Constant-time check that `request_path` starts with `/{token}/`.
fn path_has_valid_token(request_path: &str, token: &str) -> bool {
    let expected = format!("/{}/", token);
    let req_bytes = request_path.as_bytes();
    let exp_bytes = expected.as_bytes();
    if req_bytes.len() < exp_bytes.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&a, &b) in req_bytes[..exp_bytes.len()].iter().zip(exp_bytes.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Return the echoed CORS origin if the request's `Origin` header is in the allowlist.
fn allowed_cors_origin(headers: &HashMap<String, String>) -> Option<&str> {
    let origin = headers.get("origin")?.as_str();
    ALLOWED_ORIGINS
        .iter()
        .find(|&&allowed| allowed == origin)
        .copied()
}

/// Determine MIME type from a file path's extension (case-insensitive).
fn mime_type_for_path(video_path: &Path) -> &'static str {
    let ext = video_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("mp4") | Some("m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("ogg") | Some("ogv") => "video/ogg",
        Some("mkv") => "video/x-matroska",
        Some("avi") => "video/x-msvideo",
        Some("mov") => "video/quicktime",
        Some("ts") => "video/mp2t",
        _ => "application/octet-stream",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeResult {
    /// Serve the entire file with 200 OK (unknown unit or multi-range).
    Full,
    /// Serve an inclusive byte range `[start, end]` with 206 Partial Content.
    Partial { start: u64, end: u64 },
    /// Malformed or unsatisfiable byte range -> 416 Range Not Satisfiable.
    Unsatisfiable,
}

/// Parse an HTTP `Range` header according to RFC 9110 §14.1.2.
///
/// - Supports `bytes=start-end`, `bytes=start-`, and `bytes=-suffix` (rejecting `suffix == 0`).
/// - Unknown range units (not `bytes=`) are ignored and return `RangeResult::Full` (`200 OK`).
/// - Multi-range requests (`bytes=0-10, 20-30`) downgrade cleanly to `RangeResult::Full` (`200 OK`).
/// - Invalid or unsatisfiable byte ranges return `RangeResult::Unsatisfiable` (`416`).
fn parse_range_header(range_header: &str, file_size: u64) -> RangeResult {
    if file_size == 0 {
        return RangeResult::Unsatisfiable;
    }

    let trimmed = range_header.trim();
    let Some((unit, spec)) = trimmed.split_once('=') else {
        return RangeResult::Full;
    };

    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return RangeResult::Full;
    }

    let spec = spec.trim();
    if spec.is_empty() {
        return RangeResult::Unsatisfiable;
    }

    // Downgrade multi-range requests to 200 OK instead of multipart/byteranges.
    if spec.contains(',') {
        return RangeResult::Full;
    }

    let Some((start_str, end_str)) = spec.split_once('-') else {
        return RangeResult::Unsatisfiable;
    };

    let start_str = start_str.trim();
    let end_str = end_str.trim();

    match (start_str.is_empty(), end_str.is_empty()) {
        // `bytes=-`
        (true, true) => RangeResult::Unsatisfiable,
        // Suffix range: `bytes=-N` (last N bytes)
        (true, false) => {
            let Ok(suffix) = end_str.parse::<u64>() else {
                return RangeResult::Unsatisfiable;
            };
            if suffix == 0 {
                return RangeResult::Unsatisfiable;
            }
            let end = file_size - 1;
            let start = file_size.saturating_sub(suffix);
            RangeResult::Partial { start, end }
        }
        // Open-ended range: `bytes=start-`
        (false, true) => {
            let Ok(start) = start_str.parse::<u64>() else {
                return RangeResult::Unsatisfiable;
            };
            if start >= file_size {
                return RangeResult::Unsatisfiable;
            }
            let end = file_size - 1;
            RangeResult::Partial { start, end }
        }
        // Bounded range: `bytes=start-end`
        (false, false) => {
            let (Ok(start), Ok(end_raw)) = (start_str.parse::<u64>(), end_str.parse::<u64>())
            else {
                return RangeResult::Unsatisfiable;
            };
            if start > end_raw || start >= file_size {
                return RangeResult::Unsatisfiable;
            }
            let end = end_raw.min(file_size - 1);
            RangeResult::Partial { start, end }
        }
    }
}

enum LineRead {
    Line(String),
    Eof,
    TooLong,
}

fn read_line_limited<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<LineRead> {
    let mut line = String::new();
    let n = reader.take((max_bytes + 1) as u64).read_line(&mut line)?;
    if n == 0 {
        return Ok(LineRead::Eof);
    }
    if line.len() > max_bytes || (!line.ends_with('\n') && line.len() == max_bytes) {
        return Ok(LineRead::TooLong);
    }
    Ok(LineRead::Line(line))
}

fn append_cors_headers(response: &mut String, cors_origin: Option<&str>) {
    response.push_str("Vary: Origin\r\n");
    if let Some(origin) = cors_origin {
        response.push_str(&format!("Access-Control-Allow-Origin: {}\r\n", origin));
    }
}

fn write_error_response(
    stream: &mut TcpStream,
    method: &str,
    status_code: u16,
    reason: &str,
    body: &str,
    extra_headers: &[(&str, &str)],
    cors_origin: Option<&str>,
) -> io::Result<()> {
    let mut response = format!(
        "HTTP/1.1 {} {}\r\n\
         Cache-Control: no-store\r\n",
        status_code, reason
    );
    if !body.is_empty() {
        response.push_str("Content-Type: text/plain\r\n");
    }
    response.push_str(&format!("Content-Length: {}\r\n", body.len()));
    for (k, v) in extra_headers {
        response.push_str(&format!("{}: {}\r\n", k, v));
    }
    append_cors_headers(&mut response, cors_origin);
    response.push_str("Connection: close\r\n\r\n");

    stream.write_all(response.as_bytes())?;
    // Per RFC 9110 §9.3.2, HEAD responses must never include a message body.
    if method != "HEAD" && !body.is_empty() {
        stream.write_all(body.as_bytes())?;
    }
    stream.flush()
}

fn is_expected_disconnect(err: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(io_err) = err.downcast_ref::<io::Error>() {
        return matches!(
            io_err.kind(),
            ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
        );
    }
    false
}

fn handle_request(
    stream: &mut TcpStream,
    video_path: &Path,
    expected_token: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;

    let mut reader = BufReader::new(&*stream);
    let request_line = match read_line_limited(&mut reader, MAX_LINE_BYTES)? {
        LineRead::Eof => return Ok(()),
        LineRead::TooLong => {
            write_error_response(
                stream,
                "GET",
                414,
                "URI Too Long",
                "Request line too long",
                &[],
                None,
            )?;
            return Ok(());
        }
        LineRead::Line(line) => line,
    };

    // Parse the request line
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(());
    }

    let method = parts[0];
    let path = parts[1];

    // Read headers with count/size limits and early return on EOF mid-headers
    let mut headers = HashMap::new();
    let mut header_count = 0usize;
    let mut total_header_bytes = 0usize;

    loop {
        let line = match read_line_limited(&mut reader, MAX_LINE_BYTES)? {
            LineRead::Eof => {
                // Client closed connection before finishing headers — do not serve 200.
                return Ok(());
            }
            LineRead::TooLong => {
                write_error_response(
                    stream,
                    method,
                    431,
                    "Request Header Fields Too Large",
                    "Header too large",
                    &[],
                    None,
                )?;
                return Ok(());
            }
            LineRead::Line(line) => line,
        };

        if line.trim().is_empty() {
            break;
        }

        header_count += 1;
        total_header_bytes += line.len();
        if header_count > MAX_HEADERS || total_header_bytes > MAX_TOTAL_HEADER_BYTES {
            write_error_response(
                stream,
                method,
                431,
                "Request Header Fields Too Large",
                "Too many headers",
                &[],
                None,
            )?;
            return Ok(());
        }

        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let cors_origin = allowed_cors_origin(&headers);

    // Require per-session secret token in request path (`/{token}/...`)
    if !path_has_valid_token(path, expected_token) {
        write_error_response(
            stream,
            method,
            403,
            "Forbidden",
            "Forbidden",
            &[],
            cors_origin,
        )?;
        return Ok(());
    }

    if method != "GET" && method != "HEAD" {
        write_error_response(
            stream,
            method,
            405,
            "Method Not Allowed",
            "",
            &[("Allow", "GET, HEAD")],
            cors_origin,
        )?;
        return Ok(());
    }

    // Open the file directly (avoiding exists() TOCTOU race)
    let mut file = match File::open(video_path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            write_error_response(
                stream,
                method,
                404,
                "Not Found",
                "Video file not found",
                &[],
                cors_origin,
            )?;
            return Ok(());
        }
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            write_error_response(
                stream,
                method,
                403,
                "Forbidden",
                "Permission denied",
                &[],
                cors_origin,
            )?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };

    let metadata = file.metadata()?;
    if !metadata.is_file() {
        write_error_response(
            stream,
            method,
            404,
            "Not Found",
            "Video file not found",
            &[],
            cors_origin,
        )?;
        return Ok(());
    }

    let file_size = metadata.len();

    // Handle empty files
    if file_size == 0 {
        write_error_response(
            stream,
            method,
            400,
            "Bad Request",
            "Empty file",
            &[],
            cors_origin,
        )?;
        return Ok(());
    }

    let mime_type = mime_type_for_path(video_path);

    // Parse Range header per RFC 9110 §14.1.2
    let (start, end, status_code) = match headers.get("range") {
        Some(range) => match parse_range_header(range, file_size) {
            RangeResult::Full => (0, file_size - 1, 200),
            RangeResult::Partial { start, end } => (start, end, 206),
            RangeResult::Unsatisfiable => {
                let content_range = format!("bytes */{}", file_size);
                write_error_response(
                    stream,
                    method,
                    416,
                    "Range Not Satisfiable",
                    "",
                    &[("Content-Range", &content_range)],
                    cors_origin,
                )?;
                return Ok(());
            }
        },
        None => (0, file_size - 1, 200),
    };

    let content_length = end
        .checked_sub(start)
        .and_then(|d| d.checked_add(1))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "Invalid byte range arithmetic"))?;

    // Build response headers
    let mut response = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {}\r\n\
         Accept-Ranges: bytes\r\n\
         Cache-Control: no-store\r\n",
        status_code,
        if status_code == 206 {
            "Partial Content"
        } else {
            "OK"
        },
        mime_type,
        content_length
    );

    if status_code == 206 {
        response.push_str(&format!(
            "Content-Range: bytes {}-{}/{}\r\n",
            start, end, file_size
        ));
    }

    append_cors_headers(&mut response, cors_origin);
    response.push_str("Connection: close\r\n\r\n");

    // Write headers
    stream.write_all(response.as_bytes())?;

    // Write body (if not HEAD request)
    if method == "GET" {
        file.seek(SeekFrom::Start(start))?;

        let mut remaining = content_length;
        let mut buffer = vec![0u8; STREAM_BUFFER_SIZE];

        while remaining > 0 {
            let to_read = std::cmp::min(buffer.len() as u64, remaining) as usize;
            match file.read(&mut buffer[..to_read]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "Video file truncated while streaming",
                    )
                    .into());
                }
                Ok(n) => {
                    stream.write_all(&buffer[..n])?;
                    remaining -= n as u64;
                }
                Err(e) => {
                    return Err(e.into());
                }
            }
        }
    }

    stream.flush()?;
    println!(
        "[video-server] {} {} ({}-{}) {} bytes",
        method, status_code, start, end, content_length
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::{SocketAddr, TcpStream};
    use tempfile::NamedTempFile;

    struct TestResponse {
        status: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    fn send_request_full(port: u16, request: &str) -> TestResponse {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        stream.flush().unwrap();

        let mut reader = BufReader::new(&stream);

        // Read status line
        let mut status_line = String::new();
        reader.read_line(&mut status_line).unwrap();

        // Read headers
        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            if n == 0 || line.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        // Read whatever body bytes the server actually sent (so we can also
        // verify that HEAD responses truly send 0 body bytes).
        let mut body = Vec::new();
        let _ = reader.read_to_end(&mut body);

        TestResponse {
            status: status_line.trim().to_string(),
            headers,
            body,
        }
    }

    fn authed_get(token: &str, extra_headers: &str) -> String {
        format!(
            "GET /{}/video HTTP/1.1\r\nHost: localhost\r\n{}\r\n",
            token, extra_headers
        )
    }

    #[test]
    fn test_token_format_and_uniqueness() {
        let s1 = VideoServer::new();
        let s2 = VideoServer::new();
        assert_eq!(s1.token().len(), 32);
        assert!(s1
            .token()
            .chars()
            .all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert_ne!(s1.token(), s2.token());
    }

    #[test]
    fn test_start_with_url_monotonic_version_and_token() {
        let temp_file1 = NamedTempFile::new().unwrap();
        std::fs::write(temp_file1.path(), b"video1").unwrap();
        let temp_file2 = NamedTempFile::new().unwrap();
        std::fs::write(temp_file2.path(), b"video2").unwrap();

        let mut server = VideoServer::new();
        let token = server.token().to_string();

        let url1 = server
            .start_with_url(temp_file1.path().to_path_buf())
            .unwrap();
        assert!(url1.starts_with("http://127.0.0.1:"));
        assert!(url1.ends_with(&format!("/{}/video?v=1", token)));

        let url2 = server
            .start_with_url(temp_file2.path().to_path_buf())
            .unwrap();
        assert!(url2.ends_with(&format!("/{}/video?v=2", token)));
        assert_ne!(url1, url2);
    }

    #[test]
    fn test_video_server_rejects_missing_or_wrong_token() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"secret video").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();

        // Missing token
        let resp = send_request_full(port, "GET /video HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp.status.contains("403"), "status: {}", resp.status);
        assert_eq!(
            resp.headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );

        // Wrong token
        let resp = send_request_full(
            port,
            "GET /00000000000000000000000000000000/video HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(resp.status.contains("403"));
    }

    #[test]
    fn test_video_server_cors_allowlist_and_no_wildcard() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"test video").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();
        let token = server.token().to_string();

        // Allowed origins are echoed verbatim
        for origin in ALLOWED_ORIGINS {
            let req = authed_get(&token, &format!("Origin: {}\r\n", origin));
            let resp = send_request_full(port, &req);
            assert!(resp.status.contains("200"));
            assert_eq!(
                resp.headers
                    .get("access-control-allow-origin")
                    .map(String::as_str),
                Some(*origin)
            );
            assert_eq!(resp.headers.get("vary").map(String::as_str), Some("Origin"));
            assert_eq!(
                resp.headers.get("cache-control").map(String::as_str),
                Some("no-store")
            );
        }

        // Disallowed origin gets no ACAO header (never `*`)
        let req = authed_get(&token, "Origin: https://evil.example.com\r\n");
        let resp = send_request_full(port, &req);
        assert!(resp.status.contains("200"));
        assert!(!resp.headers.contains_key("access-control-allow-origin"));
        assert_eq!(resp.headers.get("vary").map(String::as_str), Some("Origin"));

        // No Origin header -> no ACAO header
        let req = authed_get(&token, "");
        let resp = send_request_full(port, &req);
        assert!(!resp.headers.contains_key("access-control-allow-origin"));
    }

    #[test]
    fn test_video_server_start_and_serve() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"test video content").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();
        assert!(port > 0);

        let resp = send_request_full(port, &authed_get(server.token(), ""));
        assert!(resp.status.contains("200"));
        assert_eq!(resp.body, b"test video content");
        assert_eq!(
            resp.headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );
    }

    #[test]
    fn test_video_server_range_request() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"0123456789ABCDEF").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();

        let resp = send_request_full(port, &authed_get(server.token(), "Range: bytes=5-9\r\n"));
        assert!(resp.status.contains("206"));
        assert_eq!(resp.body, b"56789");
        assert_eq!(
            resp.headers.get("content-range").map(String::as_str),
            Some("bytes 5-9/16")
        );
    }

    #[test]
    fn test_video_server_range_suffix_and_edge_cases() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"0123456789ABCDEF").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();
        let token = server.token().to_string();

        // Suffix range: last 5 bytes
        let resp = send_request_full(port, &authed_get(&token, "Range: bytes=-5\r\n"));
        assert!(resp.status.contains("206"), "status: {}", resp.status);
        assert_eq!(resp.body, b"BCDEF");
        assert_eq!(
            resp.headers.get("content-range").map(String::as_str),
            Some("bytes 11-15/16")
        );

        // Suffix range larger than file size -> entire file
        let resp = send_request_full(port, &authed_get(&token, "Range: bytes=-500\r\n"));
        assert!(resp.status.contains("206"));
        assert_eq!(resp.body, b"0123456789ABCDEF");
        assert_eq!(
            resp.headers.get("content-range").map(String::as_str),
            Some("bytes 0-15/16")
        );

        // Suffix 0 -> 416
        let resp = send_request_full(port, &authed_get(&token, "Range: bytes=-0\r\n"));
        assert!(resp.status.contains("416"));
        assert_eq!(
            resp.headers.get("content-range").map(String::as_str),
            Some("bytes */16")
        );

        // Inverted range (start > end) -> 416 (must NOT panic/underflow)
        let resp = send_request_full(port, &authed_get(&token, "Range: bytes=10-5\r\n"));
        assert!(resp.status.contains("416"));
        assert_eq!(
            resp.headers.get("content-range").map(String::as_str),
            Some("bytes */16")
        );

        // Past-EOF range -> 416 (must NOT panic/underflow)
        let resp = send_request_full(port, &authed_get(&token, "Range: bytes=9999-\r\n"));
        assert!(resp.status.contains("416"));
        assert_eq!(
            resp.headers.get("content-range").map(String::as_str),
            Some("bytes */16")
        );

        // Garbage range -> 416
        let resp = send_request_full(port, &authed_get(&token, "Range: bytes=abc-def\r\n"));
        assert!(resp.status.contains("416"));

        // Multi-range -> downgrade cleanly to 200 OK
        let resp = send_request_full(port, &authed_get(&token, "Range: bytes=0-3, 10-12\r\n"));
        assert!(resp.status.contains("200"));
        assert_eq!(resp.body, b"0123456789ABCDEF");
    }

    #[test]
    fn test_parse_range_header_unit_cases() {
        assert_eq!(
            parse_range_header("bytes=0-0", 10),
            RangeResult::Partial { start: 0, end: 0 }
        );
        assert_eq!(
            parse_range_header("bytes=5-999", 10),
            RangeResult::Partial { start: 5, end: 9 }
        );
        assert_eq!(
            parse_range_header("bytes=9-", 10),
            RangeResult::Partial { start: 9, end: 9 }
        );
        assert_eq!(
            parse_range_header("bytes=10-", 10),
            RangeResult::Unsatisfiable
        );
        assert_eq!(
            parse_range_header("bytes=-4", 10),
            RangeResult::Partial { start: 6, end: 9 }
        );
        assert_eq!(
            parse_range_header("bytes=-100", 10),
            RangeResult::Partial { start: 0, end: 9 }
        );
        assert_eq!(
            parse_range_header("bytes=-0", 10),
            RangeResult::Unsatisfiable
        );
        assert_eq!(
            parse_range_header("bytes=-", 10),
            RangeResult::Unsatisfiable
        );
        assert_eq!(
            parse_range_header("bytes=8-3", 10),
            RangeResult::Unsatisfiable
        );
        assert_eq!(parse_range_header("bytes=0-1, 4-5", 10), RangeResult::Full);
        assert_eq!(parse_range_header("items=0-4", 10), RangeResult::Full);
        assert_eq!(
            parse_range_header("bytes=0-0", 0),
            RangeResult::Unsatisfiable
        );
    }

    #[test]
    fn test_video_server_head_request_and_head_errors_have_no_body() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"test content").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();
        let token = server.token().to_string();

        // HEAD 200 has no body
        let resp = send_request_full(
            port,
            &format!("HEAD /{}/video HTTP/1.1\r\nHost: localhost\r\n\r\n", token),
        );
        assert!(resp.status.contains("200"));
        assert!(resp.body.is_empty());

        // HEAD 403 has no body
        let resp = send_request_full(port, "HEAD /bad/video HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp.status.contains("403"));
        assert!(resp.body.is_empty());

        // HEAD 404 has no body
        server
            .start(PathBuf::from("/nonexistent/video.mp4"))
            .unwrap();
        let resp = send_request_full(
            port,
            &format!("HEAD /{}/video HTTP/1.1\r\nHost: localhost\r\n\r\n", token),
        );
        assert!(resp.status.contains("404"));
        assert!(resp.body.is_empty());
    }

    #[test]
    fn test_video_server_file_not_found() {
        let mut server = VideoServer::new();
        let fake_path = PathBuf::from("/nonexistent/video.mp4");
        let port = server.start(fake_path).unwrap();

        let resp = send_request_full(port, &authed_get(server.token(), ""));
        assert!(resp.status.contains("404"));
        assert!(String::from_utf8_lossy(&resp.body).contains("not found"));
    }

    #[test]
    fn test_video_server_empty_file() {
        let temp_file = NamedTempFile::new().unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();

        let resp = send_request_full(port, &authed_get(server.token(), ""));
        assert!(resp.status.contains("400"));
    }

    #[test]
    fn test_video_server_reuse_port() {
        let temp_file1 = NamedTempFile::new().unwrap();
        std::fs::write(temp_file1.path(), b"video1").unwrap();

        let temp_file2 = NamedTempFile::new().unwrap();
        std::fs::write(temp_file2.path(), b"video2").unwrap();

        let mut server = VideoServer::new();
        let port1 = server.start(temp_file1.path().to_path_buf()).unwrap();
        let port2 = server.start(temp_file2.path().to_path_buf()).unwrap();
        assert_eq!(port1, port2);

        let resp = send_request_full(port2, &authed_get(server.token(), ""));
        assert!(resp.status.contains("200"));
        assert_eq!(resp.body, b"video2");
    }

    #[test]
    fn test_video_server_method_not_allowed() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"test").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();

        let req = format!(
            "POST /{}/video HTTP/1.1\r\nHost: localhost\r\n\r\n",
            server.token()
        );
        let resp = send_request_full(port, &req);
        assert!(resp.status.contains("405"));
    }

    #[test]
    fn test_video_server_invalid_request_line_and_eof_mid_headers() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"test").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();

        // Malformed request line
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(b"INVALID\r\n\r\n").unwrap();
        stream.flush().unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        assert!(buf.is_empty());

        // EOF mid-headers (no terminating blank line) must NOT serve 200 OK
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .write_all(
                format!(
                    "GET /{}/video HTTP/1.1\r\nHost: localhost\r\n",
                    server.token()
                )
                .as_bytes(),
            )
            .unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        assert!(
            buf.is_empty(),
            "EOF mid-headers should close without sending 200 OK, got: {:?}",
            String::from_utf8_lossy(&buf)
        );
    }

    #[test]
    fn test_video_server_different_mime_types() {
        let temp_dir = tempfile::tempdir().unwrap();

        let formats = vec![
            ("video.mp4", "video/mp4"),
            ("VIDEO.MP4", "video/mp4"),
            ("video.m4v", "video/mp4"),
            ("video.webm", "video/webm"),
            ("VIDEO.WEBM", "video/webm"),
            ("video.ogg", "video/ogg"),
            ("video.ogv", "video/ogg"),
            ("video.mkv", "video/x-matroska"),
            ("video.avi", "video/x-msvideo"),
            ("video.mov", "video/quicktime"),
            ("CLIP.MOV", "video/quicktime"),
            ("video.ts", "video/mp2t"),
            ("video.xyz", "application/octet-stream"),
        ];

        for (filename, expected_mime) in formats {
            let video_file = temp_dir.path().join(filename);
            std::fs::write(&video_file, b"test video").unwrap();

            let mut server = VideoServer::new();
            let port = server.start(video_file).unwrap();

            let resp = send_request_full(port, &authed_get(server.token(), ""));
            assert!(resp.status.contains("200"), "Failed for {}", filename);
            assert_eq!(
                resp.headers.get("content-type").map(String::as_str),
                Some(expected_mime),
                "Wrong Content-Type for {}",
                filename
            );
            assert_eq!(resp.body, b"test video");
        }
    }

    #[test]
    fn test_video_server_range_request_open_ended() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"0123456789ABCDEF").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();

        let resp = send_request_full(port, &authed_get(server.token(), "Range: bytes=5-\r\n"));
        assert!(resp.status.contains("206"));
        assert_eq!(resp.body, b"56789ABCDEF");
    }

    #[test]
    fn test_video_server_invalid_range_header() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"0123456789ABCDEF").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();

        let resp = send_request_full(port, &authed_get(server.token(), "Range: items=0-4\r\n"));
        assert!(resp.status.contains("200"));
        assert_eq!(resp.body, b"0123456789ABCDEF");
    }

    #[test]
    fn test_video_server_multiple_requests() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"test content").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();

        for _ in 0..3 {
            let resp = send_request_full(port, &authed_get(server.token(), ""));
            assert!(resp.status.contains("200"));
            assert_eq!(resp.body, b"test content");
        }
    }

    #[test]
    fn test_video_server_large_file() {
        let temp_file = NamedTempFile::new().unwrap();

        let large_content = vec![b'x'; 1024 * 1024];
        std::fs::write(temp_file.path(), &large_content).unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();

        let resp = send_request_full(port, &authed_get(server.token(), "Range: bytes=0-999\r\n"));
        assert!(resp.status.contains("206"));
        assert_eq!(resp.body.len(), 1000);
    }

    #[test]
    fn test_video_server_delete_request() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"test").unwrap();

        let mut server = VideoServer::new();
        let port = server.start(temp_file.path().to_path_buf()).unwrap();

        let req = format!(
            "DELETE /{}/video HTTP/1.1\r\nHost: localhost\r\n\r\n",
            server.token()
        );
        let resp = send_request_full(port, &req);
        assert!(resp.status.contains("405"));
    }

    #[test]
    fn test_video_server_drop_stops_listener() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), b"test").unwrap();

        let port = {
            let mut server = VideoServer::new();
            let port = server.start(temp_file.path().to_path_buf()).unwrap();
            let resp = send_request_full(port, &authed_get(server.token(), ""));
            assert!(resp.status.contains("200"));
            port
        }; // server dropped here — listener + accept thread must shut down

        // Connecting after Drop should fail with connection refused
        let connect_result = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_millis(200),
        );
        assert!(
            connect_result.is_err(),
            "listener should be closed after VideoServer is dropped"
        );
    }
}
