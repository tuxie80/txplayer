//! CLI file-association launch parsing & single-instance loopback IPC.
//!
//! When a user double-clicks one or more associated audio files in Windows Explorer
//! (or opens files via Linux `.desktop` / CLI), the OS passes those file paths as
//! positional arguments to `txplayer`.
//!
//! - If another TxPlayer instance is already running, the new process forwards the
//!   paths over localhost loopback (`127.0.0.1`) to the running instance and exits
//!   immediately so no duplicate windows spawn.
//! - Windows Explorer multi-file open spawns one process per selected file in rapid
//!   succession; forwarding + burst coalescing in `TxPlayerApp` collects every
//!   selected file into the active queue while starting playback on track #1 right away.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, TrySendError, bounded};
use eframe::egui;

const HANDSHAKE_PREFIX: &str = "TXPLAYER_OPEN_V1 ";
const PATH_PREFIX: &str = "PATH:";
const END_MARKER: &str = "END";
const MAX_IPC_LINE_BYTES: usize = 8 * 1024;
const MAX_IPC_PATHS: usize = 1024;

/// Returns the default single-instance discovery file path (`<data_dir>/instance.port`).
pub fn instance_port_file() -> PathBuf {
    crate::library::data_directory().join("instance.port")
}

/// Extracts audio / playlist / folder paths passed on the command line (both positional
/// OS file-association arguments and explicit `--play <path>`), ignoring known flags.
pub fn extract_cli_launch_paths(args: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut i = 1usize;
    let mut after_double_dash = false;

    while i < args.len() {
        let arg = &args[i];
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
                i += 1;
                continue;
            }
            if arg == "--play" {
                if let Some(val) = args.get(i + 1)
                    && let Some(p) = normalize_cli_path(val)
                {
                    out.push(p);
                }
                i += 2;
                continue;
            }
            if matches!(
                arg.as_str(),
                "--theme" | "--vis-mode" | "--open-settings" | "--screenshot"
            ) {
                i += 2;
                continue;
            }
            if matches!(
                arg.as_str(),
                "--compact"
                    | "--full"
                    | "--demo-piano"
                    | "--demo-spectrogram"
                    | "--open-insights"
                    | "--open-help"
                    | "--open-abx"
            ) || arg.starts_with("-psn_")
            {
                i += 1;
                continue;
            }
            if arg.starts_with("--") {
                i += 1;
                continue;
            }
        }

        if let Some(p) = normalize_cli_path(arg) {
            out.push(p);
        }
        i += 1;
    }

    out
}

fn normalize_cli_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let stripped = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode(stripped);
        // Strip leading slash before Windows drive letters like `/C:/Music/track.flac`
        let bytes = decoded.as_bytes();
        let cleaned = if bytes.len() >= 3 && bytes[0] == b'/' && bytes[2] == b':' {
            &decoded[1..]
        } else {
            decoded.as_str()
        };
        if cleaned.is_empty() {
            None
        } else {
            Some(PathBuf::from(cleaned))
        }
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn generate_ipc_token() -> String {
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

fn ipc_escape_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            '\0' => out.push_str("%00"),
            c => out.push(c),
        }
    }
    out
}

