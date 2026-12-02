//! Embedded HTTP/1.1 Range + `WebDAV` server for zero-download network file sharing.
//!
//! Each shared file or directory is backed by a [`ShareGrant`] carrying a
//! canonicalized root path, an access mode (`ReadOnly` vs `ReadWrite`), a
//! high-entropy bearer token embedded in the URL path (`/s/<id>/<token>/...`),
//! and optional expiry/revocation state.
//!
//! Security invariants:
//! - Every request path is percent-decoded and verified to stay strictly inside
//!   the grant's canonicalized root (preventing `..` and symlink escape).
//! - Write methods (`PUT`, `DELETE`, `MKCOL`, `MOVE`, `COPY`, `LOCK`, `PROPPATCH`)
//!   are rejected with `403 Forbidden` unless `read_write == true`.
//! - Revoking or expiring a grant immediately rejects subsequent requests with
//!   `410 Gone`.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::RwLock;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// Maximum HTTP request header block accepted per connection (64 KiB).
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Streaming buffer size used for HTTP GET/Range and PUT bodies (64 KiB).
const STREAM_BUF_BYTES: usize = 64 * 1024;

/// Active share grant registered with [`ShareRegistry`].
#[derive(Clone, Debug)]
pub struct ShareGrant {
    /// Stable share identifier (`shr:<uuid>`).
    pub share_id: String,
    /// High-entropy secret token embedded in the share URL path.
    pub token: String,
    /// Canonicalized local file or directory path.
    pub canonical_root: PathBuf,
    /// Human-readable name advertised in URLs and listings.
    pub display_name: String,
    /// Whether `canonical_root` is a directory (`true`) or single file (`false`).
    pub is_dir: bool,
    /// Whether mutating `WebDAV` methods (`PUT`, `MKCOL`, `DELETE`, `MOVE`, `COPY`) are allowed.
    pub read_write: bool,
    /// Optional expiration timestamp in Unix epoch milliseconds.
    pub expires_at: Option<i64>,
    /// True once revoked by the owner.
    pub revoked: bool,
}

/// An active serverless P2P screen-sharing session grant.
#[derive(Clone, Debug)]
pub struct ScreenGrant {
    /// Stable session identifier (`scr:<uuid>`).
    pub session_id: String,
    /// Random capability token embedded in the direct P2P frame URL.
    pub token: String,
    /// Optional expiration timestamp in Unix epoch milliseconds.
    pub expires_at: Option<i64>,
    /// True once stopped/revoked by either peer.
    pub revoked: bool,
}

#[derive(Default)]
struct CachedScreenFrame {
    valid_until: Option<std::time::Instant>,
    jpeg_bytes: Vec<u8>,
}

/// Thread-safe registry of live share & screen grants shared between [`ShareServer`] and callers.
#[derive(Clone, Default)]
pub struct ShareRegistry {
    grants: Arc<RwLock<HashMap<String, ShareGrant>>>,
    screens: Arc<RwLock<HashMap<String, ScreenGrant>>>,
    screen_cache: Arc<RwLock<CachedScreenFrame>>,
}

impl ShareRegistry {
    /// Creates an empty share registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or updates a share grant.
    pub fn register(&self, grant: ShareGrant) {
        self.grants.write().insert(grant.share_id.clone(), grant);
    }

    /// Immediately marks `share_id` as revoked so all subsequent requests fail.
    pub fn revoke(&self, share_id: &str) {
        if let Some(grant) = self.grants.write().get_mut(share_id) {
            grant.revoked = true;
        }
    }

    /// Updates read-write permission on an existing grant.
    pub fn set_read_write(&self, share_id: &str, read_write: bool) {
        if let Some(grant) = self.grants.write().get_mut(share_id) {
            grant.read_write = read_write;
        }
    }

    /// Registers a serverless direct P2P screen-sharing grant.
    pub fn register_screen(&self, grant: ScreenGrant) {
        self.screens.write().insert(grant.session_id.clone(), grant);
    }

    /// Immediately revokes a screen-sharing session (`410 Gone` on subsequent frame fetches).
    pub fn revoke_screen(&self, session_id: &str) {
        if let Some(grant) = self.screens.write().get_mut(session_id) {
            grant.revoked = true;
        }
    }

    fn lookup(&self, share_id: &str) -> Option<ShareGrant> {
        self.grants.read().get(share_id).cloned()
    }

    fn lookup_screen(&self, session_id: &str) -> Option<ScreenGrant> {
        self.screens.read().get(session_id).cloned()
    }
}

/// Running handle for the embedded HTTP Range + `WebDAV` server.
pub struct ShareServer {
    port: u16,
    registry: ShareRegistry,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl ShareServer {
    /// Binds and spawns the embedded share server on the current Tokio runtime.
    ///
    /// Pass `port = 0` to let the OS choose an available ephemeral port.
    ///
    /// # Errors
    /// Returns an `std::io::Error` if binding `0.0.0.0:<port>` fails.
    pub async fn start(port: u16, registry: ShareRegistry) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", port)).await?;
        let bound_port = listener.local_addr()?.port();
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let reg = registry.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        break;
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            continue;
                        };
                        let reg_conn = reg.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, reg_conn).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            port: bound_port,
            registry,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    /// Returns the actual bound TCP port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Returns a clone of the underlying [`ShareRegistry`].
    #[must_use]
    pub fn registry(&self) -> ShareRegistry {
        self.registry.clone()
    }

    /// Gracefully stops accepting new connections.
    pub fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for ShareServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Reads the optional `MANIS_POCKET_SHARE_PORT` environment variable (defaults to `0`, ephemeral).
