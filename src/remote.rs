//! 100% Local LAN Remote Control HTTP Server (opt-in, paired with per-session bearer token).
//!
//! Binds on `0.0.0.0:<port>` when enabled by the user so any phone or tablet on the same Wi-Fi
//! can inspect the live Signal Path, control transport/volume/seek/DSP A-B, and play library tracks.
//!
//! Security model:
//! - Generates a 128-bit cryptographic pairing token per start, displayed in the desktop UI URL
//!   fragment (`http://<ip>:<port>/#token=<hex>`) so it never leaks in HTTP Referer headers.
//! - The web UI automatically exchanges the fragment token via `POST /api/pair` for an
//!   `HttpOnly; SameSite=Strict` session cookie (or users can enter the token manually).
//! - Every `/api/*` endpoint requires constant-time verified bearer/header/cookie authentication.
//! - All `/api/cmd` mutations require `POST`, valid `Host` (anti-DNS-rebinding), and same-origin
//!   `Origin` (anti-CSRF), and `output` selection is allowlisted to devices present in `snap.outputs`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use serde::Serialize;

const MAX_REMOTE_CLIENTS: usize = 16;
const MAX_HTTP_REQ_BYTES: usize = 8 * 1024;
const SESSION_COOKIE_NAME: &str = "txp_session";

const CSP_HEADER: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; media-src 'self'; object-src 'none'; frame-ancestors 'none'";

