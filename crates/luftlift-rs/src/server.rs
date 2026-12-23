//! AirDrop HTTPS server — the accept loop that ties TLS + HTTP parsing +
//! handlers together. The per-connection logic is extracted as a pure
//! function over `BufRead + Write` so it's unit-testable without sockets.
//!
//! Reference: `opendrop-patch/server.py.patched` (`start_server`, `do_POST`).

use crate::handlers::{HandleResult, handle_post, handle_post_with_ask_policy};
use crate::http::{HttpRequest, format_response, parse_headers, parse_request};
use crate::introspect::IntrospectState;
use crate::netutil;
use crate::plist_impl::{AskRequest, ReceiverConfig};
use anyhow::{Context, Result};
use rustls::ServerConfig;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, SocketAddrV6, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{error, info, warn};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_REQUEST_BODY_BYTES: usize = 256 * 1024 * 1024;
const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(1500);
const UPLOAD_TRAILER_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const UPLOAD_COMPLETE_GRACE_TIMEOUT: Duration = Duration::from_millis(50);
#[cfg(target_os = "linux")]
const TCP_RCVBUF_BYTES: libc::c_int = 2 * 1024 * 1024;

/// Wrapper around `TcpStream` that re-arms Linux `TCP_QUICKACK` after reads.
///
/// Over AWDL, Apple senders only dwell on our fixed channel for ~65 ms slots
/// before hopping away for hundreds of milliseconds. Linux's default 40 ms
/// delayed-ACK timer (`ato`) frequently fires *after* the peer has already left
/// our channel, causing the ACK to miss the peer, stall the Wi-Fi TX queue in
/// hardware retries, and force TCP RTO/cwnd collapse. Re-arming `TCP_QUICKACK`
/// ensures ACKs go out within <1 ms while the peer is still listening.
struct QuickAckStream {
    inner: TcpStream,
}

impl QuickAckStream {
    fn new(inner: TcpStream) -> Self {
        let s = Self { inner };
        s.arm_quickack();
        s
    }

    fn arm_quickack(&self) {
        #[cfg(target_os = "linux")]
        {
            let one: libc::c_int = 1;
            // SAFETY: valid socket fd and c_int pointer/length for TCP_QUICKACK.
            unsafe {
                libc::setsockopt(
                    self.inner.as_raw_fd(),
                    libc::IPPROTO_TCP,
                    libc::TCP_QUICKACK,
                    (&one as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
        }
    }

    fn tcp(&self) -> &TcpStream {
        &self.inner
    }
}

impl Read for QuickAckStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.arm_quickack();
        }
        Ok(n)
    }
}