#[must_use]
pub fn configured_share_port() -> u16 {
    std::env::var("MANIS_POCKET_SHARE_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Builds a share URL for `host` and `port` pointing to either a single file or a `WebDAV` directory root.
#[must_use]
pub fn build_share_url(
    host: &str,
    port: u16,
    share_id: &str,
    token: &str,
    display_name: &str,
    is_dir: bool,
) -> String {
    let encoded_id = percent_encode_segment(share_id);
    let encoded_tok = percent_encode_segment(token);
    if is_dir {
        format!("http://{host}:{port}/s/{encoded_id}/{encoded_tok}/")
    } else {
        let encoded_name = percent_encode_segment(display_name);
        format!("http://{host}:{port}/s/{encoded_id}/{encoded_tok}/{encoded_name}")
    }
}

/// Builds a direct P2P screen-sharing frame URL (zero intermediate server).
#[must_use]
pub fn build_screen_url(host: &str, port: u16, session_id: &str, token: &str) -> String {
    let encoded_id = percent_encode_segment(session_id);
    let encoded_tok = percent_encode_segment(token);
    format!("http://{host}:{port}/screen/{encoded_id}/{encoded_tok}/frame.jpg")
}

struct ParsedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}

async fn handle_connection(stream: TcpStream, registry: ShareRegistry) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream);

    let Some(req) = read_request_head(&mut reader).await? else {
        return Ok(());
    };

    if req
        .headers
        .get("expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await?;
        reader.get_mut().flush().await?;
    }

    if let Some((session_id, token, action)) = parse_screen_route(&req.path) {
        return handle_screen_request(
            reader.get_mut(),
            &req,
            &registry,
            &session_id,
            &token,
            &action,
        )
        .await;
    }

    let Some((share_id, token, rel_segments)) = parse_share_route(&req.path) else {
        return write_simple_response(reader.get_mut(), 404, "Not Found", "Not Found").await;
    };

    let Some(grant) = registry.lookup(&share_id) else {
        return write_simple_response(reader.get_mut(), 403, "Forbidden", "Forbidden").await;
    };
    if !ct_eq(grant.token.as_bytes(), token.as_bytes()) {
        return write_simple_response(reader.get_mut(), 403, "Forbidden", "Forbidden").await;
    }
    if grant.revoked || is_expired(grant.expires_at) {
        return write_simple_response(reader.get_mut(), 410, "Gone", "Share has been revoked")
            .await;
    }

    dispatch_request(&mut reader, &req, &grant, &rel_segments).await
}

fn parse_screen_route(path: &str) -> Option<(String, String, String)> {
    let stripped = path.strip_prefix("/screen/")?;
    let mut parts = stripped.split('/').filter(|s| !s.is_empty());
    let session_id = percent_decode(parts.next()?)?;
    let token = percent_decode(parts.next()?)?;
    let action = parts.next().unwrap_or("frame.jpg").to_string();
    if session_id.is_empty() || token.is_empty() {
        return None;
    }
    Some((session_id, token, action))
}

async fn handle_screen_request(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    registry: &ShareRegistry,
    session_id: &str,
    token: &str,
    action: &str,
) -> std::io::Result<()> {
    let Some(grant) = registry.lookup_screen(session_id) else {
        return write_simple_response(stream, 403, "Forbidden", "Forbidden").await;
    };
    if !ct_eq(grant.token.as_bytes(), token.as_bytes()) {
        return write_simple_response(stream, 403, "Forbidden", "Forbidden").await;
    }
    if grant.revoked || is_expired(grant.expires_at) {
        return write_simple_response(stream, 410, "Gone", "Screen session stopped").await;
    }
    if req.method != "GET" && req.method != "HEAD" {
        return write_simple_response(stream, 405, "Method Not Allowed", "Method Not Allowed")
            .await;
    }
    if action != "frame.jpg" {
        return write_simple_response(stream, 404, "Not Found", "Not Found").await;
    }

    // Reuse freshly captured frame within 120ms to avoid redundant captures.
    let cached = {
        let guard = registry.screen_cache.read();
        if guard
            .valid_until
            .is_some_and(|until| std::time::Instant::now() < until)
            && !guard.jpeg_bytes.is_empty()
        {
            Some(guard.jpeg_bytes.clone())
        } else {
            None
        }
    };

    let bytes = if let Some(hit) = cached {
        hit
    } else {
        let fresh = match tokio::task::spawn_blocking(capture_screen_jpeg).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(err)) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                return write_simple_response(
                    stream,
                    403,
                    "Forbidden",
                    "Host Screen Recording permission required",
                )
                .await;
            }
            _ => {
                return write_simple_response(
                    stream,
                    503,
                    "Service Unavailable",
                    "Screen capture unavailable on host",
                )
                .await;
            }
        };
        {
            let mut guard = registry.screen_cache.write();
            guard.valid_until =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(120));
            guard.jpeg_bytes.clone_from(&fresh);
        }
        fresh
    };

    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: image/jpeg\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(header.as_bytes()).await?;
    if req.method != "HEAD" {
        stream.write_all(&bytes).await?;
    }
    stream.flush().await
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn ensure_macos_screen_capture_permission() -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    static PROMPTED_ONCE: AtomicBool = AtomicBool::new(false);

    if unsafe { CGPreflightScreenCaptureAccess() } {
        return true;
    }
    // Prompt at most once per process lifetime so remote frame polling never
    // spawns `/usr/sbin/screencapture` in a loop and floods macOS dialogs.
    if !PROMPTED_ONCE.swap(true, Ordering::SeqCst) {
        let _ = unsafe { CGRequestScreenCaptureAccess() };
    }
    false
}