#[derive(Debug, Clone, Serialize, Default)]
pub struct RemoteTrackSummary {
    pub id: u64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub format: String,
    pub dr: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct RemoteOutputOption {
    /// `None` = System Default; `Some("...")` = local device name or `lan://...` URI.
    pub id: Option<String>,
    pub label: String,
    pub active: bool,
    pub is_lan: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct RemoteSnapshot {
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    pub volume: f32,
    pub dsp_active: bool,
    pub dsp_summary: String,
    pub signal_path: String,
    pub current: Option<RemoteTrackSummary>,
    pub queue: Vec<RemoteTrackSummary>,
    pub catalog_sample: Vec<RemoteTrackSummary>,
    pub outputs: Vec<RemoteOutputOption>,
    pub web_sink_active: bool,
    pub stream_gen: u64,
    pub has_cover: bool,
    pub meta_gen: u64,
}

#[derive(Debug, Clone)]
pub enum RemoteCommand {
    TogglePlayback,
    Next,
    Prev,
    Seek(f64),
    SetVolume(f32),
    ToggleDspAb,
    PlayTrackId(u64),
    SelectDevice(Option<String>),
    RefreshLanDevices,
}

pub struct LanRemoteServer {
    running: Arc<AtomicBool>,
    snapshot: Arc<Mutex<RemoteSnapshot>>,
    egui_ctx: Arc<Mutex<Option<eframe::egui::Context>>>,
    pub rx: Receiver<RemoteCommand>,
    tx: Sender<RemoteCommand>,
    pub port: u16,
    pub lan_url: Option<String>,
    pub auth_token: Option<String>,
    pub last_error: Option<String>,
    join: Option<JoinHandle<()>>,
}

impl LanRemoteServer {
    pub fn new() -> Self {
        let (tx, rx) = unbounded();
        Self {
            running: Arc::new(AtomicBool::new(false)),
            snapshot: Arc::new(Mutex::new(RemoteSnapshot::default())),
            egui_ctx: Arc::new(Mutex::new(None)),
            rx,
            tx,
            port: 7878,
            lan_url: None,
            auth_token: None,
            last_error: None,
            join: None,
        }
    }

    pub fn attach_egui_ctx(&self, ctx: eframe::egui::Context) {
        if let Ok(mut guard) = self.egui_ctx.lock() {
            *guard = Some(ctx);
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn update_snapshot(&self, snap: RemoteSnapshot) {
        if let Ok(mut guard) = self.snapshot.try_lock() {
            *guard = snap;
        }
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        self.lan_url = None;
        self.auth_token = None;
        crate::lan_audio::LanDeviceRegistry::global().set_web_sink_available(false, None);
    }

    pub fn start(&mut self, port: u16) {
        self.stop();
        let port = port.clamp(1024, 65535);
        self.port = port;
        let listener = match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => l,
            Err(e) => {
                self.last_error = Some(format!("Port {port} unavailable: {e}"));
                return;
            }
        };
        let _ = listener.set_nonblocking(true);
        self.last_error = None;
        let ip = crate::lan_audio::effective_lan_ip();
        let token = generate_pairing_token();
        let url = format!("http://{ip}:{port}/#token={token}");
        self.lan_url = Some(url.clone());
        self.auth_token = Some(token.clone());
        crate::lan_audio::LanDeviceRegistry::global()
            .set_web_sink_available(true, Some(&format!("http://{ip}:{port}")));

        let flag = Arc::new(AtomicBool::new(true));
        self.running = flag.clone();
        let snap = self.snapshot.clone();
        let tx = self.tx.clone();
        let egui_ctx = Arc::clone(&self.egui_ctx);
        let expected_token = Arc::new(token);
        let allowed_hosts = Arc::new(vec![
            format!("{ip}:{port}"),
            format!("127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
        ]);
        let active_clients = Arc::new(AtomicUsize::new(0));

        self.join = thread::Builder::new()
            .name("txplayer-lan-remote".into())
            .spawn(move || {
                while flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if active_clients.load(Ordering::Acquire) >= MAX_REMOTE_CLIENTS {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                continue;
                            }
                            active_clients.fetch_add(1, Ordering::AcqRel);
                            let snap_c = Arc::clone(&snap);
                            let tx_c = tx.clone();
                            let ctx_c = Arc::clone(&egui_ctx);
                            let tok_c = Arc::clone(&expected_token);
                            let hosts_c = Arc::clone(&allowed_hosts);
                            let cnt_c = Arc::clone(&active_clients);
                            let spawned = thread::Builder::new()
                                .name("txplayer-lan-client".into())
                                .spawn(move || {
                                    struct DecGuard(Arc<AtomicUsize>);
                                    impl Drop for DecGuard {
                                        fn drop(&mut self) {
                                            self.0.fetch_sub(1, Ordering::AcqRel);
                                        }
                                    }
                                    let _dec = DecGuard(cnt_c);
                                    handle_http_client(
                                        stream, &snap_c, &tx_c, &ctx_c, &tok_c, &hosts_c,
                                    );
                                });
                            if spawned.is_err() {
                                active_clients.fetch_sub(1, Ordering::AcqRel);
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(35));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })
            .ok();
    }
}

impl Drop for LanRemoteServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn generate_pairing_token() -> String {
    let bytes: [u8; 16] = rand::random();
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Detects the machine's active LAN IPv4 without sending any external packets.
pub fn detect_lan_ip() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:80").ok()?;
    let addr = sock.local_addr().ok()?;
    Some(addr.ip().to_string())
}

fn parse_query_param(target: &str, key: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(url_decode(v));
        }
    }
    None
}

/// Byte-safe URL percent decoder (never slices `&str` on arbitrary byte offsets, so malformed
/// multi-byte UTF-8 input like `%aé` can never panic).
pub(crate) fn url_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn dispatch_remote_request(
    request_line: &str,
    snap: &RemoteSnapshot,
    tx: &Sender<RemoteCommand>,
) -> (&'static str, &'static str, String) {
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");

    match path {
        "/" | "/index.html" => ("200 OK", "text/html; charset=utf-8", REMOTE_UI_HTML.to_string()),
        "/api/status" => {
            if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
                return ("405 Method Not Allowed", "text/plain", "Method Not Allowed".into());
            }
            let json = serde_json::to_string(snap).unwrap_or_else(|_| "{}".into());
            ("200 OK", "application/json", json)
        }
        "/api/search" => {
            if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
                return ("405 Method Not Allowed", "text/plain", "Method Not Allowed".into());
            }
            let q = parse_query_param(target, "q")
                .unwrap_or_default()
                .to_lowercase();
            let hits: Vec<&RemoteTrackSummary> = snap
                .catalog_sample
                .iter()
                .filter(|t| {
                    q.is_empty()
                        || t.title.to_lowercase().contains(&q)
                        || t.artist.to_lowercase().contains(&q)
                        || t.album.to_lowercase().contains(&q)
                })
                .take(40)
                .collect();
            let json = serde_json::to_string(&hits).unwrap_or_else(|_| "[]".into());
            ("200 OK", "application/json", json)
        }
        "/api/cmd" => {
            if !method.eq_ignore_ascii_case("POST") {
                return (
                    "405 Method Not Allowed",
                    "application/json",
                    "{\"ok\":false,\"error\":\"POST required\"}".into(),
                );
            }
            let act = parse_query_param(target, "action").unwrap_or_default();
            let val = parse_query_param(target, "val").unwrap_or_default();
            let ok = match act.as_str() {
                "toggle" | "play" | "pause" => tx.send(RemoteCommand::TogglePlayback).is_ok(),
                "next" => tx.send(RemoteCommand::Next).is_ok(),
                "prev" => tx.send(RemoteCommand::Prev).is_ok(),
                "dsp_ab" => tx.send(RemoteCommand::ToggleDspAb).is_ok(),
                "vol" => val
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .map(|v| tx.send(RemoteCommand::SetVolume(v.clamp(0.0, 1.0))).is_ok())
                    .unwrap_or(false),
                "seek" => val
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite())
                    .map(|s| tx.send(RemoteCommand::Seek(s.max(0.0))).is_ok())
                    .unwrap_or(false),
                "play_id" => val
                    .parse::<u64>()
                    .ok()
                    .map(|id| tx.send(RemoteCommand::PlayTrackId(id)).is_ok())
                    .unwrap_or(false),
                "output" => {
                    if val.is_empty() || val == "__default__" {
                        tx.send(RemoteCommand::SelectDevice(None)).is_ok()
                    } else if val == crate::lan_audio::WEB_SINK_DEVICE_ID
                        || snap
                            .outputs
                            .iter()
                            .any(|o| o.id.as_deref() == Some(val.as_str()))
                    {
                        tx.send(RemoteCommand::SelectDevice(Some(val))).is_ok()
                    } else {
                        // Refuse arbitrary unadvertised `lan://...` targets (prevents SSRF)
                        false
                    }
                }
                "refresh_lan" => tx.send(RemoteCommand::RefreshLanDevices).is_ok(),
                _ => false,
            };
            (
                if ok { "200 OK" } else { "400 Bad Request" },
                "application/json",
                format!("{{\"ok\":{ok}}}"),
            )
        }
        _ => ("404 Not Found", "text/plain", "Not Found".into()),
    }
}