impl Write for QuickAckStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn configure_accepted_socket(tcp_stream: &TcpStream) {
    // Disable Nagle so small AirDrop handshake replies (/Discover, /Ask,
    // 100 Continue, final 200) flush onto AWDL immediately without waiting
    // for delayed ACKs.
    let _ = tcp_stream.set_nodelay(true);
    #[cfg(target_os = "linux")]
    {
        let rcvbuf = TCP_RCVBUF_BYTES;
        // SAFETY: valid socket fd and c_int pointer/length for SO_RCVBUF.
        unsafe {
            libc::setsockopt(
                tcp_stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&rcvbuf as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

/// Handle a single HTTP request from `reader`, write the response to `writer`.
/// Pure (no sockets) — works with in-memory buffers for testing.
///
/// If the request carries `Expect: 100-continue`, an interim
/// `HTTP/1.1 100 Continue` line is written to `writer` *before* the body is
/// read — mirroring `opendrop-patch/server.py.patched::handle_upload`. Without
/// this, an Apple sender that waits for the 100 before shipping the body
/// deadlocks against a server blocked reading the body.
pub fn handle_one_connection(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    cfg: &ReceiverConfig,
) -> Result<HandleResult> {
    let raw = read_request_respecting_expect(reader, writer)?;
    let req = parse_request(&raw)?;
    let result = handle_post(&req, cfg);
    let response_bytes = format_response(&result.response);
    writer.write_all(&response_bytes)?;
    Ok(result)
}

/// Read a complete HTTP/1.1 request (headers + body) from a `BufRead`,
/// without handling `Expect: 100-continue`. Kept for callers/tests that don't
/// need the interim response.
pub fn read_full_request(reader: &mut impl BufRead) -> Result<Vec<u8>> {
    let header_bytes = read_headers(reader)?;
    let body = read_body(reader, &header_bytes)?;
    let mut full = header_bytes;
    full.extend_from_slice(&body);
    Ok(full)
}

/// Read a complete HTTP/1.1 request. If the headers carry
/// `Expect: 100-continue`, write `HTTP/1.1 100 Continue\r\n\r\n` to `writer`
/// **before** reading the body, so a peer waiting on the interim response
/// ships the body. This is the counterpart to the Python upload handler's
/// `send_response(100)` branch.
pub fn read_request_respecting_expect(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> Result<Vec<u8>> {
    let header_bytes = read_headers(reader)?;
    let head_str = std::str::from_utf8(&header_bytes).unwrap_or("");
    if let Some(expect) = parse_header_value(head_str, "expect") {
        if expect.eq_ignore_ascii_case("100-continue") {
            writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            // CRITICAL: flush so the 100 Continue actually reaches the peer.
            // On the TLS path rustls buffers writes internally; without an
            // explicit flush the 100 Continue is never sent, the Apple sender
            // waits forever for it, and the connection deadlocks.
            writer.flush()?;
        }
    }
    let body = read_body(reader, &header_bytes)?;
    let mut full = header_bytes;
    full.extend_from_slice(&body);
    Ok(full)
}

/// Read the HTTP/1.1 header section up to and including the `\r\n\r\n`
/// terminator. Returns the raw header bytes (including the terminator).
fn read_headers(reader: &mut impl BufRead) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&line);
        if buf.len() > MAX_HEADER_BYTES {
            anyhow::bail!("request headers exceed {MAX_HEADER_BYTES} bytes");
        }
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    if buf.is_empty() {
        anyhow::bail!("connection closed before headers complete");
    }
    Ok(buf)
}

/// Read the body following already-parsed `header_bytes`. Dispatches on
/// `Content-Length` (exact read) or `Transfer-Encoding: chunked` (raw chunk
/// framing preserved for downstream `parse_request`).
fn read_body(reader: &mut impl BufRead, header_bytes: &[u8]) -> Result<Vec<u8>> {
    let head_str = std::str::from_utf8(header_bytes).unwrap_or("");
    if let Some(cl_str) = parse_header_value(head_str, "content-length") {
        let len: usize = cl_str.parse().context("invalid Content-Length")?;
        if len > MAX_REQUEST_BODY_BYTES {
            anyhow::bail!("request body exceeds {MAX_REQUEST_BODY_BYTES} bytes");
        }
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body)?;
        Ok(body)
    } else if let Some(te_str) = parse_header_value(head_str, "transfer-encoding") {
        if te_str.to_ascii_lowercase().contains("chunked") {
            Ok(read_chunked_stream(reader)?)
        } else {
            Ok(Vec::new())
        }
    } else {
        Ok(Vec::new())
    }
}

/// Bump the introspection counters for an incoming AirDrop request. Pure
/// (no I/O) so it's unit-testable without sockets. Decodes the `/Ask` body
/// for the sender name; if decoding fails the counter is still bumped, just
/// without updating `last_peer`.
pub fn bump_introspect_for_request(state: &IntrospectState, req: &HttpRequest) {
    match req.path.as_str() {
        "/Discover" => state.bump_discover(),
        "/Ask" => {
            let sender = crate::plist_impl::parse_ask_request(&req.body)
                .ok()
                .map(|a| a.sender_computer_name);
            state.bump_ask(sender.as_deref());
        }
        "/Upload" => state.bump_upload(),
        _ => {}
    }
}

/// Serve forever on the given listener. Each connection is handled in a
/// thread. If `output_dir` is set, received files are saved there.
///
/// `introspect` is the shared receiver-state snapshot bumped on every
/// `/Discover`, `/Ask`, `/Upload` POST so the loopback introspect API
/// (`GET /status`) can report how far each Apple sender has progressed.
///
/// If the `LUFTLIFT_DUMP_UPLOAD` env var is set to a directory, each /Upload
/// raw body is also written there as `upload-<unix_ts>-<sender>.bin` for
/// offline decode diffing against the Python reference (`dvzip.py`). The
/// sender name is tracked across the per-connection AirDrop flow via a
/// shared `last_sender` cell updated when /Ask arrives.
pub fn serve_forever(
    listener: TcpListener,
    tls_config: Arc<ServerConfig>,
    cfg: ReceiverConfig,
    output_dir: Option<PathBuf>,
    introspect: Arc<IntrospectState>,
) {
    serve_forever_with_confirm(listener, tls_config, cfg, output_dir, introspect, false);
}

/// Serve forever on the given listener, optionally prompting the desktop user
/// via `notify-send` (`Accept` / `Decline`) on every incoming `/Ask` request
/// when `confirm_incoming` is `true`.
pub fn serve_forever_with_confirm(
    listener: TcpListener,
    tls_config: Arc<ServerConfig>,
    cfg: ReceiverConfig,
    output_dir: Option<PathBuf>,
    introspect: Arc<IntrospectState>,
    confirm_incoming: bool,
) {
    let cfg = Arc::new(cfg);
    let output_dir = Arc::new(output_dir);
    let dump_dir = dump_upload_dir();
    let last_sender: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    for stream in listener.incoming() {
        match stream {
            Ok(tcp_stream) => {
                let tls_config = tls_config.clone();
                let cfg = cfg.clone();
                let output_dir = output_dir.clone();
                let dump_dir = dump_dir.clone();
                let last_sender = last_sender.clone();
                let introspect = introspect.clone();
                thread::spawn(move || {
                    if let Err(e) = handle_tls_connection(
                        tcp_stream,
                        tls_config,
                        cfg,
                        output_dir,
                        dump_dir,
                        last_sender,
                        introspect,
                        confirm_incoming,
                    ) {
                        warn!(error = %e, "connection error");
                    }
                });
            }
            Err(e) => error!(error = %e, "accept error"),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_tls_connection(
    tcp_stream: TcpStream,
    tls_config: Arc<ServerConfig>,
    cfg: Arc<ReceiverConfig>,
    output_dir: Arc<Option<PathBuf>>,
    dump_dir: Option<PathBuf>,
    last_sender: Arc<Mutex<String>>,
    introspect: Arc<IntrospectState>,
    confirm_incoming: bool,
) -> Result<()> {
    configure_accepted_socket(&tcp_stream);
    let conn = rustls::ServerConnection::new(tls_config)?;
    let mut tls = rustls::StreamOwned::new(conn, QuickAckStream::new(tcp_stream));
    // Read headers, then body. The split lets us emit an interim
    // `HTTP/1.1 100 Continue` between them when the client sent
    // `Expect: 100-continue` — without that an Apple sender can deadlock
    // waiting for the 100 before shipping the body. We write through
    // `reader.get_mut()` (the underlying `&mut tls`) because `BufReader`
    // only buffers reads.
    let mut reader = BufReader::with_capacity(64 * 1024, &mut tls);
    let mut served = 0usize;
    // Links already shown from an /Ask, so a following .webloc is not shown twice.
    let mut shown_links: Vec<String> = Vec::new();
    loop {
        // Read the next request on this (keep-alive) connection. A clean close
        // after we've already served ≥1 request is normal end-of-connection,
        // not an error.
        let header_bytes = match read_headers(&mut reader) {
            Ok(h) => h,
            Err(_) if served > 0 => return Ok(()),
            Err(e) => return Err(e),
        };
        let head_str = std::str::from_utf8(&header_bytes).unwrap_or("");
        if let Some(expect) = parse_header_value(head_str, "expect") {
            if expect.eq_ignore_ascii_case("100-continue") {
                reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
                // CRITICAL: flush the 100 Continue through the TLS encryption
                // layer so it reaches the Apple sender. Without this, rustls
                // buffers the plaintext and the sender never sees the 100,
                // deadlocking the /Upload (sender waits for 100, server waits
                // for body).
                reader.get_mut().flush()?;
            }
        }
        let (method, path, headers) = parse_headers(&header_bytes)?;
        info!(
            method = %method,
            path = %path,
            headers = ?headers,
            "HTTP request headers received"
        );
        let sender_for_diag = last_sender
            .lock()
            .map(|cell| cell.clone())
            .unwrap_or_default();
        let body = if path == "/Upload"
            && headers
                .get("transfer-encoding")
                .map(|v| v.to_ascii_lowercase().contains("chunked"))
                .unwrap_or(false)
        {
            let ctype = headers
                .get("content-type")
                .map(String::as_str)
                .unwrap_or("")
                .to_string();
            read_chunked_upload_with_trailer_probe(
                &mut reader,
                &ctype,
                &sender_for_diag,
                UPLOAD_TRAILER_PROBE_TIMEOUT,
            )?
        } else {
            read_decoded_body(&mut reader, &headers)?
        };
        info!(path = %path, body_bytes = body.len(), "HTTP request body complete");
        let req = HttpRequest { method, path, headers, body };

        // Track the sender name across the AirDrop flow (Discover/Ask/Upload
        // share one keep-alive connection, or reconnect) so the raw-upload
        // dump can be named after the device that sent the preceding /Ask.
        if req.path == "/Ask" {
            if let Ok(ask) = crate::plist_impl::parse_ask_request(&req.body) {
                if !ask.sender_computer_name.is_empty() {
                    if let Ok(mut cell) = last_sender.lock() {
                        *cell = ask.sender_computer_name.clone();
                    }
                }
            }
        }
        let sender_snapshot = last_sender
            .lock()
            .map(|cell| cell.clone())
            .unwrap_or_default();

        // Bump the introspection counters before dispatching so /status
        // reflects how far the Apple sender got (Discover -> Ask -> Upload)
        // even if the handler errors out.
        bump_introspect_for_request(&introspect, &req);

        let result = handle_post_with_ask_policy(&req, &cfg, |ask| {
            if confirm_incoming {
                prompt_confirm_incoming(ask)
            } else {
                true
            }
        });

        // Env-gated raw /Upload capture for offline decode diffing against the
        // Python reference (opendrop-patch/dvzip.py). Off by default.
        if req.path == "/Upload" {
            if let Some(dir) = dump_dir.as_ref() {
                dump_raw_upload(dir, &sender_snapshot, &req.body);
            }
            // What was sent is never thrown away: an upload we cannot read is
            // kept as it came, to be decoded once the reader learns its format.
            if result.received_files.is_empty() && !req.body.is_empty() {
                keep_unreadable_upload(&req, &sender_snapshot);
            }
        }
        // Also dump raw /Discover and /Ask bodies only when debug capture
        // (LUFTLIFT_DUMP_UPLOAD) is explicitly enabled — writing synchronously
        // to disk before sending HTTP replies otherwise adds latency to every
        // transfer handshake.
        if req.path == "/Discover" || req.path == "/Ask" {
            if let Some(dir) = dump_dir.as_ref() {
                dump_raw_body(dir, req.path.trim_start_matches('/'), &sender_snapshot, &req.body);
            }
        }

        // Keep-alive decision: close only if the handler ended the connection
        // (/Upload success, 406 — they set `Connection: close`) or the client
        // asked to. Otherwise loop to read the pipelined next request — this is
        // what lets a web-link Upload arrive on the same connection as its Ask.
        let resp_closes = result.response.headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close")
        });
        let req_closes = req
            .header("connection")
            .map(|v| v.eq_ignore_ascii_case("close"))
            .unwrap_or(false);

        let response_bytes = format_response(&result.response);
        let close_conn = resp_closes || req_closes;
        reader.get_mut().write_all(&response_bytes)?;
        if close_conn {
            // Send TLS close_notify + TCP FIN right after the HTTP 200 OK so
            // iOS marks the transfer complete immediately instead of waiting
            // for disk fsync (`save_received_file`) or an abrupt EOF.
            reader.get_mut().conn.send_close_notify();
        }
        reader.get_mut().flush()?;
        if close_conn {
            let _ = reader.get_mut().sock.tcp().shutdown(std::net::Shutdown::Write);
        }
        if req.path == "/Ask" && result.response.status == 200 {
            if let Ok(ask) = crate::plist_impl::parse_ask_request(&req.body) {
                for link in ask.links {
                    info!("link received in Ask");
                    notify_link_received(&sender_snapshot, &link);
                    shown_links.push(link);
                }
                if shown_links.is_empty()
                    && ask.files.iter().any(|f| f.file_type == "com.apple.web-internet-location")
                {
                    info!(shape = %crate::plist_impl::ask_shape(&req.body), "link share without an inline link");
                }
            }
        }
        let mut saved_files: Vec<(PathBuf, usize)> = Vec::new();
        for f in &result.received_files {
            info!(file = %f.name, bytes = f.bytes.len(), "received file");
            if let Some(dir) = output_dir.as_ref() {
                match save_received_file(dir, &f.name, &f.bytes) {
                    Ok(path) => {
                        info!(file = %f.name, path = %path.display(), "saved file");
                        saved_files.push((path, f.bytes.len()));
                    }
                    Err(e) => warn!(file = %f.name, error = %e, "failed to save file"),
                }
            }
        }
        if !saved_files.is_empty() {
            let link = match result.received_files.as_slice() {
                [f] if f.name.to_ascii_lowercase().ends_with(".webloc") => {
                    crate::plist_impl::webloc_url(&f.bytes)
                }
                _ => None,
            };
            if let Some(link) = link {
                if !shown_links.contains(&link) {
                    notify_link_received(&sender_snapshot, &link);
                }
            } else if let Some(dir) = output_dir.as_ref() {
                notify_files_received(&sender_snapshot, dir, &saved_files);
            }
        }
        served += 1;
        if close_conn {
            // Briefly wait for the peer's TLS close_notify / TCP FIN before
            // dropping the socket. Closing a TcpStream with unread peer bytes
            // makes Linux emit a TCP RST that can abort an in-flight 200 OK.
            let _ = reader.get_mut().sock.tcp().set_read_timeout(Some(CLOSE_DRAIN_TIMEOUT));
            let mut drain = [0u8; 256];
            while matches!(reader.read(&mut drain), Ok(n) if n > 0) {}
            return Ok(());
        }
    }
}

/// Bind only to the selected interface's IPv6 address.
pub fn bind_listener(interface: &str, port: u16) -> Result<TcpListener> {
    for _ in 0..100 {
        if let (Some(ipv6), Some(scope_id)) = (
            netutil::get_ipv6_for_interface(interface),
            netutil::if_index_for(interface),
        ) {
            let addr = SocketAddr::V6(SocketAddrV6::new(ipv6, port, 0, scope_id));
            match TcpListener::bind(addr) {
                Ok(listener) => {
                    info!(%addr, interface, "HTTPS listener bound to AirDrop interface");
                    return Ok(listener);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable => {}
                Err(error) => return Err(error.into()),
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    anyhow::bail!("no usable IPv6 address appeared for {interface}")
}

// ---- helpers ----

/// Save one received entry without trusting its archive path or overwriting an
/// existing local file. Only the final path component is retained.
fn save_received_file(dir: &Path, archive_name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let name = Path::new(archive_name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .context("upload has no safe filename")?;

    for sequence in 0..10_000u32 {
        let candidate_name = if sequence == 0 {
            name.to_string()
        } else {
            numbered_filename(name, sequence)
        };
        let path = dir.join(candidate_name);
        let opened = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        match opened {
            Ok(mut file) => {
                file.write_all(bytes)?;
                file.sync_all()?;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("could not allocate a unique filename for {name}")
}

fn numbered_filename(name: &str, sequence: u32) -> String {
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|part| part.to_str()).unwrap_or("file");
    match path.extension().and_then(|part| part.to_str()) {
        Some(extension) => format!("{stem} ({sequence}).{extension}"),
        None => format!("{stem} ({sequence})"),
    }
}

fn parse_header_value(headers: &str, name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    for line in headers.split("\r\n") {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().to_ascii_lowercase() == lower {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

/// Read the decoded body directly in a single pass using already-parsed
/// headers (avoids preserving chunk framing just to re-copy and re-decode it
/// right before sending HTTP 200 OK).
fn read_decoded_body(
    reader: &mut impl BufRead,
    headers: &std::collections::HashMap<String, String>,
) -> Result<Vec<u8>> {
    if let Some(te_str) = headers.get("transfer-encoding") {
        if te_str.to_ascii_lowercase().contains("chunked") {
            return read_chunked_payload(reader);
        }
        return Ok(Vec::new());
    }
    if let Some(cl_str) = headers.get("content-length") {
        let len: usize = cl_str.parse().context("invalid Content-Length")?;
        if len > MAX_REQUEST_BODY_BYTES {
            anyhow::bail!("request body exceeds {MAX_REQUEST_BODY_BYTES} bytes");
        }
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body)?;
        return Ok(body);
    }
    Ok(Vec::new())
}

/// Returns `true` when `payload` already decodes strictly into a complete ODC
/// CPIO archive ending in `TRAILER!!!` with at least one regular file.
fn upload_body_is_complete(content_type: &str, payload: &[u8]) -> bool {
    if payload.is_empty() {
        return false;
    }
    if content_type.eq_ignore_ascii_case("application/x-dvzip") {
        let Some(cpio) = crate::dvzip::dvzip_to_cpio_strict(payload) else {
            return false;
        };
        crate::cpio::has_complete_odc_cpio_trailer(&cpio)
    } else if content_type.eq_ignore_ascii_case("application/x-cpio") {
        crate::cpio::has_complete_odc_cpio_trailer(payload)
    } else {
        false
    }
}

fn hex_preview(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn dump_truncated_upload(payload: &[u8], content_type: &str, sender: &str, chunks: usize) {
    if payload.is_empty() {
        return;
    }
    let head = hex_preview(&payload[..payload.len().min(24)]);
    let tail_start = payload.len().saturating_sub(24);
    let tail = hex_preview(&payload[tail_start..]);
    let decoded_cpio = if content_type.eq_ignore_ascii_case("application/x-dvzip") {
        crate::dvzip::dvzip_to_cpio(payload)
    } else {
        payload.to_vec()
    };
    let has_trailer = crate::cpio::has_complete_odc_cpio_trailer(&decoded_cpio);
    let entries = crate::cpio::read_odc_cpio(&decoded_cpio);
    warn!(
        bytes = payload.len(),
        chunks,
        cpio_bytes = decoded_cpio.len(),
        has_trailer,
        extracted_entries = entries.len(),
        head,
        tail,
        "truncated chunked /Upload snapshot"
    );
    if let Some(dir) = unreadable_upload_dir() {
        if std::fs::create_dir_all(&dir).is_ok() {
            dump_raw_body(&dir, "truncated-upload", sender, payload);
        }
    }
}

/// Incremental O(N) tracker that parses completed `dvzip` blocks and ODC CPIO
/// headers as HTTP chunks arrive, detecting `TRAILER!!!` immediately without
/// re-inflating earlier blocks.
struct IncrementalUploadTracker {
    is_dvzip: bool,
    is_cpio: bool,
    dvzip_pos: usize,
    cpio_buf: Vec<u8>,
    cpio_pos: usize,
    regular_files: usize,
    trailer_seen: bool,
    failed: bool,
}

impl IncrementalUploadTracker {
    fn new(content_type: &str) -> Self {
        Self {
            is_dvzip: content_type.eq_ignore_ascii_case("application/x-dvzip"),
            is_cpio: content_type.eq_ignore_ascii_case("application/x-cpio"),
            dvzip_pos: 0,
            cpio_buf: Vec::new(),
            cpio_pos: 0,
            regular_files: 0,
            trailer_seen: false,
            failed: false,
        }
    }

    fn advance(&mut self, payload: &[u8]) {
        if self.failed || self.trailer_seen {
            return;
        }
        if self.is_dvzip {
            const STORED_BLOCK: u32 = 0x8000_0000;
            while self.dvzip_pos + 4 <= payload.len() {
                let header = u32::from_be_bytes([
                    payload[self.dvzip_pos],
                    payload[self.dvzip_pos + 1],
                    payload[self.dvzip_pos + 2],
                    payload[self.dvzip_pos + 3],
                ]);
                let stored = header & STORED_BLOCK != 0;
                let block_len = (header & !STORED_BLOCK) as usize;
                if block_len == 0 {
                    self.failed = true;
                    return;
                }
                let Some(block_end) = self.dvzip_pos.checked_add(4).and_then(|p| p.checked_add(block_len)) else {
                    self.failed = true;
                    return;
                };
                if block_end > payload.len() {
                    break;
                }
                let raw = &payload[self.dvzip_pos + 4..block_end];
                self.dvzip_pos = block_end;
                if stored {
                    self.cpio_buf.extend_from_slice(raw);
                } else {
                    let mut dec = flate2::read::ZlibDecoder::new(raw);
                    if dec.read_to_end(&mut self.cpio_buf).is_err() {
                        self.failed = true;
                        return;
                    }
                }
            }
        } else if self.is_cpio {
            if self.dvzip_pos < payload.len() {
                self.cpio_buf.extend_from_slice(&payload[self.dvzip_pos..]);
                self.dvzip_pos = payload.len();
            }
        } else {
            self.failed = true;
            return;
        }

        loop {
            match crate::cpio::step_odc_entry(&self.cpio_buf, self.cpio_pos) {
                crate::cpio::OdcStep::Entry { next_pos, is_regular_file } => {
                    if is_regular_file {
                        self.regular_files += 1;
                    }
                    self.cpio_pos = next_pos;
                }
                crate::cpio::OdcStep::Trailer { next_pos } => {
                    self.cpio_pos = next_pos;
                    if self.regular_files > 0 {
                        self.trailer_seen = true;
                    } else {
                        self.failed = true;
                    }
                    break;
                }
                crate::cpio::OdcStep::Incomplete => break,
                crate::cpio::OdcStep::Invalid => {
                    self.failed = true;
                    break;
                }
            }
        }
    }

    fn is_complete(&self, payload: &[u8]) -> bool {
        self.trailer_seen && !self.failed && self.dvzip_pos == payload.len()
    }
}

fn is_french_lang(val: &str) -> bool {
    let first = val.trim().split(':').next().unwrap_or("").trim();
    first.len() >= 2 && first[..2].eq_ignore_ascii_case("fr")
}

fn is_french_locale() -> bool {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return is_french_lang(trimmed);
            }
        }
    }
    false
}

fn format_size(bytes: usize, french: bool) -> String {
    if bytes < 1024 {
        if french {
            format!("{bytes} o")
        } else {
            format!("{bytes} B")
        }
    } else if bytes < 1024 * 1024 {
        let kb = (bytes as f64 / 1024.0).round() as usize;
        if french {
            format!("{kb} Ko")
        } else {
            format!("{kb} KB")
        }
    } else {
        let mb = bytes as f64 / (1024.0 * 1024.0);
        if french {
            format!("{mb:.1} Mo").replace('.', ",")
        } else {
            format!("{mb:.1} MB")
        }
    }
}

fn format_confirm_prompt(ask: Option<&AskRequest>, french: bool) -> (String, String) {
    let sender = ask
        .map(|a| a.sender_computer_name.trim())
        .filter(|s| !s.is_empty());
    let title = match sender {
        Some(name) => format!("AirDrop · {name}"),
        None if french => "AirDrop · Transfert entrant".to_string(),
        None => "AirDrop · Incoming transfer".to_string(),
    };
    let who = sender.unwrap_or(if french {
        "Un appareil Apple"
    } else {
        "An Apple device"
    });
    let files = ask.map(|a| a.files.as_slice()).unwrap_or(&[]);
    let body = if files.len() == 1 {
        let file = &files[0];
        let name = if file.file_name.trim().is_empty() {
            if french { "un fichier" } else { "a file" }
        } else {
            file.file_name.trim()
        };
        let size_suffix = if file.file_size > 0 {
            format!(" ({})", format_size(file.file_size as usize, french))
        } else {
            String::new()
        };
        if french {
            format!("{who} souhaite envoyer « {name} »{size_suffix}")
        } else {
            format!("{who} wants to send “{name}”{size_suffix}")
        }
    } else if files.len() > 1 {
        let total: u64 = files.iter().map(|f| f.file_size).sum();
        let size_suffix = if total > 0 {
            format!(" ({})", format_size(total as usize, french))
        } else {
            String::new()
        };
        if french {
            format!("{who} souhaite envoyer {} fichiers{size_suffix}", files.len())
        } else {
            format!("{who} wants to send {} files{size_suffix}", files.len())
        }
    } else if french {
        format!("{who} souhaite envoyer un fichier")
    } else {
        format!("{who} wants to send a file")
    };
    (title, body)
}

/// Prompt the local desktop user with a notification (`Accept` / `Decline`).
/// Fails closed (returns `false`) if declined, dismissed, timed out, or if
/// `notify-send` cannot be spawned.
fn prompt_confirm_incoming(ask: Option<&AskRequest>) -> bool {
    if cfg!(test) {
        return false;
    }
    let french = is_french_locale();
    let (title, body) = format_confirm_prompt(ask, french);
    let accept_arg = if french {
        "--action=accept=Accepter"
    } else {
        "--action=accept=Accept"
    };
    let decline_arg = if french {
        "--action=decline=Refuser"
    } else {
        "--action=decline=Decline"
    };
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new("notify-send")
        .args([
            "--app-name=AirDrop",
            "--icon=airdropd",
            "--urgency=normal",
            "--expire-time=30000",
            accept_arg,
            decline_arg,
        ])
        .arg(&title)
        .arg(&body)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        warn!("notify-send unavailable; declining incoming transfer (--confirm)");
        return false;
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(35);
    let exited = loop {
        match child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(_) => break false,
        }
    };
    if !exited {
        info!("incoming transfer confirmation timed out; declining");
        return false;
    }
    let mut chosen = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut chosen);
    }
    chosen.trim() == "accept"
}

fn format_received_notification(
    sender: &str,
    output_dir: &Path,
    saved_files: &[(PathBuf, usize)],
    french: bool,
) -> (String, String, PathBuf) {
    let title = if sender.is_empty() {
        if french {
            "AirDrop · Fichier reçu".to_string()
        } else {
            "AirDrop · File received".to_string()
        }
    } else {
        format!("AirDrop · {sender}")
    };
    let total_bytes: usize = saved_files.iter().map(|(_, b)| *b).sum();
    let (body, open_target) = if saved_files.len() == 1 {
        let (path, bytes) = &saved_files[0];
        let fallback = if french { "fichier" } else { "file" };
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(fallback);
        (format!("{name} ({})", format_size(*bytes, french)), path.clone())
    } else if french {
        (
            format!(
                "{} fichiers reçus ({})",
                saved_files.len(),
                format_size(total_bytes, true)
            ),
            output_dir.to_path_buf(),
        )
    } else {
        (
            format!(
                "{} files received ({})",
                saved_files.len(),
                format_size(total_bytes, false)
            ),
            output_dir.to_path_buf(),
        )
    };
    (title, body, open_target)
}

fn notify_files_received(sender: &str, output_dir: &Path, saved_files: &[(PathBuf, usize)]) {
    if cfg!(test) || std::env::var_os("LUFTLIFT_NO_NOTIFY").is_some() {
        return;
    }
    let french = is_french_locale();
    let (title, body, open_target) =
        format_received_notification(sender, output_dir, saved_files, french);
    let open_action = if french {
        "--action=open=Ouvrir"
    } else {
        "--action=open=Open"
    };
    let folder_action = if french {
        "--action=folder=Dossier"
    } else {
        "--action=folder=Folder"
    };
    show_notification(
        title,
        body,
        vec![
            (open_action, "open", open_target.into_os_string()),
            (folder_action, "folder", output_dir.as_os_str().to_owned()),
        ],
    );
}

/// Show a received web link; **Open** hands it to the default browser. Never
/// opened unprompted: in `Everyone` mode any nearby device can send one.
fn notify_link_received(sender: &str, link: &str) {
    if cfg!(test) || std::env::var_os("LUFTLIFT_NO_NOTIFY").is_some() {
        return;
    }
    let french = is_french_locale();
    let title = match (sender.is_empty(), french) {
        (false, _) => format!("AirDrop · {sender}"),
        (true, true) => "AirDrop · Lien reçu".to_string(),
        (true, false) => "AirDrop · Link received".to_string(),
    };
    let action = if french { "--action=open=Ouvrir" } else { "--action=open=Open" };
    // Notification bodies are markup: a bare `&` in a URL would be dropped.
    let body = link.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    show_notification(title, body, vec![(action, "open", link.into())]);
}

/// Show a desktop notification whose actions each open a path or URL.
fn show_notification(
    title: String,
    body: String,
    actions: Vec<(&'static str, &'static str, std::ffi::OsString)>,
) {
    thread::spawn(move || {
        use std::process::{Command, Stdio};
        let Ok(mut child) = Command::new("notify-send")
            .args([
                "--app-name=AirDrop",
                "--icon=airdropd",
                "--expire-time=10000",
            ])
            .args(actions.iter().map(|(arg, _, _)| *arg))
            .arg(&title)
            .arg(&body)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let exited = loop {
            match child.try_wait() {
                Ok(Some(_)) => break true,
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                Ok(None) => thread::sleep(Duration::from_millis(150)),
                Err(_) => break false,
            }
        };
        if !exited {
            return;
        }
        let mut chosen = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            let _ = stdout.read_to_string(&mut chosen);
        }
        let target = actions.into_iter().find(|(_, id, _)| *id == chosen.trim());
        if let Some((_, _, path)) = target {
            if let Ok(mut opener) = Command::new("xdg-open")
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let _ = opener.wait();
            }
        }
    });
}

/// Read a chunked `/Upload` over a TLS+TCP stream, tracking completed `dvzip` +
/// `ODC CPIO` `TRAILER!!!` blocks incrementally as chunks arrive.
///
/// Modern iOS senders stream the full archive and then sit waiting for
/// `HTTP/1.1 200 OK` without emitting the final HTTP `0\r\n\r\n` chunk. Once
/// `TRAILER!!!` is reached, a short 50 ms grace timeout consumes any trailing
/// `0\r\n\r\n` if present or completes the transfer immediately, while slow
/// incomplete transfers keep waiting losslessly.
fn read_chunked_upload_with_trailer_probe(
    reader: &mut BufReader<&mut rustls::StreamOwned<rustls::ServerConnection, QuickAckStream>>,
    content_type: &str,
    sender: &str,
    probe_timeout: Duration,
) -> Result<Vec<u8>> {
    let mut payload = Vec::new();
    let mut size_line = String::new();
    let mut chunks = 0usize;
    let mut logged_idle_bytes: Option<usize> = None;
    let mut tracker = IncrementalUploadTracker::new(content_type);

    let result: Result<Vec<u8>> = (|| {
        loop {
            size_line.clear();
            let n = loop {
                let timeout = if tracker.is_complete(&payload) {
                    Some(UPLOAD_COMPLETE_GRACE_TIMEOUT.min(probe_timeout))
                } else if !payload.is_empty() {
                    Some(probe_timeout)
                } else {
                    None
                };
                let _ = reader.get_mut().sock.tcp().set_read_timeout(timeout);
                match reader.read_line(&mut size_line) {
                    Ok(n) => {
                        let _ = reader.get_mut().sock.tcp().set_read_timeout(None);
                        break n;
                    }
                    Err(e)
                        if (e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut)
                            && !payload.is_empty() =>
                    {
                        if size_line.is_empty()
                            && (tracker.is_complete(&payload)
                                || upload_body_is_complete(content_type, &payload))
                        {
                            let _ = reader.get_mut().sock.tcp().set_read_timeout(None);
                            info!(
                                bytes = payload.len(),
                                chunks,
                                "chunked /Upload CPIO TRAILER!!! complete without HTTP 0-chunk; completing transfer"
                            );
                            return Ok(payload);
                        }
                        if logged_idle_bytes != Some(payload.len()) {
                            logged_idle_bytes = Some(payload.len());
                            let cpio_len = if content_type.eq_ignore_ascii_case("application/x-dvzip") {
                                crate::dvzip::dvzip_to_cpio(&payload).len()
                            } else {
                                payload.len()
                            };
                            info!(
                                bytes = payload.len(),
                                chunks,
                                cpio_bytes = cpio_len,
                                "chunked /Upload idle on chunk boundary; archive incomplete, continuing to wait"
                            );
                        }
                    }
                    Err(e) => {
                        let _ = reader.get_mut().sock.tcp().set_read_timeout(None);
                        dump_truncated_upload(&payload, content_type, sender, chunks);
                        return Err(e.into());
                    }
                }
            };
            if n == 0 {
                if tracker.is_complete(&payload) || upload_body_is_complete(content_type, &payload) {
                    info!(
                        bytes = payload.len(),
                        chunks,
                        "chunked /Upload CPIO TRAILER!!! complete on EOF without HTTP 0-chunk"
                    );
                    return Ok(payload);
                }
                dump_truncated_upload(&payload, content_type, sender, chunks);
                anyhow::bail!(
                    "chunked body: EOF before last-chunk (truncated after {} bytes, {} chunks)",
                    payload.len(),
                    chunks
                );
            }
            let size_token = size_line.trim().split(';').next().unwrap_or("").trim();
            let size = match usize::from_str_radix(size_token, 16) {
                Ok(s) => s,
                Err(_) => {
                    dump_truncated_upload(&payload, content_type, sender, chunks);
                    anyhow::bail!(
                        "chunked body: malformed chunk-size line {:?} \
                         (not valid hex; would have silently truncated with unwrap_or(0))",
                        size_line.trim()
                    );
                }
            };
            if size == 0 {
                let mut trailer = String::new();
                loop {
                    trailer.clear();
                    let tn = reader.read_line(&mut trailer)?;
                    if tn == 0 || trailer == "\r\n" || trailer == "\n" {
                        break;
                    }
                }
                break;
            }
            let new_len = payload
                .len()
                .checked_add(size)
                .context("chunked request body size overflow")?;
            if new_len > MAX_REQUEST_BODY_BYTES {
                anyhow::bail!("request body exceeds {MAX_REQUEST_BODY_BYTES} bytes");
            }
            let start = payload.len();
            payload.resize(new_len, 0);
            if let Err(e) = reader.read_exact(&mut payload[start..new_len]) {
                payload.truncate(start);
                dump_truncated_upload(&payload, content_type, sender, chunks);
                return Err(e.into());
            }
            let mut crlf = [0u8; 2];
            if let Err(e) = reader.read_exact(&mut crlf) {
                dump_truncated_upload(&payload, content_type, sender, chunks);
                return Err(e.into());
            }
            chunks += 1;
            tracker.advance(&payload);
        }
        Ok(payload)
    })();

    let _ = reader.get_mut().sock.tcp().set_read_timeout(None);
    result
}

/// Read an HTTP/1.1 chunked body directly into its decoded payload buffer.
fn read_chunked_payload(reader: &mut impl BufRead) -> Result<Vec<u8>> {
    let mut payload = Vec::new();
    let mut size_line = String::new();
    loop {
        size_line.clear();
        let n = reader.read_line(&mut size_line)?;
        if n == 0 {
            anyhow::bail!(
                "chunked body: EOF before last-chunk (truncated after {} bytes)",
                payload.len()
            );
        }
        let size_token = size_line.trim().split(';').next().unwrap_or("").trim();
        let size = match usize::from_str_radix(size_token, 16) {
            Ok(s) => s,
            Err(_) => {
                anyhow::bail!(
                    "chunked body: malformed chunk-size line {:?} \
                     (not valid hex; would have silently truncated with unwrap_or(0))",
                    size_line.trim()
                );
            }
        };
        if size == 0 {
            let mut trailer = String::new();
            loop {
                trailer.clear();
                let tn = reader.read_line(&mut trailer)?;
                if tn == 0 || trailer == "\r\n" || trailer == "\n" {
                    break;
                }
            }
            break;
        }
        let new_len = payload
            .len()
            .checked_add(size)
            .context("chunked request body size overflow")?;
        if new_len > MAX_REQUEST_BODY_BYTES {
            anyhow::bail!("request body exceeds {MAX_REQUEST_BODY_BYTES} bytes");
        }
        let start = payload.len();
        payload.resize(new_len, 0);
        reader.read_exact(&mut payload[start..new_len])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
    }
    Ok(payload)
}

/// Read an HTTP/1.1 chunked body from a `BufRead` into a byte buffer
/// preserving the raw chunk framing (so the downstream `parse_request` /
/// `decode_chunked` can re-decode it). Stops at the genuine `0` last-chunk.
///
/// Robustness note: a malformed chunk-size line (partial read, CRLF desync,
/// stray byte) MUST NOT be silently treated as the `0` last-chunk. The
/// earlier `unwrap_or(0)` here did exactly that: a single bad size line
/// truncated the whole body after the first chunk, dropping the real file
/// payload (only the leading "." directory entry survived). We now error
/// loudly so truncation is visible instead of silently corrupting the
/// upload.
fn read_chunked_stream(reader: &mut impl BufRead) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    let mut payload_bytes = 0usize;
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line)?;
        if n == 0 {
            anyhow::bail!(
                "chunked body: EOF before last-chunk (truncated after {} bytes)",
                payload_bytes
            );
        }
        raw.extend_from_slice(size_line.as_bytes());
        // Strip any chunk-extension (";name=value"); only the leading hex
        // token is the size.
        let size_token = size_line.trim().split(';').next().unwrap_or("").trim();
        let size = match usize::from_str_radix(size_token, 16) {
            Ok(s) => s,
            Err(_) => {
                // Distinguish the genuine last-chunk ("0") from a parse
                // FAILURE. A real "0" parses fine; anything else that fails
                // to parse as hex is a CRLF desync / partial read, NOT a
                // last-chunk. Bail loudly rather than silently truncating.
                anyhow::bail!(
                    "chunked body: malformed chunk-size line {:?} \
                     (not valid hex; would have silently truncated with unwrap_or(0))",
                    size_line.trim()
                );
            }
        };
        if size == 0 {
            // Genuine last-chunk: consume the trailing CRLF (and any
            // optional trailer-part up to the blank line).
            let mut trailer = String::new();
            reader.read_line(&mut trailer)?;
            raw.extend_from_slice(trailer.as_bytes());
            break;
        }
        payload_bytes = payload_bytes
            .checked_add(size)
            .context("chunked request body size overflow")?;
        if payload_bytes > MAX_REQUEST_BODY_BYTES {
            anyhow::bail!("request body exceeds {MAX_REQUEST_BODY_BYTES} bytes");
        }
        let start = raw.len();
        raw.resize(start + size, 0);
        reader.read_exact(&mut raw[start..start + size])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        raw.extend_from_slice(&crlf);
    }
    Ok(raw)
}

// ---- raw /Upload body capture (LUFTLIFT_DUMP_UPLOAD) ----

/// Read the `LUFTLIFT_DUMP_UPLOAD` env var as a directory path. Returns None
/// if unset (the default — capture is off) or if the path doesn't exist (we
/// don't auto-create it to avoid surprising filesystem writes).
pub fn dump_upload_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("LUFTLIFT_DUMP_UPLOAD")?;
    let path = PathBuf::from(dir);
    if path.is_dir() {
        Some(path)
    } else {
        warn!(
            dir = %path.display(),
            "LUFTLIFT_DUMP_UPLOAD is set but is not a directory; raw upload capture disabled"
        );
        None
    }
}

/// Where uploads that decode to no file are kept:
/// `$XDG_STATE_HOME/luftlift/unreadable`, else `~/.local/state/...`.
fn unreadable_upload_dir() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(state.join("luftlift/unreadable"))
}