fn capture_screen_jpeg() -> std::io::Result<Vec<u8>> {
    #[cfg(target_os = "macos")]
    {
        if !ensure_macos_screen_capture_permission() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "macOS Screen Recording permission not granted",
            ));
        }
        let tmp = std::env::temp_dir().join(format!("manis-screen-{}.jpg", uuid::Uuid::new_v4()));
        let status = std::process::Command::new("/usr/sbin/screencapture")
            .args(["-x", "-t", "jpg", "-C"])
            .arg(&tmp)
            .status()?;
        if !status.success() {
            let _ = std::fs::remove_file(&tmp);
            return Err(std::io::Error::other("screencapture failed"));
        }
        let data = std::fs::read(&tmp);
        let _ = std::fs::remove_file(&tmp);
        data
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(output) = std::process::Command::new("grim")
            .args(["-t", "jpeg", "-q", "68", "-"])
            .output()
            && output.status.success()
            && !output.stdout.is_empty()
        {
            return Ok(output.stdout);
        }
        let tmp = std::env::temp_dir().join(format!("manis-screen-{}.jpg", uuid::Uuid::new_v4()));
        let status = std::process::Command::new("scrot")
            .args(["-z", "-q", "68"])
            .arg(&tmp)
            .status()?;
        if !status.success() {
            let _ = std::fs::remove_file(&tmp);
            return Err(std::io::Error::other("screen capture failed"));
        }
        let data = std::fs::read(&tmp);
        let _ = std::fs::remove_file(&tmp);
        data
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let tmp = std::env::temp_dir().join(format!("manis-screen-{}.jpg", uuid::Uuid::new_v4()));
        let escaped_path = tmp.to_string_lossy().replace('\'', "''");
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             Add-Type -AssemblyName System.Drawing; \
             $b = [System.Windows.Forms.SystemInformation]::VirtualScreen; \
             $bmp = New-Object System.Drawing.Bitmap($b.Width, $b.Height); \
             $g = [System.Drawing.Graphics]::FromImage($bmp); \
             $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size); \
             $bmp.Save('{escaped_path}', [System.Drawing.Imaging.ImageFormat]::Jpeg); \
             $g.Dispose(); $bmp.Dispose()"
        );
        let status = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
        if !status.success() {
            let _ = std::fs::remove_file(&tmp);
            return Err(std::io::Error::other("Windows screen capture failed"));
        }
        let data = std::fs::read(&tmp);
        let _ = std::fs::remove_file(&tmp);
        data
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "screen capture not supported on this platform",
        ))
    }
}

async fn dispatch_request(
    reader: &mut BufReader<TcpStream>,
    req: &ParsedRequest,
    grant: &ShareGrant,
    rel_segments: &[String],
) -> std::io::Result<()> {
    match req.method.as_str() {
        "OPTIONS" => handle_options(reader.get_mut(), grant).await,
        "GET" => handle_get_or_head(reader.get_mut(), req, grant, rel_segments, false).await,
        "HEAD" => handle_get_or_head(reader.get_mut(), req, grant, rel_segments, true).await,
        "PROPFIND" => handle_propfind(reader, req, grant, rel_segments).await,
        "PUT" => handle_put(reader, req, grant, rel_segments).await,
        "MKCOL" => handle_mkcol(reader.get_mut(), grant, rel_segments).await,
        "DELETE" => handle_delete(reader.get_mut(), grant, rel_segments).await,
        "MOVE" => handle_move_or_copy(reader.get_mut(), req, grant, rel_segments, true).await,
        "COPY" => handle_move_or_copy(reader.get_mut(), req, grant, rel_segments, false).await,
        "LOCK" => handle_lock(reader, req, grant).await,
        "UNLOCK" => {
            if !grant.read_write {
                return write_simple_response(
                    reader.get_mut(),
                    403,
                    "Forbidden",
                    "Read-only share",
                )
                .await;
            }
            write_empty_response(reader.get_mut(), 204, "No Content", &[]).await
        }
        "PROPPATCH" => handle_proppatch(reader, req, grant).await,
        _ => {
            write_simple_response(
                reader.get_mut(),
                405,
                "Method Not Allowed",
                "Method Not Allowed",
            )
            .await
        }
    }
}

async fn read_request_head(
    reader: &mut BufReader<TcpStream>,
) -> std::io::Result<Option<ParsedRequest>> {
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).await?;
    if n == 0 {
        return Ok(None);
    }
    let mut total_bytes = n;
    let mut parts = request_line
        .trim_end_matches(['\r', '\n'])
        .split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(None);
    };
    let Some(raw_target) = parts.next() else {
        return Ok(None);
    };
    let path = strip_query_and_authority(raw_target).to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await?;
        if read == 0 {
            break;
        }
        total_bytes += read;
        if total_bytes > MAX_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request headers too large",
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    Ok(Some(ParsedRequest {
        method: method.to_ascii_uppercase(),
        path,
        headers,
    }))
}

async fn handle_options(stream: &mut TcpStream, grant: &ShareGrant) -> std::io::Result<()> {
    let allow = if grant.read_write {
        "OPTIONS, GET, HEAD, PROPFIND, PUT, DELETE, MKCOL, MOVE, COPY, LOCK, UNLOCK, PROPPATCH"
    } else {
        "OPTIONS, GET, HEAD, PROPFIND"
    };
    let dav = if grant.read_write { "1, 2" } else { "1" };
    write_empty_response(
        stream,
        200,
        "OK",
        &[
            ("Allow", allow),
            ("DAV", dav),
            ("MS-Author-Via", "DAV"),
            ("Accept-Ranges", "bytes"),
        ],
    )
    .await
}