fn header_value<'a>(headers_block: &'a str, name: &str) -> Option<&'a str> {
    for line in headers_block.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            return Some(v.trim());
        }
    }
    None
}

fn is_valid_host_and_origin(headers_block: &str, allowed_hosts: &[String]) -> bool {
    let Some(host) = header_value(headers_block, "host") else {
        return false;
    };
    let host_ok = allowed_hosts
        .iter()
        .any(|h| h.eq_ignore_ascii_case(host));
    if !host_ok {
        return false;
    }
    if let Some(origin) = header_value(headers_block, "origin") {
        let expected = format!("http://{host}");
        if !origin.eq_ignore_ascii_case(&expected) {
            return false;
        }
    }
    true
}

fn request_is_authenticated(headers_block: &str, expected_token: &str) -> bool {
    if let Some(auth) = header_value(headers_block, "authorization")
        && let Some(bearer) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        && constant_time_eq(bearer.trim().as_bytes(), expected_token.as_bytes())
    {
        return true;
    }
    if let Some(tok) = header_value(headers_block, "x-txplayer-token")
        && constant_time_eq(tok.trim().as_bytes(), expected_token.as_bytes())
    {
        return true;
    }
    if let Some(cookie_hdr) = header_value(headers_block, "cookie") {
        for part in cookie_hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=')
                && k.trim() == SESSION_COOKIE_NAME
                && constant_time_eq(v.trim().as_bytes(), expected_token.as_bytes())
            {
                return true;
            }
        }
    }
    false
}