fn keep_unreadable_upload(req: &HttpRequest, sender: &str) {
    let head: String = req.body.iter().take(32).map(|b| format!("{b:02x}")).collect();
    warn!(
        content_type = req.header("content-type").unwrap_or(""),
        bytes = req.body.len(),
        head,
        "upload decoded to no file"
    );
    let Some(dir) = unreadable_upload_dir() else { return };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        warn!(dir = %dir.display(), error = %e, "cannot keep the unreadable upload");
        return;
    }
    dump_raw_body(&dir, "upload", sender, &req.body);
}

/// Sanitize a sender name for use in a filename: keep alphanumerics, dash,
/// underscore, dot; replace everything else (spaces, apostrophes in
/// "Andrew's MacBook Pro", etc.) with `_`. Pure (no I/O) so it's unit-testable.
pub fn sanitize_sender_for_filename(sender: &str) -> String {
    sender
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Write a raw /Upload body to `<dir>/upload-<unix_ts>-<sanitized_sender>.bin`
/// for offline decode diffing against the Python reference (`dvzip.py`).
/// Best-effort: logs a warning on failure but never propagates the error —
/// the dump is a debugging aid, not part of the receive path.
pub fn dump_raw_upload(dir: &std::path::Path, sender: &str, body: &[u8]) {
    dump_raw_body(dir, "upload", sender, body);
}

/// Dump a raw request body to `dir` as `<kind>-<ts>-<sender>.bin`. Used for the
/// env-gated capture of /Upload and /Ask bodies (LUFTLIFT_DUMP_UPLOAD).
pub fn dump_raw_body(dir: &std::path::Path, kind: &str, sender: &str, body: &[u8]) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let sender_part = if sender.is_empty() {
        "unknown".to_string()
    } else {
        sanitize_sender_for_filename(sender)
    };
    let filename = format!("{kind}-{ts}-{sender_part}.bin");
    let path = dir.join(&filename);
    match std::fs::write(&path, body) {
        Ok(_) => info!(
            path = %path.display(),
            bytes = body.len(),
            kind,
            "dumped raw request body (LUFTLIFT_DUMP_UPLOAD)"
        ),
        Err(e) => warn!(path = %path.display(), error = %e, kind, "failed to dump raw request body"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn cfg() -> ReceiverConfig {
        ReceiverConfig {
            computer_name: "luftlift-pc".into(),
            computer_model: "MacBookPro".into(),
            record_data: None,
        }
    }

    fn find_crlf_crlf(buf: &[u8]) -> usize {
        buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap()
    }

    // ---- introspect counter wiring ----

    fn req_for(path: &str, body: Vec<u8>) -> HttpRequest {
        use std::collections::HashMap;
        HttpRequest {
            method: "POST".into(),
            path: path.into(),
            headers: HashMap::new(),
            body,
        }
    }

    fn ask_body(sender: &str) -> Vec<u8> {
        // Build a minimal binary-plist Ask body with just the sender name.
        use plist::{Dictionary, Value};
        let mut d = Dictionary::new();
        d.insert("TransferID".into(), Value::String("X".into()));
        d.insert("TransferType".into(), Value::String("links".into()));
        d.insert("SenderComputerName".into(), Value::String(sender.into()));
        d.insert("SenderModelName".into(), Value::String("iPhone".into()));
        d.insert("BundleID".into(), Value::String("com.apple.sharing".into()));
        let mut body = Vec::new();
        Value::Dictionary(d).to_writer_binary(&mut body).unwrap();
        body
    }

    #[test]
    fn bump_introspect_for_request_dispatches_by_path() {
        let st = std::sync::Arc::new(IntrospectState::new());
        bump_introspect_for_request(&st, &req_for("/Discover", Vec::new()));
        bump_introspect_for_request(&st, &req_for("/Discover", Vec::new()));
        bump_introspect_for_request(&st, &req_for("/Ask", ask_body("iPhone 15")));
        bump_introspect_for_request(&st, &req_for("/Upload", Vec::new()));
        let s = st.snapshot();
        assert_eq!(s.discover_count, 2);
        assert_eq!(s.ask_count, 1);
        assert_eq!(s.upload_count, 1);
        assert_eq!(s.last_peer, "iPhone 15", "Ask must populate last_peer");
    }

    #[test]
    fn bump_introspect_for_request_unknown_path_does_nothing() {
        let st = std::sync::Arc::new(IntrospectState::new());
        bump_introspect_for_request(&st, &req_for("/Unknown", Vec::new()));
        let s = st.snapshot();
        assert_eq!(s.discover_count, 0);
        assert_eq!(s.ask_count, 0);
        assert_eq!(s.upload_count, 0);
        assert_eq!(s.last_peer, "");
    }

    #[test]
    fn bump_introspect_for_request_ask_with_unparseable_body_still_bumps() {
        // A malformed /Ask body must still bump ask_count — the counter
        // answers "did an Apple sender even reach /Ask", which is more
        // useful for diagnosis than "did we parse the body". The last_peer
        // just isn't updated.
        let st = std::sync::Arc::new(IntrospectState::new());
        bump_introspect_for_request(&st, &req_for("/Ask", b"garbage".to_vec()));
        let s = st.snapshot();
        assert_eq!(s.ask_count, 1);
        assert_eq!(s.last_peer, "");
    }

    #[test]
    fn handle_connection_discover_writes_plist_response() {
        let request = b"POST /Discover HTTP/1.1\r\n\
                        Host: localhost\r\n\
                        Content-Length: 0\r\n\
                        \r\n";
        let mut reader = Cursor::new(&request[..]);
        let mut writer = Vec::new();
        let result = handle_one_connection(&mut reader, &mut writer, &cfg()).unwrap();
        assert_eq!(result.response.status, 200);

        // Find header/body boundary in raw bytes (body is binary plist).
        let sep = find_crlf_crlf(&writer);
        let headers = std::str::from_utf8(&writer[..sep]).unwrap();
        assert!(headers.starts_with("HTTP/1.1 200 OK\r\n"));
        let body = &writer[sep + 4..];
        assert_eq!(&body[..8], b"bplist00");
    }

    #[test]
    fn handle_connection_chunked_ask_body() {
        // iOS-18 style: chunked body, no Content-Length.
        let request = b"POST /Ask HTTP/1.1\r\n\
                        Host: localhost\r\n\
                        Transfer-Encoding: chunked\r\n\
                        \r\n\
                        0\r\n\
                        \r\n";
        let mut reader = Cursor::new(&request[..]);
        let mut writer = Vec::new();
        let result = handle_one_connection(&mut reader, &mut writer, &cfg()).unwrap();
        assert_eq!(result.response.status, 200);
        let sep = find_crlf_crlf(&writer);
        assert_eq!(&writer[sep + 4..sep + 12], b"bplist00");
    }

    #[test]
    fn handle_connection_unknown_path_returns_404() {
        let request = b"POST /Unknown HTTP/1.1\r\nContent-Length: 0\r\n\r\n";
        let mut reader = Cursor::new(&request[..]);
        let mut writer = Vec::new();
        let result = handle_one_connection(&mut reader, &mut writer, &cfg()).unwrap();
        assert_eq!(result.response.status, 404);
        let headers = std::str::from_utf8(&writer).unwrap();
        assert!(headers.starts_with("HTTP/1.1 404"));
    }

    #[test]
    fn handle_connection_upload_dvzip_returns_files() {
        // Build a dvzip payload via the public encoders (one file "test.txt").
        use crate::{cpio::build_odc_cpio, dvzip::cpio_to_dvzip};
        let dvzip = cpio_to_dvzip(&build_odc_cpio(&[("test.txt", b"hello")]));

        let request = format!(
            "POST /Upload HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Type: application/x-dvzip\r\n\
             Content-Length: {}\r\n\
             \r\n",
            dvzip.len()
        );
        let mut raw = request.into_bytes();
        raw.extend_from_slice(&dvzip);

        let mut reader = Cursor::new(&raw[..]);
        let mut writer = Vec::new();
        let result = handle_one_connection(&mut reader, &mut writer, &cfg()).unwrap();
        assert_eq!(result.response.status, 200);
        assert_eq!(result.received_files.len(), 1);
        assert_eq!(result.received_files[0].name, "test.txt");
        assert_eq!(result.received_files[0].bytes, b"hello");
    }

    #[test]
    fn handle_connection_sends_100_continue_for_expect() {
        // A sender that sends Expect: 100-continue must receive an interim
        // HTTP/1.1 100 Continue before the final response — otherwise the
        // sender deadlocks waiting for the 100 before shipping the body.
        // Mirrors opendrop-patch/server.py.patched::handle_upload's
        // `send_response(100)` branch.
        use crate::{cpio::build_odc_cpio, dvzip::cpio_to_dvzip};
        let dvzip = cpio_to_dvzip(&build_odc_cpio(&[("note.txt", b"expect me")]));
        let request = format!(
            "POST /Upload HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Type: application/x-dvzip\r\n\
             Content-Length: {}\r\n\
             Expect: 100-continue\r\n\
             \r\n",
            dvzip.len()
        );
        let mut raw = request.into_bytes();
        raw.extend_from_slice(&dvzip);

        let mut reader = Cursor::new(&raw[..]);
        let mut writer = Vec::new();
        let result = handle_one_connection(&mut reader, &mut writer, &cfg()).unwrap();
        assert_eq!(result.response.status, 200);
        assert_eq!(result.received_files[0].bytes, b"expect me");

        // The writer must contain the interim 100 Continue BEFORE the final
        // 200 response. The body was still extracted, proving the body read
        // happened after the 100 was emitted.
        let out = String::from_utf8_lossy(&writer);
        let cont_idx = out
            .find("HTTP/1.1 100 Continue")
            .expect("interim 100 Continue must be sent");
        let final_idx = out.find("HTTP/1.1 200").expect("final 200 response must follow");
        assert!(cont_idx < final_idx, "100 Continue must precede the final response");
    }

    #[test]
    fn handle_connection_no_100_continue_without_expect_header() {
        // Without Expect: 100-continue there must be no interim response.
        let request = b"POST /Discover HTTP/1.1\r\n\
                         Host: localhost\r\n\
                         Content-Length: 0\r\n\
                         \r\n";
        let mut reader = Cursor::new(&request[..]);
        let mut writer = Vec::new();
        let _ = handle_one_connection(&mut reader, &mut writer, &cfg()).unwrap();
        let out = String::from_utf8_lossy(&writer);
        assert!(!out.contains("100 Continue"), "no 100 Continue without Expect header");
        assert!(out.starts_with("HTTP/1.1 200"));
    }

    // ---- 100 Continue flush regression tests ----
    //
    // On the TLS path, rustls buffers writes internally. If the 100 Continue
    // is written but not flushed, it stays in the buffer and never reaches
    // the Apple sender — which waits forever for the 100 before sending the
    // body, deadlocking the /Upload. The in-memory Cursor+Vec tests above do
    // NOT catch this because Vec writes are immediate. The tests below verify
    // (a) flush() is called after 100 Continue, and (b) a real socket-pair
    // integration with BufWriter (simulating TLS buffering) completes.

    /// A writer wrapper that records whether flush() was called.
    struct FlushTracker<W: std::io::Write> {
        inner: W,
        flush_count: u32,
    }
    impl<W: std::io::Write> std::io::Write for FlushTracker<W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.inner.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.flush_count += 1;
            self.inner.flush()
        }
    }

    #[test]
    fn read_request_respecting_expect_flushes_100_continue() {
        // After writing 100 Continue, flush() MUST be called — without it,
        // the response stays in the TLS encryption buffer and the Apple
        // sender deadlocks waiting for the 100.
        let request = b"POST /Upload HTTP/1.1\r\n\
                         Expect: 100-continue\r\n\
                         Content-Length: 5\r\n\
                         \r\n\
                         hello";
        let mut reader = Cursor::new(&request[..]);
        let mut writer = FlushTracker { inner: Vec::new(), flush_count: 0 };

        let raw = read_request_respecting_expect(&mut reader, &mut writer).unwrap();

        // 100 Continue was written.
        assert!(
            writer.inner.starts_with(b"HTTP/1.1 100 Continue\r\n\r\n"),
            "100 Continue must be written to the writer"
        );
        // flush() was called at least once after the 100 Continue.
        assert!(
            writer.flush_count > 0,
            "flush() must be called after 100 Continue — without it, the \
             response stays buffered in TLS/BufWriter and the Apple sender \
             deadlocks waiting for it"
        );
        // Body was still read correctly.
        assert!(raw.windows(5).any(|w| w == b"hello"), "body must be present in raw");
    }

    #[test]
    fn handle_upload_chunked_expect_100_continue_full_flow_no_deadlock() {
        // Full Apple-style Upload: chunked + Expect:100-continue, multi-chunk
        // dvzip body, over a real TCP socket pair with a BufWriter on the
        // server side (to simulate TLS write buffering). Without the flush
        // after 100 Continue, the client's read for the 100 times out
        // (deadlock caught by set_read_timeout).
        use std::io::{Read, Write as IoWrite};
        use std::net::TcpListener;
        use std::time::Duration;

        // Build a real dvzip(CPIO) payload with a test file.
        let entries: &[(&str, &[u8])] = &[("expect_test.txt", b"chunked + expect body")];
        let cpio = crate::cpio::build_odc_cpio(entries);
        let dvzip = crate::dvzip::cpio_to_dvzip(&cpio);

        // Frame as chunked, split into 2 chunks to exercise multi-chunk decoding.
        let mid = dvzip.len() / 2;
        let rest = dvzip.len() - mid;
        let mut chunked_body = Vec::new();
        chunked_body.extend_from_slice(format!("{:x}\r\n", mid).as_bytes());
        chunked_body.extend_from_slice(&dvzip[..mid]);
        chunked_body.extend_from_slice(b"\r\n");
        chunked_body.extend_from_slice(format!("{:x}\r\n", rest).as_bytes());
        chunked_body.extend_from_slice(&dvzip[mid..]);
        chunked_body.extend_from_slice(b"\r\n0\r\n\r\n");

        // Bind a local listener for a real TCP socket pair.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        // Server in background thread. BufWriter simulates TLS's internal
        // write buffering — if 100 Continue isn't explicitly flushed, it
        // stays in the BufWriter and never reaches the client.
        let server_cfg = cfg();
        let server_thread = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let write_stream = stream.try_clone().expect("try_clone");
            let mut reader = std::io::BufReader::new(stream);
            let mut writer = std::io::BufWriter::new(write_stream);
            handle_one_connection(&mut reader, &mut writer, &server_cfg)
        });

        // Client (Apple sender simulation): send headers with chunked +
        // Expect:100-continue, WAIT for 100 Continue, then send the body.
        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set_read_timeout");

        let headers = "POST /Upload HTTP/1.1\r\n\
                       Host: localhost\r\n\
                       Content-Type: application/x-dvzip\r\n\
                       Transfer-Encoding: chunked\r\n\
                       Expect: 100-continue\r\n\
                       \r\n";
        stream.write_all(headers.as_bytes()).expect("write headers");
        stream.flush().expect("flush headers");

        // WAIT for 100 Continue. If the server didn't flush, this read times
        // out after 10s and .expect() panics — catching the regression.
        let mut buf = [0u8; 1024];
        let n = stream
            .read(&mut buf)
            .expect("read 100-continue (timed out = server didn't flush the 100 Continue)");
        let cont = String::from_utf8_lossy(&buf[..n]);
        assert!(cont.contains("100 Continue"), "expected 100 Continue, got: {cont}");

        // 100 Continue received — send the chunked body.
        stream.write_all(&chunked_body).expect("write chunked body");
        stream.flush().expect("flush body");

        // Read the final 200 response.
        let mut resp_buf = Vec::new();
        stream.read_to_end(&mut resp_buf).expect("read final response");
        let resp = String::from_utf8_lossy(&resp_buf);
        assert!(resp.contains("200"), "final response should be 200: {resp}");

        // Verify the server-side result.
        let result = server_thread.join().expect("server thread").expect("handle");
        assert_eq!(result.response.status, 200);
        assert_eq!(result.received_files.len(), 1);
        assert_eq!(result.received_files[0].name, "expect_test.txt");
        assert_eq!(result.received_files[0].bytes, b"chunked + expect body");
    }

    #[test]
    fn received_file_stays_inside_output_and_never_overwrites() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("luftlift-save-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let first = save_received_file(&dir, "../../.bashrc", b"first").unwrap();
        let second = save_received_file(&dir, "../../.bashrc", b"second").unwrap();
        assert_eq!(first.parent(), Some(dir.as_path()));
        assert_eq!(second.parent(), Some(dir.as_path()));
        assert_eq!(first.file_name().and_then(|name| name.to_str()), Some(".bashrc"));
        assert_eq!(second.file_name().and_then(|name| name.to_str()), Some(".bashrc (1)"));
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&second).unwrap(), b"second");
        assert_eq!(std::fs::metadata(&first).unwrap().permissions().mode() & 0o777, 0o600);

        std::fs::remove_file(first).unwrap();
        std::fs::remove_file(second).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn oversized_content_length_is_rejected_before_allocation() {
        let headers = format!(
            "POST /Upload HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_REQUEST_BODY_BYTES + 1
        );
        let error = read_full_request(&mut Cursor::new(headers.as_bytes())).unwrap_err();
        assert!(error.to_string().contains("request body exceeds"));
    }

    // ---- raw /Upload capture (LUFTLIFT_DUMP_UPLOAD) ----

    #[test]
    fn sanitize_sender_replaces_unsafe_chars() {
        // "Andrew's MacBook Pro" -> "Andrew_s_MacBook_Pro"
        assert_eq!(sanitize_sender_for_filename("Andrew's MacBook Pro"), "Andrew_s_MacBook_Pro");
        // Alphanumeric / -_./ are kept.
        assert_eq!(sanitize_sender_for_filename("iPhone42"), "iPhone42");
        assert_eq!(sanitize_sender_for_filename("luftlift-pc.local"), "luftlift-pc.local");
        assert_eq!(sanitize_sender_for_filename("a_b-c.d"), "a_b-c.d");
    }

    #[test]
    fn sanitize_sender_handles_empty_and_unicode() {
        assert_eq!(sanitize_sender_for_filename(""), "");
        // Non-ASCII chars are replaced with `_`; ASCII alphanumerics survive.
        // Use a string of only non-ASCII chars so output is all underscores.
        let s = sanitize_sender_for_filename("üïöé");
        assert!(s.chars().all(|c| c == '_'), "expected all underscores, got {s:?}");
        // Mixed: ASCII kept, non-ASCII replaced.
        assert_eq!(sanitize_sender_for_filename("café"), "caf_");
    }

    #[test]
    fn dump_raw_upload_writes_file_with_sender_and_timestamp_pattern() {
        // Best-effort dump: writes <dir>/upload-<ts>-<sender>.bin with the
        // raw body bytes. Verify in a tempdir.
        let dir = std::env::temp_dir();
        let body = b"raw dvzip body bytes";
        dump_raw_upload(&dir, "iPhone42", body);
        // Find the most recent matching file and verify its content + name.
        let pattern = "upload-";
        let mut found: Option<PathBuf> = None;
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(pattern)
                    && name.ends_with("-iPhone42.bin")
                    && entry.metadata().map(|m| m.len() as usize == body.len()).unwrap_or(false)
                {
                    let candidate = entry.path();
                    if found.as_ref().is_none_or(|p| {
                        candidate.metadata().and_then(|m| m.modified()).ok()
                            > p.metadata().and_then(|m| m.modified()).ok()
                    }) {
                        found = Some(candidate);
                    }
                }
            }
        }
        let path = found.expect("dump file must exist after dump_raw_upload");
        let read_back = std::fs::read(&path).expect("read dumped file");
        assert_eq!(read_back, body, "dumped bytes must match the input body");
        let fname = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(fname.contains("-iPhone42.bin"), "filename must include sender: {fname}");
        assert!(fname.starts_with("upload-"), "filename must start with upload-: {fname}");
        // Cleanup.
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn dump_raw_upload_uses_unknown_for_empty_sender() {
        let dir = std::env::temp_dir();
        let body = b"x";
        dump_raw_upload(&dir, "", body);
        // Find a matching upload-*-unknown.bin from the last few seconds.
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("upload-") && name.ends_with("-unknown.bin") {
                    let _ = std::fs::remove_file(entry.path());
                    return; // pass
                }
            }
        }
        panic!("expected an upload-*-unknown.bin file after dumping with empty sender");
    }

    #[test]
    fn read_decoded_body_decodes_chunked_payload_in_one_pass() {
        let header_bytes = b"POST /Upload HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        let (method, path, headers) = parse_headers(header_bytes).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/Upload");
        let wire = b"5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nX-Trailer: ok\r\n\r\n";
        let mut cursor = Cursor::new(&wire[..]);
        let payload = read_decoded_body(&mut cursor, &headers).unwrap();
        assert_eq!(payload, b"hello world");
    }

    #[test]
    fn upload_body_is_complete_distinguishes_complete_from_truncated_dvzip() {
        use crate::{cpio::build_odc_cpio_with_leading_dir, dvzip::cpio_to_dvzip_blocks};
        let cpio = build_odc_cpio_with_leading_dir(&[("shot.png", b"PNGDATA1234567890")], true);
        let dvzip = cpio_to_dvzip_blocks(&cpio, 3);
        assert!(upload_body_is_complete("application/x-dvzip", &dvzip));
        assert!(!upload_body_is_complete("application/x-dvzip", &dvzip[..dvzip.len() - 1]));
        assert!(!upload_body_is_complete("application/x-dvzip", &dvzip[..dvzip.len() / 2]));
        assert!(upload_body_is_complete("application/x-cpio", &cpio));
        assert!(!upload_body_is_complete("application/x-cpio", &cpio[..cpio.len() - 5]));
        // Archive with only "." directory and no regular files is not complete.
        let dot_only = cpio_to_dvzip_blocks(&build_odc_cpio_with_leading_dir(&[], true), 1);
        assert!(!upload_body_is_complete("application/x-dvzip", &dot_only));
    }

    #[test]
    fn chunked_upload_completes_on_cpio_trailer_without_http_zero_chunk() {
        use crate::{
            cpio::build_odc_cpio_with_leading_dir,
            dvzip::cpio_to_dvzip_blocks,
            tls::{build_client_config, build_server_config, generate_self_signed_cert},
        };
        use std::io::{Read, Write};

        let cert = generate_self_signed_cert().unwrap();
        let server_cfg = Arc::new(build_server_config(&cert).unwrap());
        let client_cfg = Arc::new(build_client_config().unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let payload_bytes = b"hello from iOS without final 0-chunk".to_vec();
        let cpio = build_odc_cpio_with_leading_dir(&[("screen.png", &payload_bytes)], true);
        let dvzip = cpio_to_dvzip_blocks(&cpio, 2);
        let dvzip_clone = dvzip.clone();

        let client_handle = thread::spawn(move || {
            let tcp = TcpStream::connect(addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let sni = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            let conn = rustls::ClientConnection::new(client_cfg, sni).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            // Send chunked /Upload WITHOUT the terminating 0\r\n\r\n chunk, then
            // keep the socket open waiting for HTTP/1.1 200 OK.
            let mid = dvzip_clone.len() / 2;
            let req = format!(
                "POST /Upload HTTP/1.1\r\n\
                 Host: localhost\r\n\
                 Content-Type: application/x-dvzip\r\n\
                 Transfer-Encoding: chunked\r\n\
                 \r\n\
                 {:x}\r\n",
                mid
            );
            tls.write_all(req.as_bytes()).unwrap();
            tls.write_all(&dvzip_clone[..mid]).unwrap();
            tls.write_all(format!("\r\n{:x}\r\n", dvzip_clone.len() - mid).as_bytes())
                .unwrap();
            tls.write_all(&dvzip_clone[mid..]).unwrap();
            tls.write_all(b"\r\n").unwrap();
            tls.flush().unwrap();

            let mut resp = Vec::new();
            let _ = tls.read_to_end(&mut resp);
            String::from_utf8_lossy(&resp).into_owned()
        });

        let (stream, _) = listener.accept().unwrap();
        let out_dir = std::env::temp_dir().join(format!("luftlift-trailer-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out_dir);
        std::fs::create_dir_all(&out_dir).unwrap();
        let introspect = Arc::new(IntrospectState::new());
        handle_tls_connection(
            stream,
            server_cfg,
            Arc::new(cfg()),
            Arc::new(Some(out_dir.clone())),
            None,
            Arc::new(Mutex::new("iPhone".into())),
            introspect,
            false,
        )
        .unwrap();

        let resp = client_handle.join().unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "unexpected response: {resp:?}");
        assert_eq!(std::fs::read(out_dir.join("screen.png")).unwrap(), payload_bytes);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn incremental_upload_tracker_detects_trailer_across_partial_chunks() {
        use crate::{cpio::build_odc_cpio_with_leading_dir, dvzip::cpio_to_dvzip_blocks};
        let cpio = build_odc_cpio_with_leading_dir(&[("a.png", &[7u8; 4096])], true);
        let dvzip = cpio_to_dvzip_blocks(&cpio, 4);
        let mut tracker = IncrementalUploadTracker::new("application/x-dvzip");
        let mut acc = Vec::new();
        for chunk in dvzip.chunks(17) {
            acc.extend_from_slice(chunk);
            tracker.advance(&acc);
            if acc.len() < dvzip.len() {
                assert!(!tracker.is_complete(&acc), "must not complete early at {}", acc.len());
            }
        }
        assert!(tracker.is_complete(&acc), "must complete once full dvzip arrives");
    }

    #[test]
    fn locale_and_notification_formatting_support_en_and_fr() {
        assert!(is_french_lang("fr_FR.UTF-8"));
        assert!(is_french_lang("FR"));
        assert!(!is_french_lang("en_US.UTF-8"));
        assert!(!is_french_lang("C"));

        assert_eq!(format_size(512, false), "512 B");
        assert_eq!(format_size(347_675, false), "340 KB");
        assert_eq!(format_size(2_304_524, false), "2.2 MB");
        assert_eq!(format_size(512, true), "512 o");
        assert_eq!(format_size(347_675, true), "340 Ko");
        assert_eq!(format_size(2_304_524, true), "2,2 Mo");

        let ask = AskRequest {
            transfer_id: "T1".into(),
            transfer_type: "files".into(),
            sender_computer_name: "Alice's iPhone".into(),
            sender_model_name: "iPhone".into(),
            bundle_id: "com.apple.sharing".into(),
            links: Vec::new(),
            files: vec![crate::plist_impl::AskFile {
                file_name: "photo.jpg".into(),
                file_type: "public.jpeg".into(),
                file_size: 347_675,
                file_bom_path: "./photo.jpg".into(),
            }],
        };
        let (title_en, body_en) = format_confirm_prompt(Some(&ask), false);
        assert_eq!(title_en, "AirDrop · Alice's iPhone");
        assert_eq!(body_en, "Alice's iPhone wants to send “photo.jpg” (340 KB)");

        let (title_fr, body_fr) = format_confirm_prompt(Some(&ask), true);
        assert_eq!(title_fr, "AirDrop · Alice's iPhone");
        assert_eq!(body_fr, "Alice's iPhone souhaite envoyer « photo.jpg » (340 Ko)");

        let dir = PathBuf::from("/tmp/Downloads");
        let saved = vec![(dir.join("photo.jpg"), 347_675usize)];
        let (nt_en, nb_en, _) = format_received_notification("", &dir, &saved, false);
        assert_eq!(nt_en, "AirDrop · File received");
        assert_eq!(nb_en, "photo.jpg (340 KB)");
        let (nt_fr, nb_fr, _) = format_received_notification("", &dir, &saved, true);
        assert_eq!(nt_fr, "AirDrop · Fichier reçu");
        assert_eq!(nb_fr, "photo.jpg (340 Ko)");
    }

    #[test]
    fn confirm_mode_returns_406_when_prompt_declines_over_tls() {
        use crate::tls::{build_client_config, build_server_config, generate_self_signed_cert};
        use std::io::{Read, Write};

        let cert = generate_self_signed_cert().unwrap();
        let server_cfg = Arc::new(build_server_config(&cert).unwrap());
        let client_cfg = Arc::new(build_client_config().unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let body = ask_body("iPhone");
        let client_handle = thread::spawn(move || {
            let tcp = TcpStream::connect(addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let sni = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            let conn = rustls::ClientConnection::new(client_cfg, sni).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            let req = format!(
                "POST /Ask HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-apple-plist\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            tls.write_all(req.as_bytes()).unwrap();
            tls.write_all(&body).unwrap();
            tls.flush().unwrap();
            let mut resp = Vec::new();
            let _ = tls.read_to_end(&mut resp);
            String::from_utf8_lossy(&resp).into_owned()
        });

        let (stream, _) = listener.accept().unwrap();
        handle_tls_connection(
            stream,
            server_cfg,
            Arc::new(cfg()),
            Arc::new(None),
            None,
            Arc::new(Mutex::new(String::new())),
            Arc::new(IntrospectState::new()),
            true,
        )
        .unwrap();

        let resp = client_handle.join().unwrap();
        assert!(resp.starts_with("HTTP/1.1 406"), "expected 406 decline, got: {resp:?}");
    }
}