async fn handle_get_or_head(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    grant: &ShareGrant,
    rel_segments: &[String],
    head_only: bool,
) -> std::io::Result<()> {
    let target = match resolve_existing_path(grant, rel_segments) {
        Ok(path) => path,
        Err(status) => {
            return write_status_error(stream, status).await;
        }
    };

    let Ok(meta) = tokio::fs::metadata(&target).await else {
        return write_status_error(stream, 404).await;
    };

    if meta.is_dir() {
        let html = render_directory_html(grant, rel_segments, &target);
        let bytes = html.as_bytes();
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        stream.write_all(header.as_bytes()).await?;
        if !head_only {
            stream.write_all(bytes).await?;
        }
        return stream.flush().await;
    }

    let total_len = meta.len();
    let content_type = guess_mime_type(&target);
    let etag = compute_etag(&meta);

    let (status_line, start, length, extra_range_header) = if let Some(range_hdr) =
        req.headers.get("range")
    {
        if let Some((s, e)) = parse_byte_range(range_hdr, total_len) {
            let len = e - s + 1;
            (
                "HTTP/1.1 206 Partial Content",
                s,
                len,
                Some(format!("Content-Range: bytes {s}-{e}/{total_len}\r\n")),
            )
        } else {
            let resp = format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total_len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).await?;
            return stream.flush().await;
        }
    } else {
        ("HTTP/1.1 200 OK", 0, total_len, None)
    };

    let range_part = extra_range_header.as_deref().unwrap_or("");
    let header = format!(
        "{status_line}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {length}\r\n\
         Accept-Ranges: bytes\r\n\
         ETag: {etag}\r\n\
         {range_part}\
         Connection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes()).await?;

    if !head_only && length > 0 {
        let mut file = tokio::fs::File::open(&target).await?;
        if start > 0 {
            use tokio::io::AsyncSeekExt;
            file.seek(std::io::SeekFrom::Start(start)).await?;
        }
        stream_exact_bytes(&mut file, stream, length).await?;
    }
    stream.flush().await
}

async fn handle_propfind(
    reader: &mut BufReader<TcpStream>,
    req: &ParsedRequest,
    grant: &ShareGrant,
    rel_segments: &[String],
) -> std::io::Result<()> {
    drain_small_body(reader, req).await?;

    let target = match resolve_existing_path(grant, rel_segments) {
        Ok(path) => path,
        Err(status) => return write_status_error(reader.get_mut(), status).await,
    };
    let Ok(meta) = tokio::fs::metadata(&target).await else {
        return write_status_error(reader.get_mut(), 404).await;
    };

    let depth_one = req.headers.get("depth").is_none_or(|d| d.trim() != "0");

    let base_href = format_share_href(grant, rel_segments, meta.is_dir());
    let mut xml =
        String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">");
    let self_name = rel_segments
        .last()
        .cloned()
        .unwrap_or_else(|| grant.display_name.clone());
    append_dav_response(&mut xml, &base_href, &self_name, &target, &meta);

    if meta.is_dir()
        && depth_one
        && let Ok(mut entries) = tokio::fs::read_dir(&target).await
    {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let child_path = entry.path();
            // Reject any symlink child that escapes the canonical share root.
            let Ok(canonical_child) = std::fs::canonicalize(&child_path) else {
                continue;
            };
            if !canonical_child.starts_with(&grant.canonical_root) {
                continue;
            }
            let Ok(child_meta) = tokio::fs::metadata(&canonical_child).await else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(".manis-put-") {
                continue;
            }
            let mut child_segments = rel_segments.to_vec();
            child_segments.push(name.clone());
            let href = format_share_href(grant, &child_segments, child_meta.is_dir());
            append_dav_response(&mut xml, &href, &name, &canonical_child, &child_meta);
        }
    }

    xml.push_str("</D:multistatus>");
    let bytes = xml.as_bytes();
    let header = format!(
        "HTTP/1.1 207 Multi-Status\r\n\
         Content-Type: application/xml; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        bytes.len()
    );
    reader.get_mut().write_all(header.as_bytes()).await?;
    reader.get_mut().write_all(bytes).await?;
    reader.get_mut().flush().await
}

async fn handle_put(
    reader: &mut BufReader<TcpStream>,
    req: &ParsedRequest,
    grant: &ShareGrant,
    rel_segments: &[String],
) -> std::io::Result<()> {
    if !grant.read_write {
        return write_simple_response(reader.get_mut(), 403, "Forbidden", "Read-only share").await;
    }

    let target = match resolve_writable_path(grant, rel_segments) {
        Ok(path) => path,
        Err(status) => return write_status_error(reader.get_mut(), status).await,
    };
    if target.is_dir() {
        return write_status_error(reader.get_mut(), 405).await;
    }
    let existed = target.exists();
    let Some(parent) = target.parent() else {
        return write_status_error(reader.get_mut(), 403).await;
    };

    let tmp_path = parent.join(format!(".manis-put-{}.tmp", uuid::Uuid::new_v4()));
    let Ok(mut tmp_file) = tokio::fs::File::create(&tmp_path).await else {
        return write_status_error(reader.get_mut(), 500).await;
    };

    let is_chunked = req
        .headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let write_res = if is_chunked {
        copy_chunked_body(reader, &mut tmp_file).await
    } else if let Some(len) = req
        .headers
        .get("content-length")
        .and_then(|v| v.parse::<u64>().ok())
    {
        copy_fixed_body(reader, &mut tmp_file, len).await
    } else {
        Ok(())
    };

    if write_res.is_err() {
        drop(tmp_file);
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return write_status_error(reader.get_mut(), 400).await;
    }

    if tmp_file.flush().await.is_err() {
        drop(tmp_file);
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return write_status_error(reader.get_mut(), 500).await;
    }
    drop(tmp_file);

    if tokio::fs::rename(&tmp_path, &target).await.is_err() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return write_status_error(reader.get_mut(), 500).await;
    }

    if existed {
        write_empty_response(reader.get_mut(), 204, "No Content", &[]).await
    } else {
        write_empty_response(reader.get_mut(), 201, "Created", &[]).await
    }
}

async fn handle_mkcol(
    stream: &mut TcpStream,
    grant: &ShareGrant,
    rel_segments: &[String],
) -> std::io::Result<()> {
    if !grant.read_write || !grant.is_dir {
        return write_simple_response(stream, 403, "Forbidden", "Forbidden").await;
    }
    let target = match resolve_writable_path(grant, rel_segments) {
        Ok(path) => path,
        Err(status) => return write_status_error(stream, status).await,
    };
    if target.exists() {
        return write_status_error(stream, 405).await;
    }
    match tokio::fs::create_dir(&target).await {
        Ok(()) => write_empty_response(stream, 201, "Created", &[]).await,
        Err(_) => write_status_error(stream, 409).await,
    }
}