fn read_http_request(stream: &mut TcpStream) -> Option<String> {
    let mut buf = vec![0u8; MAX_HTTP_REQ_BYTES];
    let mut total = 0usize;
    let mut hdr_end = None;
    while total < buf.len() {
        match stream.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                    hdr_end = Some(pos + 4);
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if total == 0 {
        return None;
    }
    // If there's a small Content-Length body (e.g. POST /api/pair), finish reading it up to buffer cap
    if let Some(he) = hdr_end {
        let hdr_str = String::from_utf8_lossy(&buf[..he]);
        if let Some(cl_str) = header_value(&hdr_str, "content-length")
            && let Ok(cl) = cl_str.parse::<usize>()
        {
            let target_total = (he + cl).min(buf.len());
            while total < target_total {
                match stream.read(&mut buf[total..target_total]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => total += n,
                }
            }
        }
    }
    Some(String::from_utf8_lossy(&buf[..total]).into_owned())
}

fn handle_http_client(
    mut stream: TcpStream,
    snapshot: &Arc<Mutex<RemoteSnapshot>>,
    tx: &Sender<RemoteCommand>,
    egui_ctx: &Arc<Mutex<Option<eframe::egui::Context>>>,
    expected_token: &str,
    allowed_hosts: &[String],
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(600)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(900)));
    let Some(req) = read_http_request(&mut stream) else {
        return;
    };
    let (headers_block, req_body) = req.split_once("\r\n\r\n").unwrap_or((req.as_str(), ""));
    let line = headers_block.lines().next().unwrap_or("GET / HTTP/1.1");
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");

    if !is_valid_host_and_origin(headers_block, allowed_hosts) {
        let _ = stream.write_all(
            b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden",
        );
        return;
    }

    // Public HTML shell (contains no user/library data; requires pairing before any API calls succeed)
    if path == "/" || path == "/index.html" {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Security-Policy: {CSP_HEADER}\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{REMOTE_UI_HTML}",
            REMOTE_UI_HTML.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    // Token pairing endpoint: exchanges pairing token for an HttpOnly; SameSite=Strict session cookie
    if path == "/api/pair" {
        if !method.eq_ignore_ascii_case("POST") {
            let _ = stream.write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
        let supplied = header_value(headers_block, "x-txplayer-token")
            .map(str::trim)
            .or_else(|| {
                serde_json::from_str::<serde_json::Value>(req_body.trim())
                    .ok()
                    .and_then(|v| v.get("token").and_then(|t| t.as_str()).map(str::to_string))
                    .map(|_| "")
            });
        let body_tok = serde_json::from_str::<serde_json::Value>(req_body.trim())
            .ok()
            .and_then(|v| v.get("token").and_then(|t| t.as_str()).map(str::to_string));
        let candidate = body_tok.as_deref().or(supplied).unwrap_or("").trim();
        if constant_time_eq(candidate.as_bytes(), expected_token.as_bytes()) {
            let body = "{\"ok\":true}";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: {SESSION_COOKIE_NAME}={expected_token}; Path=/; HttpOnly; SameSite=Strict\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        } else {
            let body = "{\"ok\":false,\"error\":\"Invalid pairing token\"}";
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
        return;
    }

    // All remaining `/api/*` endpoints require valid session authentication
    if !request_is_authenticated(headers_block, expected_token) {
        let body = "{\"ok\":false,\"error\":\"Pairing required\"}";
        let resp = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    if path == "/api/stream.wav" {
        let head_only = method.eq_ignore_ascii_case("HEAD");
        let hub = crate::lan_audio::LiveAudioHub::web_sink();
        crate::lan_audio::serve_live_wav_http_client(&mut stream, &hub, head_only, false);
        return;
    }
    if path == "/api/cover.jpg" {
        if let Some(jpeg) = crate::lan_audio::LiveMetaHub::global().cover_jpeg() {
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                jpeg.len()
            );
            if stream.write_all(hdr.as_bytes()).is_ok() && !method.eq_ignore_ascii_case("HEAD") {
                let _ = stream.write_all(&jpeg);
            }
        } else {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        return;
    }

    let snap = snapshot
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let (status, ctype, body) = dispatch_remote_request(line, &snap, tx);
    if path == "/api/cmd"
        && status == "200 OK"
        && let Ok(guard) = egui_ctx.lock()
        && let Some(ctx) = guard.as_ref()
    {
        ctx.request_repaint();
    }
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
}

const REMOTE_UI_HTML: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1">
<title>TxPlayer LAN Remote</title>
<style>
:root{--bg:#0b1114;--card:#10191f;--brd:#1d2b35;--tx:#e8edf2;--mut:#8d97a1;--acc:#2dd4bf;--gold:#e6b85c}
*{box-sizing:border-box}body{margin:0;padding:18px;background:var(--bg);color:var(--tx);font:15px/1.45 -apple-system,BlinkMacSystemFont,sans-serif;max-width:520px;margin-inline:auto}
.top{display:flex;justify-content:space-between;align-items:center;margin-bottom:14px}
.brand{font-weight:700;letter-spacing:.02em}.badge{font:600 11px ui-monospace,monospace;color:var(--gold);border:1px solid rgba(230,184,92,.4);background:rgba(230,184,92,.12);padding:2px 8px;border-radius:99px}
.card{background:var(--card);border:1px solid var(--brd);border-radius:12px;padding:16px;margin-bottom:12px}
.title{font-size:18px;font-weight:700;margin:0 0 2px}.sub{color:var(--mut);font-size:13px;margin:0 0 8px}
.sig{font:11.5px ui-monospace,monospace;color:var(--acc);padding:5px 8px;background:rgba(45,212,191,.1);border:1px solid rgba(45,212,191,.28);border-radius:7px;margin-bottom:12px}
.ctrls{display:flex;gap:8px;justify-content:center;margin:10px 0}
button{background:#15222b;color:var(--tx);border:1px solid var(--brd);border-radius:9px;padding:10px 16px;font-size:15px;font-weight:600;cursor:pointer}
button.pri{background:var(--acc);color:#041614;border-color:var(--acc);min-width:110px}
input[type=range]{width:100%;accent-color:var(--acc)}
.row{display:flex;justify-content:space-between;font:11.5px ui-monospace,monospace;color:var(--mut)}
.search{width:100%;padding:9px 12px;border-radius:8px;border:1px solid var(--brd);background:var(--bg);color:var(--tx);margin-bottom:8px}
.item{padding:8px 6px;border-bottom:1px solid var(--brd);cursor:pointer;display:flex;justify-content:space-between;gap:8px;align-items:center}
.item:last-child{border:none}.item small{color:var(--mut);display:block;font-size:12px}.fmt{font:10.5px ui-monospace,monospace;color:var(--gold);white-space:nowrap}
</style></head><body>
<div class="top"><span class="brand">TxPlayer · LAN Remote</span><span class="badge">PAIRED WI-FI</span></div>
<div class="card" id="pairCard" style="display:none">
  <div class="title" style="font-size:15px;margin-bottom:6px">Pair With TxPlayer</div>
  <div class="sub">Paste the pairing token shown in TxPlayer Settings → LAN Remote.</div>
  <input class="search" id="pairTok" placeholder="32-char pairing token" autocomplete="off">
  <button class="pri" id="pairBtn" style="width:100%">Pair Device</button>
  <div class="sub" id="pairErr" style="color:#f87171;margin-top:6px"></div>
</div>
<div id="mainUi">
<div class="card">
  <div style="display:flex;gap:12px;align-items:center;margin-bottom:10px">
    <img id="cov" style="width:64px;height:64px;border-radius:8px;object-fit:cover;border:1px solid var(--brd);display:none" alt="">
    <div style="min-width:0;flex:1">
      <div class="title" id="t">Not Playing</div>
      <div class="sub" id="a">—</div>
    </div>
  </div>
  <div class="sig" id="s">Signal Path: Standby</div>
  <input id="seek" type="range" min="0" max="100" value="0">
  <div class="row"><span id="pos">0:00</span><span id="dur">0:00</span></div>
  <div class="ctrls">
    <button id="btnPrev">⏮</button>
    <button class="pri" id="pp">Play</button>
    <button id="btnNext">⏭</button>
    <button id="dsp">DSP A/B</button>
  </div>
  <div class="row"><span>Volume</span><span id="vl">100%</span></div>
  <input id="vol" type="range" min="0" max="100" value="100">
</div>
<div class="card">
  <div class="row" style="margin-bottom:6px"><span>OUTPUT SPEAKER (LOCAL &amp; LAN)</span><a href="#" id="refreshLan" style="color:var(--acc);text-decoration:none">Refresh LAN</a></div>
  <select id="out" class="search"></select>
  <div class="ctrls" style="margin:4px 0 0">
    <button id="listen" style="width:100%">🔊 Play Audio on This Device (Web Sink)</button>
  </div>
  <audio id="aud" preload="none" style="display:none"></audio>
</div>
<div class="card">
  <input class="search" id="q" placeholder="Search library tracks…">
  <div id="list"></div>
</div>
</div>
<script>
const $=id=>document.getElementById(id);
const fmt=s=>{s=Math.max(0,Math.floor(s||0));return Math.floor(s/60)+':'+String(s%60).padStart(2,'0')};
let busy=false, listening=false, lastGen=0, lastMetaGen=0, outSig='', paired=false;
function showPair(msg){$('pairCard').style.display='block';$('mainUi').style.display='none';if(msg)$('pairErr').textContent=msg;}
function showMain(){$('pairCard').style.display='none';$('mainUi').style.display='block';paired=true;}
async function tryPair(tok){
  const r=await fetch('/api/pair',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({token:tok.trim()})});
  if(r.ok){showMain();poll();doSearch();return true;}
  showPair('Invalid pairing token');return false;
}
async function cmd(a,v){
  const r=await fetch('/api/cmd?action='+encodeURIComponent(a)+(v!==undefined?'&val='+encodeURIComponent(v):''),{method:'POST'});
  if(r.status===401){showPair('Session expired — please re-pair.');return;}
  poll();
}
async function toggleWebSink(){
  const aud=$('aud');
  if(!listening){
    listening=true;
    await cmd('output','lan://websink/remote');
    aud.src='/api/stream.wav?t='+Date.now();
    try{await aud.play();}catch(_){}
    $('listen').textContent='⏹ Stop Listening on This Device';
    $('listen').className='pri';
  }else{
    listening=false;
    aud.pause(); aud.removeAttribute('src'); aud.load();
    await cmd('output','__default__');
    $('listen').textContent='🔊 Play Audio on This Device (Web Sink)';
    $('listen').className='';
  }
}
$('btnPrev').addEventListener('click',()=>cmd('prev'));
$('pp').addEventListener('click',()=>cmd('toggle'));
$('btnNext').addEventListener('click',()=>cmd('next'));
$('dsp').addEventListener('click',()=>cmd('dsp_ab'));
$('refreshLan').addEventListener('click',e=>{e.preventDefault();cmd('refresh_lan');});
$('out').addEventListener('change',e=>cmd('output',e.target.value));
$('listen').addEventListener('click',toggleWebSink);
$('vol').addEventListener('change',e=>cmd('vol',(e.target.value/100).toFixed(2)));
$('seek').addEventListener('change',e=>cmd('seek',e.target.value));
$('q').addEventListener('input',doSearch);
$('pairBtn').addEventListener('click',()=>tryPair($('pairTok').value));
async function doSearch(){
  const r=await fetch('/api/search?q='+encodeURIComponent($('q').value));
  if(r.status===401){showPair();return;}
  const items=await r.json();
  const list=$('list');
  list.replaceChildren();
  for(const x of items.slice(0,20)){
    const row=document.createElement('div');
    row.className='item';
    row.addEventListener('click',()=>cmd('play_id',x.id));
    const info=document.createElement('div');
    const title=document.createElement('strong');
    title.textContent=x.title||'';
    const sub=document.createElement('small');
    sub.textContent=(x.artist||'')+' · '+(x.album||'');
    info.append(title,sub);
    const fmtEl=document.createElement('span');
    fmtEl.className='fmt';
    fmtEl.textContent=(x.format||'')+(x.dr?' · DR'+x.dr:'');
    row.append(info,fmtEl);
    list.append(row);
  }
}
async function poll(){
  if(busy)return; busy=true;
  try{
    const r=await fetch('/api/status');
    if(r.status===401){showPair();busy=false;return;}
    if(!paired)showMain();
    const d=await r.json();
    $('t').textContent=d.current?d.current.title:'Standby';
    $('a').textContent=d.current?(d.current.artist+' · '+d.current.album):'Select a track below';
    if(d.has_cover){
      if(d.meta_gen!==lastMetaGen){lastMetaGen=d.meta_gen;$('cov').src='/api/cover.jpg?m='+d.meta_gen;}
      $('cov').style.display='block';
    }else{$('cov').style.display='none';}
    $('s').textContent=d.signal_path||('DSP: '+d.dsp_summary);
    $('pp').textContent=d.playing?'Pause':'Play';
    $('dsp').textContent=d.dsp_active?'DSP: ON':'DSP: OFF';
    $('seek').max=Math.max(1,Math.floor(d.duration||1)); $('seek').value=Math.floor(d.position||0);
    $('pos').textContent=fmt(d.position); $('dur').textContent=fmt(d.duration);
    $('vol').value=Math.round((d.volume||0)*100); $('vl').textContent=$('vol').value+'%';
    if(Array.isArray(d.outputs)){
      const sig=JSON.stringify(d.outputs);
      if(sig!==outSig){
        outSig=sig;
        const sel=$('out');
        sel.replaceChildren();
        for(const o of d.outputs){
          const opt=new Option((o.is_lan?'📡 ':'')+(o.label||''), o.id===null?'__default__':String(o.id), false, !!o.active);
          sel.add(opt);
        }
      }
    }
    if(listening && d.stream_gen && d.stream_gen!==lastGen){
      lastGen=d.stream_gen;
      const aud=$('aud');
      aud.src='/api/stream.wav?g='+d.stream_gen+'&t='+Date.now();
      aud.play().catch(()=>{});
    }
  }catch(_){}
  busy=false;
}
(async function init(){
  const m=location.hash.match(/token=([0-9a-fA-F]{16,64})/);
  if(m){
    history.replaceState(null,'','/');
    await tryPair(m[1]);
  }else{
    await poll();
    if(paired)doSearch();
  }
  setInterval(()=>{if(paired)poll();}, 1200);
})();
</script></body></html>"##;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> RemoteSnapshot {
        RemoteSnapshot {
            playing: true,
            position: 42.0,
            duration: 210.0,
            volume: 0.85,
            dsp_active: true,
            dsp_summary: "EQ (Classical)".into(),
            signal_path: "FLAC 24/96 · Exclusive".into(),
            current: Some(RemoteTrackSummary {
                id: 1,
                title: "Moonlight Sonata".into(),
                artist: "Maurizio Pollini".into(),
                album: "Beethoven Sonatas".into(),
                format: "FLAC · 24/96".into(),
                dr: Some(14),
            }),
            queue: Vec::new(),
            catalog_sample: vec![RemoteTrackSummary {
                id: 1,
                title: "Moonlight Sonata".into(),
                artist: "Maurizio Pollini".into(),
                album: "Beethoven Sonatas".into(),
                format: "FLAC · 24/96".into(),
                dr: Some(14),
            }],
            outputs: vec![RemoteOutputOption {
                id: Some("lan://txlink/192.168.1.50:7880".into()),
                label: "Klipsch R-41PM [TxLink]".into(),
                active: true,
                is_lan: true,
            }],
            web_sink_active: false,
            stream_gen: 1,
            has_cover: false,
            meta_gen: 1,
        }
    }

    #[test]
    fn remote_http_dispatcher_serves_status_search_and_commands() {
        let (tx, rx) = unbounded();
        let snap = sample_snapshot();

        let (st, ct, body) = dispatch_remote_request("GET /api/status HTTP/1.1", &snap, &tx);
        assert_eq!(st, "200 OK");
        assert_eq!(ct, "application/json");
        assert!(body.contains("Moonlight Sonata"));

        let (st2, _, body2) =
            dispatch_remote_request("GET /api/search?q=pollini HTTP/1.1", &snap, &tx);
        assert_eq!(st2, "200 OK");
        assert!(body2.contains("Beethoven Sonatas"));

        let (st3, _, _) =
            dispatch_remote_request("POST /api/cmd?action=dsp_ab HTTP/1.1", &snap, &tx);
        assert_eq!(st3, "200 OK");
        assert!(matches!(rx.try_recv(), Ok(RemoteCommand::ToggleDspAb)));

        let (st4, _, _) =
            dispatch_remote_request("POST /api/cmd?action=vol&val=0.65 HTTP/1.1", &snap, &tx);
        assert_eq!(st4, "200 OK");
        match rx.try_recv() {
            Ok(RemoteCommand::SetVolume(v)) => assert!((v - 0.65).abs() < 1e-4),
            other => panic!("unexpected cmd: {other:?}"),
        }

        let (st5, _, _) = dispatch_remote_request(
            "POST /api/cmd?action=output&val=lan%3A%2F%2Ftxlink%2F192.168.1.50%3A7880 HTTP/1.1",
            &snap,
            &tx,
        );
        assert_eq!(st5, "200 OK");
        match rx.try_recv() {
            Ok(RemoteCommand::SelectDevice(Some(id))) => {
                assert_eq!(id, "lan://txlink/192.168.1.50:7880");
            }
            other => panic!("unexpected cmd: {other:?}"),
        }

        let (st6, _, _) =
            dispatch_remote_request("POST /api/cmd?action=refresh_lan HTTP/1.1", &snap, &tx);
        assert_eq!(st6, "200 OK");
        assert!(matches!(rx.try_recv(), Ok(RemoteCommand::RefreshLanDevices)));
    }

    #[test]
    fn remote_security_rejects_get_cmd_ssrf_nan_and_multibyte_percent() {
        let (tx, rx) = unbounded();
        let snap = sample_snapshot();

        // GET /api/cmd must be rejected (anti-CSRF)
        let (st_get, _, _) =
            dispatch_remote_request("GET /api/cmd?action=toggle HTTP/1.1", &snap, &tx);
        assert_eq!(st_get, "405 Method Not Allowed");
        assert!(rx.try_recv().is_err());

        // Arbitrary unadvertised lan:// device must be rejected (anti-SSRF)
        let (st_ssrf, _, _) = dispatch_remote_request(
            "POST /api/cmd?action=output&val=lan%3A%2F%2Ftxlink%2F10.0.0.99%3A9999 HTTP/1.1",
            &snap,
            &tx,
        );
        assert_eq!(st_ssrf, "400 Bad Request");
        assert!(rx.try_recv().is_err());

        // NaN volume and Infinity seek must be rejected
        let (st_nan, _, _) =
            dispatch_remote_request("POST /api/cmd?action=vol&val=NaN HTTP/1.1", &snap, &tx);
        assert_eq!(st_nan, "400 Bad Request");
        let (st_inf, _, _) =
            dispatch_remote_request("POST /api/cmd?action=seek&val=inf HTTP/1.1", &snap, &tx);
        assert_eq!(st_inf, "400 Bad Request");

        // Multi-byte UTF-8 right after '%' must never panic
        assert_eq!(url_decode("%aé"), "%aé");
        assert_eq!(url_decode("%\u{FFFD}"), "%\u{FFFD}");

        // Host/Origin and constant-time auth checks
        let hosts = vec!["192.168.1.10:7878".to_string(), "127.0.0.1:7878".to_string()];
        assert!(is_valid_host_and_origin(
            "POST /api/cmd HTTP/1.1\r\nHost: 192.168.1.10:7878\r\nOrigin: http://192.168.1.10:7878",
            &hosts
        ));
        assert!(!is_valid_host_and_origin(
            "POST /api/cmd HTTP/1.1\r\nHost: evil.rebind.example:7878",
            &hosts
        ));
        assert!(!is_valid_host_and_origin(
            "POST /api/cmd HTTP/1.1\r\nHost: 127.0.0.1:7878\r\nOrigin: https://evil.example",
            &hosts
        ));
        assert!(request_is_authenticated(
            "GET /api/status HTTP/1.1\r\nCookie: txp_session=abcdef",
            "abcdef"
        ));
        assert!(!request_is_authenticated(
            "GET /api/status HTTP/1.1\r\nCookie: txp_session=wrong",
            "abcdef"
        ));
    }
}