enum LineRead {
    Line(String),
    Eof,
    TooLong,
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> LineRead {
    let mut buf = Vec::with_capacity(256);
    let mut limited = reader.by_ref().take((max_bytes + 1) as u64);
    match limited.read_until(b'\n', &mut buf) {
        Ok(0) | Err(_) => LineRead::Eof,
        Ok(_) if buf.len() > max_bytes => LineRead::TooLong,
        Ok(_) => LineRead::Line(String::from_utf8_lossy(&buf).into_owned()),
    }
}

fn encode_ipc_request_raw(token: &str, paths: &[PathBuf]) -> String {
    let mut payload = format!("{HANDSHAKE_PREFIX}{token}\n");
    for path in paths.iter().take(MAX_IPC_PATHS) {
        let s = path.to_string_lossy();
        if !s.is_empty() {
            payload.push_str(PATH_PREFIX);
            payload.push_str(&ipc_escape_path(&s));
            payload.push('\n');
        }
    }
    payload.push_str(END_MARKER);
    payload.push('\n');
    payload
}

fn encode_ipc_request(token: &str, paths: &[PathBuf]) -> String {
    let resolved: Vec<PathBuf> = paths
        .iter()
        .take(MAX_IPC_PATHS)
        .map(|path| {
            // Resolve relative paths against this child process's CWD before forwarding
            if path.is_relative() {
                std::env::current_dir()
                    .map(|cwd| cwd.join(path))
                    .unwrap_or_else(|_| path.clone())
            } else {
                path.clone()
            }
        })
        .collect();
    encode_ipc_request_raw(token, &resolved)
}

fn process_ipc_request<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    expected_header: &str,
) -> Option<Vec<PathBuf>> {
    let LineRead::Line(header) = read_bounded_line(reader, MAX_IPC_LINE_BYTES) else {
        return None;
    };
    if !constant_time_eq(header.trim().as_bytes(), expected_header.as_bytes()) {
        return None;
    }
    let mut paths = Vec::new();
    loop {
        let line = match read_bounded_line(reader, MAX_IPC_LINE_BYTES) {
            LineRead::Line(l) => l,
            LineRead::Eof => break,
            LineRead::TooLong => return None,
        };
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == END_MARKER {
            break;
        }
        if paths.len() >= MAX_IPC_PATHS {
            break;
        }
        if let Some(encoded) = trimmed.strip_prefix(PATH_PREFIX) {
            let decoded = percent_decode(encoded).replace('\0', "");
            if !decoded.is_empty() {
                paths.push(PathBuf::from(decoded));
            }
        } else if !trimmed.is_empty() {
            paths.push(PathBuf::from(trimmed));
        }
    }
    let _ = writer.write_all(b"OK\n");
    let _ = writer.flush();
    Some(paths)
}

/// Attempts to forward `paths` (or a window-focus ping if empty) to an already-running
/// TxPlayer instance. Returns `true` if the running instance acknowledged receipt.
pub fn try_forward_to_running_instance(port_file: &Path, paths: &[PathBuf]) -> bool {
    let Ok(text) = fs::read_to_string(port_file) else {
        return false;
    };
    let mut lines = text.lines();
    let Some(port) = lines.next().and_then(|s| s.trim().parse::<u16>().ok()) else {
        return false;
    };
    let Some(token) = lines.next().map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(250)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));

    let payload = encode_ipc_request(token, paths);
    if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }

    let mut reader = BufReader::new(stream);
    matches!(read_bounded_line(&mut reader, 256), LineRead::Line(resp) if resp.trim() == "OK")
}

/// Loopback IPC server owned by the primary TxPlayer instance.
pub struct SingleInstanceServer {
    pub rx: Receiver<Vec<PathBuf>>,
    port_file: PathBuf,
    port: u16,
    token: String,
    egui_ctx: Arc<Mutex<Option<egui::Context>>>,
    stop_flag: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl SingleInstanceServer {
    pub fn start(port_file: PathBuf) -> Option<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        let token = generate_ipc_token();

        let content = format!("{port}\n{token}\n");
        let _ = crate::platform::atomic_write_bytes(&port_file, content.as_bytes());

        let (tx, rx) = bounded::<Vec<PathBuf>>(64);
        let egui_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
        let thread_ctx = Arc::clone(&egui_ctx);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop_flag);
        let expected_header = format!("{HANDSHAKE_PREFIX}{token}");

        let join = thread::Builder::new()
            .name("txplayer-ipc".into())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                    let Ok(mut writer) = stream.try_clone() else {
                        continue;
                    };
                    let mut reader = BufReader::new(stream);
                    let Some(paths) =
                        process_ipc_request(&mut reader, &mut writer, &expected_header)
                    else {
                        continue;
                    };

                    match tx.try_send(paths) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                    if let Ok(guard) = thread_ctx.lock()
                        && let Some(ctx) = guard.as_ref()
                    {
                        ctx.request_repaint();
                    }
                }
            })
            .ok()?;

        Some(Self {
            rx,
            port_file,
            port,
            token,
            egui_ctx,
            stop_flag,
            join: Some(join),
        })
    }

    pub fn attach_egui_ctx(&self, ctx: egui::Context) {
        if let Ok(mut guard) = self.egui_ctx.lock() {
            *guard = Some(ctx);
        }
    }
}