async fn handle_delete(
    stream: &mut TcpStream,
    grant: &ShareGrant,
    rel_segments: &[String],
) -> std::io::Result<()> {
    if !grant.read_write {
        return write_simple_response(stream, 403, "Forbidden", "Read-only share").await;
    }
    let target = match resolve_existing_path(grant, rel_segments) {
        Ok(path) => path,
        Err(status) => return write_status_error(stream, status).await,
    };
    // Never allow deleting the shared root itself.
    if target == grant.canonical_root {
        return write_simple_response(stream, 403, "Forbidden", "Cannot delete share root").await;
    }
    let res = if target.is_dir() {
        tokio::fs::remove_dir_all(&target).await
    } else {
        tokio::fs::remove_file(&target).await
    };
    match res {
        Ok(()) => write_empty_response(stream, 204, "No Content", &[]).await,
        Err(_) => write_status_error(stream, 500).await,
    }
}

async fn handle_move_or_copy(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    grant: &ShareGrant,
    rel_segments: &[String],
    is_move: bool,
) -> std::io::Result<()> {
    if !grant.read_write || !grant.is_dir {
        return write_simple_response(stream, 403, "Forbidden", "Forbidden").await;
    }
    let Some(raw_dest) = req.headers.get("destination") else {
        return write_status_error(stream, 400).await;
    };
    let dest_path_str = strip_query_and_authority(raw_dest);
    let Some((dest_share, dest_tok, dest_segs)) = parse_share_route(dest_path_str) else {
        return write_status_error(stream, 403).await;
    };
    if dest_share != grant.share_id || !ct_eq(grant.token.as_bytes(), dest_tok.as_bytes()) {
        return write_status_error(stream, 403).await;
    }

    let src = match resolve_existing_path(grant, rel_segments) {
        Ok(path) => path,
        Err(status) => return write_status_error(stream, status).await,
    };
    if src == grant.canonical_root {
        return write_status_error(stream, 403).await;
    }
    let dst = match resolve_writable_path(grant, &dest_segs) {
        Ok(path) => path,
        Err(status) => return write_status_error(stream, status).await,
    };
    let existed = dst.exists();
    let op = if is_move {
        tokio::fs::rename(&src, &dst).await
    } else if src.is_file() {
        tokio::fs::copy(&src, &dst).await.map(|_| ())
    } else {
        return write_status_error(stream, 405).await;
    };
    match op {
        Ok(()) if existed => write_empty_response(stream, 204, "No Content", &[]).await,
        Ok(()) => write_empty_response(stream, 201, "Created", &[]).await,
        Err(_) => write_status_error(stream, 500).await,
    }
}

async fn handle_lock(
    reader: &mut BufReader<TcpStream>,
    req: &ParsedRequest,
    grant: &ShareGrant,
) -> std::io::Result<()> {
    drain_small_body(reader, req).await?;
    if !grant.read_write {
        return write_simple_response(reader.get_mut(), 403, "Forbidden", "Read-only share").await;
    }
    let lock_token = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:prop xmlns:D=\"DAV:\"><D:lockdiscovery><D:activelock>\
         <D:locktype><D:write/></D:locktype>\
         <D:lockscope><D:exclusive/></D:lockscope>\
         <D:depth>0</D:depth>\
         <D:timeout>Second-600</D:timeout>\
         <D:locktoken><D:href>{lock_token}</D:href></D:locktoken>\
         </D:activelock></D:lockdiscovery></D:prop>"
    );
    let bytes = xml.as_bytes();
    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: application/xml; charset=utf-8\r\n\
         Lock-Token: <{lock_token}>\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        bytes.len()
    );
    reader.get_mut().write_all(header.as_bytes()).await?;
    reader.get_mut().write_all(bytes).await?;
    reader.get_mut().flush().await
}

async fn handle_proppatch(
    reader: &mut BufReader<TcpStream>,
    req: &ParsedRequest,
    grant: &ShareGrant,
) -> std::io::Result<()> {
    drain_small_body(reader, req).await?;
    if !grant.read_write {
        return write_simple_response(reader.get_mut(), 403, "Forbidden", "Read-only share").await;
    }
    let href = xml_escape(&req.path);
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:multistatus xmlns:D=\"DAV:\"><D:response>\
         <D:href>{href}</D:href>\
         <D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat>\
         </D:response></D:multistatus>"
    );
    let bytes = xml.as_bytes();
    let header = format!(
        "HTTP/1.1 207 Multi-Status\r\n\
         Content-Type: application/xml; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        bytes.len()
    );
    reader.get_mut().write_all(header.as_bytes()).await?;
    reader.get_mut().write_all(bytes).await?;
    reader.get_mut().flush().await
}

async fn drain_small_body(
    reader: &mut BufReader<TcpStream>,
    req: &ParsedRequest,
) -> std::io::Result<()> {
    let Some(len) = req
        .headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    else {
        return Ok(());
    };
    let mut remaining = len.min(MAX_HEADER_BYTES);
    let mut buf = [0u8; 4096];
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        let n = reader.read(&mut buf[..to_read]).await?;
        if n == 0 {
            break;
        }
        remaining -= n;
    }
    Ok(())
}

async fn stream_exact_bytes(
    file: &mut tokio::fs::File,
    stream: &mut TcpStream,
    mut remaining: u64,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    while remaining > 0 {
        let chunk_len = usize::try_from(remaining).unwrap_or(STREAM_BUF_BYTES);
        let to_read = chunk_len.min(buf.len());
        let n = file.read(&mut buf[..to_read]).await?;
        if n == 0 {
            break;
        }
        stream.write_all(&buf[..n]).await?;
        remaining -= n as u64;
    }
    Ok(())
}

async fn copy_fixed_body<R: AsyncRead + Unpin>(
    reader: &mut R,
    file: &mut tokio::fs::File,
    mut remaining: u64,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    while remaining > 0 {
        let chunk_len = usize::try_from(remaining).unwrap_or(STREAM_BUF_BYTES);
        let to_read = chunk_len.min(buf.len());
        let n = reader.read(&mut buf[..to_read]).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated PUT body",
            ));
        }
        file.write_all(&buf[..n]).await?;
        remaining -= n as u64;
    }
    Ok(())
}

async fn copy_chunked_body(
    reader: &mut BufReader<TcpStream>,
    file: &mut tokio::fs::File,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated chunk header",
            ));
        }
        let hex_part = size_line.trim().split(';').next().unwrap_or("").trim();
        let mut chunk_remaining = u64::from_str_radix(hex_part, 16).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid chunk size")
        })?;
        if chunk_remaining == 0 {
            // Drain trailing CRLF / trailers.
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer).await;
            return Ok(());
        }
        while chunk_remaining > 0 {
            let chunk_len = usize::try_from(chunk_remaining).unwrap_or(STREAM_BUF_BYTES);
            let to_read = chunk_len.min(buf.len());
            let read = reader.read(&mut buf[..to_read]).await?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated chunk body",
                ));
            }
            file.write_all(&buf[..read]).await?;
            chunk_remaining -= read as u64;
        }
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).await?;
    }
}

async fn write_simple_response(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    body: &str,
) -> std::io::Result<()> {
    let bytes = body.as_bytes();
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.write_all(bytes).await?;
    stream.flush().await
}

async fn write_empty_response(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    extra_headers: &[(&str, &str)],
) -> std::io::Result<()> {
    let mut resp = format!("HTTP/1.1 {code} {reason}\r\n");
    for (k, v) in extra_headers {
        resp.push_str(k);
        resp.push_str(": ");
        resp.push_str(v);
        resp.push_str("\r\n");
    }
    resp.push_str("Content-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await
}

async fn write_status_error(stream: &mut TcpStream, code: u16) -> std::io::Result<()> {
    let reason = match code {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        410 => "Gone",
        _ => "Internal Server Error",
    };
    write_simple_response(stream, code, reason, reason).await
}

// ── Path resolution & security ────────────────────────────────────

/// Parses `/s/<share_id>/<token>[/<segment>...]` into `(share_id, token, rel_segments)`.
/// Rejects any traversal segment (`.` / `..` / NUL / backslash).
fn parse_share_route(path: &str) -> Option<(String, String, Vec<String>)> {
    let trimmed = path.trim_start_matches('/');
    let mut parts = trimmed.split('/');
    if parts.next()? != "s" {
        return None;
    }
    let share_id = percent_decode(parts.next()?)?;
    let token = percent_decode(parts.next()?)?;
    if share_id.is_empty() || token.is_empty() {
        return None;
    }
    let mut rel = Vec::new();
    for raw_seg in parts {
        if raw_seg.is_empty() {
            continue;
        }
        let seg = percent_decode(raw_seg)?;
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.contains('/')
            || seg.contains('\\')
            || seg.contains('\0')
        {
            return None;
        }
        rel.push(seg);
    }
    Some((share_id, token, rel))
}

/// Resolves an existing file or directory strictly inside `grant.canonical_root`.
fn resolve_existing_path(grant: &ShareGrant, rel_segments: &[String]) -> Result<PathBuf, u16> {
    let candidate = build_candidate_path(grant, rel_segments)?;
    let canonical = std::fs::canonicalize(&candidate).map_err(|_| 404u16)?;
    if !canonical.starts_with(&grant.canonical_root) {
        return Err(403);
    }
    Ok(canonical)
}

/// Resolves a writable path strictly inside `grant.canonical_root` (parent must exist and stay within root).
fn resolve_writable_path(grant: &ShareGrant, rel_segments: &[String]) -> Result<PathBuf, u16> {
    if !grant.is_dir {
        let candidate = build_candidate_path(grant, rel_segments)?;
        let canonical = std::fs::canonicalize(&candidate).map_err(|_| 404u16)?;
        if canonical != grant.canonical_root {
            return Err(403);
        }
        return Ok(canonical);
    }
    let Some((file_name, parent_segs)) = rel_segments.split_last() else {
        return Err(405);
    };
    let mut parent = grant.canonical_root.clone();
    for seg in parent_segs {
        parent.push(seg);
    }
    let canonical_parent = std::fs::canonicalize(&parent).map_err(|_| 409u16)?;
    if !canonical_parent.starts_with(&grant.canonical_root) {
        return Err(403);
    }
    let target = canonical_parent.join(file_name);
    if let Ok(sym_meta) = std::fs::symlink_metadata(&target)
        && sym_meta.file_type().is_symlink()
    {
        // Refuse writing through a symlink pointing outside the share root.
        let Ok(resolved) = std::fs::canonicalize(&target) else {
            return Err(403);
        };
        if !resolved.starts_with(&grant.canonical_root) {
            return Err(403);
        }
    }
    Ok(target)
}

fn build_candidate_path(grant: &ShareGrant, rel_segments: &[String]) -> Result<PathBuf, u16> {
    if !grant.is_dir {
        if rel_segments.is_empty()
            || (rel_segments.len() == 1 && rel_segments[0] == grant.display_name)
        {
            return Ok(grant.canonical_root.clone());
        }
        return Err(404);
    }
    let mut path = grant.canonical_root.clone();
    for seg in rel_segments {
        let p = Path::new(seg);
        let mut comps = p.components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(os)), None) => path.push(os),
            _ => return Err(400),
        }
    }
    Ok(path)
}

/// Parses an HTTP `Range: bytes=...` header into an inclusive `(start, end)` byte span.
#[must_use]
pub fn parse_byte_range(header: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    // Take the first range spec (standard for video/audio players).
    let first = spec.split(',').next()?.trim();
    let (start_str, end_str) = first.split_once('-')?;
    if start_str.is_empty() {
        let suffix: u64 = end_str.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }
    let start: u64 = start_str.trim().parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if end_str.trim().is_empty() {
        total_len - 1
    } else {
        let parsed: u64 = end_str.trim().parse().ok()?;
        if parsed < start {
            return None;
        }
        parsed.min(total_len - 1)
    };
    Some((start, end))
}