impl Drop for SingleInstanceServer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(150));
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        if let Ok(text) = fs::read_to_string(&self.port_file)
            && text.contains(&self.token)
        {
            let _ = fs::remove_file(&self.port_file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn extracts_positional_files_and_skips_known_flags() {
        let args = vec![
            "txplayer.exe".into(),
            "--theme".into(),
            "solarized-dark".into(),
            "--compact".into(),
            r"C:\Music\01 Nocturne.flac".into(),
            "file:///C:/Music/02%20Etude.flac".into(),
            "--play".into(),
            r"C:\Music\03 Prelude.mp3".into(),
        ];
        let paths = extract_cli_launch_paths(&args);
        assert_eq!(
            paths,
            vec![
                PathBuf::from(r"C:\Music\01 Nocturne.flac"),
                PathBuf::from("C:/Music/02 Etude.flac"),
                PathBuf::from(r"C:\Music\03 Prelude.mp3"),
            ]
        );
    }

    #[test]
    fn ipc_protocol_roundtrips_multiple_paths_and_rejects_wrong_token() {
        let token = generate_ipc_token();
        assert_eq!(token.len(), 32);
        let expected_header = format!("{HANDSHAKE_PREFIX}{token}");
        let base = std::env::temp_dir();
        let sent = vec![base.join("01 track.flac"), base.join("02 track 100%.flac")];
        let payload = encode_ipc_request(&token, &sent);

        let mut reader = Cursor::new(payload.as_bytes());
        let mut resp = Vec::new();
        let parsed = process_ipc_request(&mut reader, &mut resp, &expected_header)
            .expect("valid token should succeed");
        assert_eq!(parsed, sent);
        assert_eq!(String::from_utf8_lossy(&resp), "OK\n");

        // Wrong 128-bit token must be rejected
        let mut bad_reader = Cursor::new(payload.as_bytes());
        let mut bad_resp = Vec::new();
        let wrong_header = format!("{HANDSHAKE_PREFIX}{}", "0".repeat(32));
        assert!(process_ipc_request(&mut bad_reader, &mut bad_resp, &wrong_header).is_none());
        assert!(bad_resp.is_empty());
    }

    #[test]
    fn ipc_framing_roundtrips_literal_end_path_without_truncating() {
        let token = generate_ipc_token();
        let expected_header = format!("{HANDSHAKE_PREFIX}{token}");
        let sent = vec![
            PathBuf::from("END"),
            PathBuf::from("after_end.flac"),
        ];
        let payload = encode_ipc_request_raw(&token, &sent);
        let mut reader = Cursor::new(payload.as_bytes());
        let mut resp = Vec::new();
        let parsed = process_ipc_request(&mut reader, &mut resp, &expected_header)
            .expect("literal END path must round-trip cleanly");
        assert_eq!(parsed, sent);

        // Oversized (> 8 KiB) line must be rejected
        let huge = format!(
            "{HANDSHAKE_PREFIX}{token}\nPATH:{}\n{END_MARKER}\n",
            "a".repeat(MAX_IPC_LINE_BYTES + 64)
        );
        let mut huge_reader = Cursor::new(huge.as_bytes());
        let mut huge_resp = Vec::new();
        assert!(process_ipc_request(&mut huge_reader, &mut huge_resp, &expected_header).is_none());
        assert!(huge_resp.is_empty());
    }

    #[test]
    fn single_instance_server_forwards_and_shuts_down_cleanly_on_drop() {
        let port_file = std::env::temp_dir().join(format!(
            "txplayer_ipc_drop_test_{}.port",
            std::process::id()
        ));
        let _ = fs::remove_file(&port_file);

        let server = SingleInstanceServer::start(port_file.clone()).expect("start IPC server");
        assert!(port_file.exists());
        let content = fs::read_to_string(&port_file).expect("read port file");
        let token_line = content.lines().nth(1).expect("token line");
        assert_eq!(token_line.len(), 32, "IPC token must be 128-bit hex");

        let sent = vec![std::env::temp_dir().join("ipc_test_track.flac")];
        assert!(try_forward_to_running_instance(&port_file, &sent));
        let received = server
            .rx
            .recv_timeout(Duration::from_secs(1))
            .expect("server should receive forwarded paths");
        assert_eq!(received, sent);

        drop(server);
        assert!(
            !port_file.exists(),
            "Drop must join listener thread and remove port file"
        );
    }
}