fn strip_query_and_authority(raw: &str) -> &str {
    let without_scheme = if let Some(idx) = raw.find("://") {
        let after = &raw[idx + 3..];
        after.find('/').map_or("/", |slash| &after[slash..])
    } else {
        raw
    };
    without_scheme.split('?').next().unwrap_or(without_scheme)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_expired(expires_at: Option<i64>) -> bool {
    let Some(exp) = expires_at else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    now >= exp
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_segment(input: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn format_share_href(grant: &ShareGrant, rel_segments: &[String], is_dir: bool) -> String {
    let mut href = format!(
        "/s/{}/{}",
        percent_encode_segment(&grant.share_id),
        percent_encode_segment(&grant.token)
    );
    for seg in rel_segments {
        href.push('/');
        href.push_str(&percent_encode_segment(seg));
    }
    if is_dir && !href.ends_with('/') {
        href.push('/');
    }
    href
}

fn append_dav_response(
    xml: &mut String,
    href: &str,
    display_name: &str,
    path: &Path,
    meta: &std::fs::Metadata,
) {
    use std::fmt::Write as _;
    let escaped_href = xml_escape(href);
    let escaped_name = xml_escape(display_name);
    let etag = xml_escape(&compute_etag(meta));
    let _ = write!(
        xml,
        "<D:response><D:href>{escaped_href}</D:href><D:propstat><D:prop>\
         <D:displayname>{escaped_name}</D:displayname>\
         <D:getetag>{etag}</D:getetag>"
    );
    if meta.is_dir() {
        xml.push_str("<D:resourcetype><D:collection/></D:resourcetype>");
    } else {
        let mime = guess_mime_type(path);
        let len = meta.len();
        let _ = write!(
            xml,
            "<D:resourcetype/>\
             <D:getcontentlength>{len}</D:getcontentlength>\
             <D:getcontenttype>{mime}</D:getcontenttype>"
        );
    }
    xml.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
}

fn render_directory_html(grant: &ShareGrant, rel_segments: &[String], dir: &Path) -> String {
    use std::fmt::Write as _;
    let title = xml_escape(&grant.display_name);
    let mode_badge = if grant.read_write {
        "可读写"
    } else {
        "只读"
    };
    let mut html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title>\
         <style>body{{font-family:-apple-system,sans-serif;max-width:720px;margin:32px auto;padding:0 16px;color:#1d1d1f}}\
         a{{color:#0a84ff;text-decoration:none}}li{{padding:6px 0;border-bottom:1px solid #eee}}</style></head>\
         <body><h2>{title} ({mode_badge})</h2><ul>"
    );
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut names: Vec<(String, bool)> = entries
            .flatten()
            .filter_map(|e| {
                let canonical = std::fs::canonicalize(e.path()).ok()?;
                if !canonical.starts_with(&grant.canonical_root) {
                    return None;
                }
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with(".manis-put-") {
                    return None;
                }
                Some((name, canonical.is_dir()))
            })
            .collect();
        names.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (name, is_dir) in names {
            let mut segs = rel_segments.to_vec();
            segs.push(name.clone());
            let href = format_share_href(grant, &segs, is_dir);
            let label = xml_escape(&name);
            let suffix = if is_dir { "/" } else { "" };
            let _ = write!(html, "<li><a href=\"{href}\">{label}{suffix}</a></li>");
        }
    }
    html.push_str("</ul></body></html>");
    html
}

fn compute_etag(meta: &std::fs::Metadata) -> String {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    format!("\"{:x}-{:x}\"", meta.len(), mtime)
}

fn guess_mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("flac") => "audio/flac",
        Some("wav") => "audio/wav",
        Some("ogg") => "audio/ogg",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json; charset=utf-8",
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("txt" | "md" | "rs" | "toml" | "yaml" | "yml" | "log" | "csv") => {
            "text/plain; charset=utf-8"
        }
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn raw_http(port: u16, request: &[u8]) -> Vec<u8> {
        let mut conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        conn.write_all(request).await.unwrap();
        conn.flush().await.unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).await.unwrap();
        resp
    }

    fn split_http_response(raw: &[u8]) -> (String, Vec<u8>) {
        let needle = b"\r\n\r\n";
        let pos = raw
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("valid HTTP response");
        let head = String::from_utf8_lossy(&raw[..pos]).to_string();
        let body = raw[pos + 4..].to_vec();
        (head, body)
    }

    #[test]
    fn byte_range_parser_handles_middle_open_suffix_and_invalid() {
        assert_eq!(parse_byte_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_byte_range("bytes=50-", 100), Some((50, 99)));
        assert_eq!(parse_byte_range("bytes=-15", 100), Some((85, 99)));
        assert_eq!(parse_byte_range("bytes=90-500", 100), Some((90, 99)));
        assert_eq!(parse_byte_range("bytes=100-110", 100), None);
        assert_eq!(parse_byte_range("bytes=50-20", 100), None);
        assert_eq!(parse_byte_range("bytes=-0", 100), None);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn share_server_serves_range_webdav_readwrite_and_enforces_security() {
        let dir = std::env::temp_dir().join(format!("manis-share-srv-{}", uuid::Uuid::new_v4()));
        let shared_dir = dir.join("shared");
        let outside_file = dir.join("secret.txt");
        std::fs::create_dir_all(&shared_dir).unwrap();
        std::fs::write(&outside_file, b"TOP_SECRET").unwrap();

        let movie_bytes: Vec<u8> = (0u32..200_000)
            .map(|i| u8::try_from((i * 13 + 7) % 251).unwrap())
            .collect();
        let movie_path = shared_dir.join("demo.mp4");
        std::fs::write(&movie_path, &movie_bytes).unwrap();

        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(&outside_file, shared_dir.join("escape.txt"));
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let registry = ShareRegistry::new();
            let readonly_grant = ShareGrant {
                share_id: "shr-ro".into(),
                token: "tok-ro-123456".into(),
                canonical_root: std::fs::canonicalize(&movie_path).unwrap(),
                display_name: "demo.mp4".into(),
                is_dir: false,
                read_write: false,
                expires_at: None,
                revoked: false,
            };
            let writable_grant = ShareGrant {
                share_id: "shr-rw".into(),
                token: "tok-rw-abcdef".into(),
                canonical_root: std::fs::canonicalize(&shared_dir).unwrap(),
                display_name: "shared".into(),
                is_dir: true,
                read_write: true,
                expires_at: None,
                revoked: false,
            };
            registry.register(readonly_grant);
            registry.register(writable_grant);

            let mut server = ShareServer::start(0, registry.clone()).await.unwrap();
            let port = server.port();

            // 1) HTTP Range seek on single-file Read-Only share.
            let resp = raw_http(
                port,
                b"GET /s/shr-ro/tok-ro-123456/demo.mp4 HTTP/1.1\r\nHost: localhost\r\nRange: bytes=50000-51023\r\n\r\n",
            )
            .await;
            let (head, body) = split_http_response(&resp);
            assert!(head.starts_with("HTTP/1.1 206 Partial Content"), "{head}");
            assert!(head.contains("Content-Range: bytes 50000-51023/200000"), "{head}");
            assert!(head.contains("Content-Type: video/mp4"), "{head}");
            assert_eq!(body, &movie_bytes[50_000..=51_023]);

            // 2) PUT on Read-Only share is rejected with 403.
            let resp = raw_http(
                port,
                b"PUT /s/shr-ro/tok-ro-123456/demo.mp4 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nhack",
            )
            .await;
            let (head, _) = split_http_response(&resp);
            assert!(head.starts_with("HTTP/1.1 403 Forbidden"), "{head}");

            // 3) Traversal and symlink escape are rejected.
            let resp = raw_http(
                port,
                b"GET /s/shr-rw/tok-rw-abcdef/../secret.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await;
            let (head, _) = split_http_response(&resp);
            assert!(head.starts_with("HTTP/1.1 404 Not Found"), "{head}");

            #[cfg(unix)]
            {
                let resp = raw_http(
                    port,
                    b"GET /s/shr-rw/tok-rw-abcdef/escape.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
                )
                .await;
                let (head, _) = split_http_response(&resp);
                assert!(head.starts_with("HTTP/1.1 403 Forbidden"), "{head}");
            }

            // 4) WebDAV PROPFIND + PUT + MKCOL on Read-Write directory share.
            let resp = raw_http(
                port,
                b"PROPFIND /s/shr-rw/tok-rw-abcdef/ HTTP/1.1\r\nHost: localhost\r\nDepth: 1\r\n\r\n",
            )
            .await;
            let (head, body) = split_http_response(&resp);
            assert!(head.starts_with("HTTP/1.1 207 Multi-Status"), "{head}");
            let xml = String::from_utf8(body).unwrap();
            assert!(xml.contains("demo.mp4"), "{xml}");
            assert!(!xml.contains("escape.txt"), "escaping symlink must be hidden: {xml}");

            let resp = raw_http(
                port,
                b"PUT /s/shr-rw/tok-rw-abcdef/edited.txt HTTP/1.1\r\nHost: localhost\r\nContent-Length: 13\r\n\r\nhello webdav!",
            )
            .await;
            let (head, _) = split_http_response(&resp);
            assert!(head.starts_with("HTTP/1.1 201 Created"), "{head}");
            assert_eq!(
                std::fs::read_to_string(shared_dir.join("edited.txt")).unwrap(),
                "hello webdav!"
            );

            // 5) Instant revocation rejects immediately with 410 Gone.
            registry.revoke("shr-ro");
            let resp = raw_http(
                port,
                b"GET /s/shr-ro/tok-ro-123456/demo.mp4 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await;
            let (head, _) = split_http_response(&resp);
            assert!(head.starts_with("HTTP/1.1 410 Gone"), "{head}");

            server.stop();
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screen_endpoint_enforces_token_serves_cached_frame_and_revokes() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let registry = ShareRegistry::new();
            registry.register_screen(ScreenGrant {
                session_id: "scr-demo".into(),
                token: "secret-tok-99".into(),
                expires_at: None,
                revoked: false,
            });
            // Seed a synthetic JPEG payload into the frame cache with a generous
            // test TTL so slow CI runners (e.g. Windows) never expire the fixture
            // and fall back to capturing a live desktop screenshot mid-test.
            {
                let mut cache = registry.screen_cache.write();
                cache.valid_until =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
                cache.jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
            }

            let mut server = ShareServer::start(0, registry.clone()).await.unwrap();
            let port = server.port();

            // Wrong token -> 403 Forbidden
            let resp = raw_http(
                port,
                b"GET /screen/scr-demo/wrong-tok/frame.jpg HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await;
            let (head, _) = split_http_response(&resp);
            assert!(head.starts_with("HTTP/1.1 403 Forbidden"), "{head}");

            // Valid token -> 200 OK + image/jpeg payload
            let resp = raw_http(
                port,
                b"GET /screen/scr-demo/secret-tok-99/frame.jpg HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await;
            let (head, body) = split_http_response(&resp);
            assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
            assert!(head.contains("Content-Type: image/jpeg"), "{head}");
            assert_eq!(body, vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]);

            // Revoked -> 410 Gone immediately
            registry.revoke_screen("scr-demo");
            let resp = raw_http(
                port,
                b"GET /screen/scr-demo/secret-tok-99/frame.jpg HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await;
            let (head, _) = split_http_response(&resp);
            assert!(head.starts_with("HTTP/1.1 410 Gone"), "{head}");

            server.stop();
        });
    }
}
