//! Pure-Rust Google Cast V2 client over TLS (`native-tls`) with lightweight inline Protobuf.
//!
//! Connects to Chromecast / Google TV / WiiM Pro / Cast-enabled speakers on port `8009`,
//! launches the Default Media Receiver (`CC1AD845`), and loads TxPlayer's local HTTP
//! lossless WAV stream (`audio/wav`, up to 24-bit / 96 kHz) with automatic PING/PONG heartbeat.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use native_tls::{TlsConnector, TlsStream};
use serde_json::{Value, json};

use crate::lan_audio::connect_tcp_with_timeout;

pub const CAST_DEFAULT_PORT: u16 = 8009;
const DEFAULT_MEDIA_RECEIVER_APP_ID: &str = "CC1AD845";
const SENDER_ID: &str = "sender-txplayer";
const RECEIVER_ID: &str = "receiver-0";

const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";

/// Wire-level Google Cast V2 `CastMessage` protobuf envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastMessage {
    pub source_id: String,
    pub destination_id: String,
    pub namespace: String,
    pub payload_utf8: String,
}

fn write_varint(mut val: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() && shift < 64 {
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

fn write_pb_string(field_num: u8, s: &str, out: &mut Vec<u8>) {
    let tag = ((field_num as u64) << 3) | 2;
    write_varint(tag, out);
    write_varint(s.len() as u64, out);
    out.extend_from_slice(s.as_bytes());
}

impl CastMessage {
    /// Serializes into Protobuf wire bytes (without the 4-byte CastV2 TCP length prefix).
    pub fn encode_protobuf(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            self.source_id.len()
                + self.destination_id.len()
                + self.namespace.len()
                + self.payload_utf8.len()
                + 24,
        );
        // field 1: protocol_version = 0 (CASTV2_1_0)
        write_varint(1 << 3, &mut out);
        write_varint(0, &mut out);
        // field 2: source_id
        write_pb_string(2, &self.source_id, &mut out);
        // field 3: destination_id
        write_pb_string(3, &self.destination_id, &mut out);
        // field 4: namespace
        write_pb_string(4, &self.namespace, &mut out);
        // field 5: payload_type = 0 (STRING)
        write_varint(5 << 3, &mut out);
        write_varint(0, &mut out);
        // field 6: payload_utf8
        write_pb_string(6, &self.payload_utf8, &mut out);
        out
    }

    pub fn decode_protobuf(buf: &[u8]) -> Result<Self> {
        let mut pos = 0usize;
        let mut source_id = String::new();
        let mut destination_id = String::new();
        let mut namespace = String::new();
        let mut payload_utf8 = String::new();

        while pos < buf.len() {
            let tag = read_varint(buf, &mut pos)
                .ok_or_else(|| anyhow!("Truncated CastV2 protobuf tag"))?;
            let field_num = tag >> 3;
            let wire_type = tag & 0x07;
            match wire_type {
                0 => {
                    let _ = read_varint(buf, &mut pos)
                        .ok_or_else(|| anyhow!("Truncated CastV2 varint"))?;
                }
                2 => {
                    let raw_len = read_varint(buf, &mut pos)
                        .ok_or_else(|| anyhow!("Truncated CastV2 length"))?;
                    let len = usize::try_from(raw_len)
                        .map_err(|_| anyhow!("CastV2 field length overflow"))?;
                    let end = pos
                        .checked_add(len)
                        .filter(|&e| e <= buf.len())
                        .ok_or_else(|| anyhow!("CastV2 field length exceeds payload"))?;
                    let slice = &buf[pos..end];
                    pos = end;
                    let text = String::from_utf8_lossy(slice).into_owned();
                    match field_num {
                        2 => source_id = text,
                        3 => destination_id = text,
                        4 => namespace = text,
                        6 => payload_utf8 = text,
                        _ => {}
                    }
                }
                1 => {
                    if pos.checked_add(8).is_none_or(|e| e > buf.len()) {
                        return Err(anyhow!("Truncated 64-bit CastV2 field"));
                    }
                    pos += 8;
                }
                5 => {
                    if pos.checked_add(4).is_none_or(|e| e > buf.len()) {
                        return Err(anyhow!("Truncated 32-bit CastV2 field"));
                    }
                    pos += 4;
                }
                _ => return Err(anyhow!("Unsupported CastV2 wire type {wire_type}")),
            }
        }

        Ok(Self {
            source_id,
            destination_id,
            namespace,
            payload_utf8,
        })
    }
}

/// Compact pure-Rust FIPS 180-4 SHA-256 hex digest for Chromecast TLS certificate TOFU pinning.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let o = i * 4;
            *slot = u32::from_be_bytes([block[o], block[o + 1], block[o + 2], block[o + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for (i, &wi) in w.iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut hex = String::with_capacity(64);
    for word in state {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

static CAST_CERT_TOFU: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

/// Logs the peer Chromecast TLS certificate SHA-256 fingerprint and checks TOFU consistency
/// within the current session for `endpoint` (`host:port`). Returns `false` if the fingerprint
/// changed from a previously observed certificate for the same endpoint.
fn check_and_record_cast_tofu(endpoint: &str, fingerprint: &str) -> bool {
    let map = CAST_CERT_TOFU.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut guard) = map.lock() else {
        return true;
    };
    let key = endpoint.to_ascii_lowercase();
    match guard.get(&key) {
        None => {
            guard.insert(key, fingerprint.to_string());
            crate::debug_log::info(format!(
                "Cast TLS TOFU pinned {endpoint} SHA-256={fingerprint}"
            ));
            true
        }
        Some(prev) if prev == fingerprint => {
            crate::debug_log::info(format!(
                "Cast TLS TOFU verified {endpoint} SHA-256={fingerprint}"
            ));
            true
        }
        Some(prev) => {
            let prev_fp = prev.clone();
            guard.insert(key, fingerprint.to_string());
            crate::debug_log::warn(format!(
                "Cast TLS certificate fingerprint CHANGED for {endpoint}! previous={prev_fp}, current={fingerprint}"
            ));
            false
        }
    }
}

trait CastTransport: Read {
    fn get_read_timeout(&self) -> Option<Duration>;
    fn set_read_timeout(&self, dur: Option<Duration>);
}

impl CastTransport for TlsStream<TcpStream> {
    fn get_read_timeout(&self) -> Option<Duration> {
        self.get_ref().read_timeout().ok().flatten()
    }

    fn set_read_timeout(&self, dur: Option<Duration>) {
        let _ = self.get_ref().set_read_timeout(dur);
    }
}

/// Incrementally reads a 4-byte length-prefixed CastV2 frame using `read()` so a short timeout
/// never drops 1..3 already-received header bytes and desyncs the TLS stream.
fn read_cast_frame<T: CastTransport>(
    stream: &mut T,
    hdr_buf: &mut [u8; 4],
    hdr_filled: &mut usize,
) -> Result<Option<CastMessage>> {
    let prev_to = stream.get_read_timeout();
    let mut extended_timeout = false;

    while *hdr_filled < 4 {
        if *hdr_filled >= 1 && !extended_timeout {
            stream.set_read_timeout(Some(Duration::from_secs(2)));
            extended_timeout = true;
        }
        match stream.read(&mut hdr_buf[*hdr_filled..]) {
            Ok(0) => {
                if extended_timeout {
                    stream.set_read_timeout(prev_to);
                }
                return Err(anyhow!("CastV2 peer closed connection"));
            }
            Ok(n) => {
                *hdr_filled += n;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if extended_timeout {
                    stream.set_read_timeout(prev_to);
                }
                return Ok(None);
            }
            Err(e) => {
                if extended_timeout {
                    stream.set_read_timeout(prev_to);
                }
                return Err(e.into());
            }
        }
    }

    let len = u32::from_be_bytes(*hdr_buf) as usize;
    *hdr_filled = 0;
    if len == 0 || len > 512 * 1024 {
        if extended_timeout {
            stream.set_read_timeout(prev_to);
        }
        return Err(anyhow!("Invalid CastV2 frame size: {len}"));
    }

    let mut body = vec![0u8; len];
    if !extended_timeout {
        stream.set_read_timeout(Some(Duration::from_secs(2)));
    }
    let res = stream.read_exact(&mut body);
    stream.set_read_timeout(prev_to);
    res?;
    Ok(Some(CastMessage::decode_protobuf(&body)?))
}

/// Active Google Cast V2 session connected over TLS to a Chromecast / Cast speaker.
pub struct CastClient {
    tls: TlsStream<TcpStream>,
    hdr_buf: [u8; 4],
    hdr_filled: usize,
    transport_id: String,
    media_session_id: Option<i64>,
    req_id: u64,
    last_ping: Instant,
}

impl CastClient {
    pub fn connect(address: &str) -> Result<Self> {
        let host = address
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(address);
        let tcp = connect_tcp_with_timeout(address, Duration::from_secs(3))
            .with_context(|| format!("Connecting to Chromecast at {address}"))?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(Duration::from_millis(600)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(3)));

        // Chromecast LAN devices present self-signed certificates on port 8009
        let connector = TlsConnector::builder()
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true)
            .build()
            .context("Initializing TLS connector for Chromecast")?;
        let tls = connector
            .connect(host, tcp)
            .with_context(|| format!("TLS handshake failed with Chromecast at {address}"))?;

        if let Ok(Some(cert)) = tls.peer_certificate()
            && let Ok(der) = cert.to_der()
        {
            let fp = sha256_hex(&der);
            let _ = check_and_record_cast_tofu(address, &fp);
        }

        let mut client = Self {
            tls,
            hdr_buf: [0u8; 4],
            hdr_filled: 0,
            transport_id: String::new(),
            media_session_id: None,
            req_id: 1,
            last_ping: Instant::now(),
        };

        // 1) Virtual connection to receiver-0
        client.send_json(RECEIVER_ID, NS_CONNECTION, &json!({ "type": "CONNECT" }))?;

        // 2) Launch Default Media Receiver app
        let launch_req = client.next_req_id();
        client.send_json(
            RECEIVER_ID,
            NS_RECEIVER,
            &json!({
                "type": "LAUNCH",
                "appId": DEFAULT_MEDIA_RECEIVER_APP_ID,
                "requestId": launch_req,
            }),
        )?;

        // 3) Wait up to 6s for RECEIVER_STATUS with the launched app's transportId
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if let Some(msg) = client.try_read_message()? {
                client.handle_incoming(&msg);
                if !client.transport_id.is_empty() {
                    break;
                }
            }
        }
        if client.transport_id.is_empty() {
            return Err(anyhow!(
                "Chromecast did not return a media receiver transportId"
            ));
        }

        // 4) Virtual connection to the launched media app transport
        let tid = client.transport_id.clone();
        client.send_json(&tid, NS_CONNECTION, &json!({ "type": "CONNECT" }))?;
        // Switch read timeout low for non-blocking heartbeats during audio streaming
        let _ = client
            .tls
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(2)));

        Ok(client)
    }

    fn next_req_id(&mut self) -> u64 {
        let id = self.req_id;
        self.req_id = self.req_id.wrapping_add(1).max(1);
        id
    }

    fn send_json(&mut self, dest: &str, ns: &str, payload: &Value) -> Result<()> {
        let msg = CastMessage {
            source_id: SENDER_ID.to_string(),
            destination_id: dest.to_string(),
            namespace: ns.to_string(),
            payload_utf8: payload.to_string(),
        };
        let body = msg.encode_protobuf();
        let len_prefix = (body.len() as u32).to_be_bytes();
        self.tls.write_all(&len_prefix)?;
        self.tls.write_all(&body)?;
        self.tls.flush()?;
        Ok(())
    }

    fn try_read_message(&mut self) -> Result<Option<CastMessage>> {
        read_cast_frame(&mut self.tls, &mut self.hdr_buf, &mut self.hdr_filled)
    }

    fn handle_incoming(&mut self, msg: &CastMessage) {
        let Ok(val) = serde_json::from_str::<Value>(&msg.payload_utf8) else {
            return;
        };
        let mtype = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match (msg.namespace.as_str(), mtype) {
            (NS_HEARTBEAT, "PING") => {
                let _ = self.send_json(RECEIVER_ID, NS_HEARTBEAT, &json!({ "type": "PONG" }));
            }
            (NS_RECEIVER, "RECEIVER_STATUS") => {
                if let Some(apps) = val
                    .get("status")
                    .and_then(|s| s.get("applications"))
                    .and_then(|a| a.as_array())
                {
                    for app in apps {
                        let app_id = app.get("appId").and_then(|v| v.as_str()).unwrap_or("");
                        if app_id == DEFAULT_MEDIA_RECEIVER_APP_ID
                            && let Some(tid) = app.get("transportId").and_then(|v| v.as_str())
                        {
                            self.transport_id = tid.to_string();
                        }
                    }
                }
            }
            (NS_MEDIA, "MEDIA_STATUS") => {
                if let Some(id) = val
                    .get("status")
                    .and_then(|s| s.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|item| item.get("mediaSessionId"))
                    .and_then(|v| v.as_i64())
                {
                    self.media_session_id = Some(id);
                }
            }
            _ => {}
        }
    }

    /// Tells Chromecast to begin streaming either TxPlayer's live lossless WAV URL (`buffered=false`)
    /// or a direct bit-perfect pass-through file URL (`buffered=true`), including track metadata & artwork.
    #[allow(clippy::too_many_arguments)]
    pub fn load_media(
        &mut self,
        stream_url: &str,
        content_type: &str,
        buffered: bool,
        title: &str,
        artist: &str,
        album: &str,
        cover_url: Option<&str>,
        start_secs: f64,
    ) -> Result<()> {
        let req_id = self.next_req_id();
        let tid = self.transport_id.clone();
        let mut meta = json!({
            "metadataType": 3,
            "title": title,
            "artist": artist,
            "albumName": album,
        });
        if let Some(img) = cover_url {
            meta["images"] = json!([{ "url": img }]);
        }
        self.send_json(
            &tid,
            NS_MEDIA,
            &json!({
                "type": "LOAD",
                "requestId": req_id,
                "autoplay": true,
                "currentTime": if buffered { start_secs.max(0.0) } else { 0.0 },
                "media": {
                    "contentId": stream_url,
                    "streamType": if buffered { "BUFFERED" } else { "LIVE" },
                    "contentType": content_type,
                    "metadata": meta,
                }
            }),
        )?;

        // Briefly poll for MEDIA_STATUS so we capture mediaSessionId for PAUSE/PLAY/SEEK/STOP
        let _ = self
            .tls
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(120)));
        let deadline = Instant::now() + Duration::from_millis(700);
        while Instant::now() < deadline {
            if let Ok(Some(msg)) = self.try_read_message() {
                self.handle_incoming(&msg);
                if self.media_session_id.is_some() {
                    break;
                }
            }
        }
        let _ = self
            .tls
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(2)));
        Ok(())
    }

    /// Seeks an active buffered/pass-through Chromecast media session directly in seconds.
    pub fn seek(&mut self, seconds: f64) -> Result<()> {
        let Some(msid) = self.media_session_id else {
            return Ok(());
        };
        let req_id = self.next_req_id();
        let tid = self.transport_id.clone();
        self.send_json(
            &tid,
            NS_MEDIA,
            &json!({
                "type": "SEEK",
                "requestId": req_id,
                "mediaSessionId": msid,
                "currentTime": seconds.max(0.0),
            }),
        )
    }

    /// Controls hardware output volume directly on the Chromecast receiver (`0.0..=1.0`).
    pub fn set_volume(&mut self, level: f32) -> Result<()> {
        let req_id = self.next_req_id();
        let clamped = level.clamp(0.0, 1.0);
        self.send_json(
            RECEIVER_ID,
            NS_RECEIVER,
            &json!({
                "type": "SET_VOLUME",
                "requestId": req_id,
                "volume": {
                    "level": clamped,
                    "muted": clamped <= 0.0001,
                }
            }),
        )
    }

    pub fn play(&mut self) -> Result<()> {
        let Some(msid) = self.media_session_id else {
            return Ok(());
        };
        let req_id = self.next_req_id();
        let tid = self.transport_id.clone();
        self.send_json(
            &tid,
            NS_MEDIA,
            &json!({
                "type": "PLAY",
                "requestId": req_id,
                "mediaSessionId": msid,
            }),
        )
    }

    pub fn pause(&mut self) -> Result<()> {
        let Some(msid) = self.media_session_id else {
            return Ok(());
        };
        let req_id = self.next_req_id();
        let tid = self.transport_id.clone();
        self.send_json(
            &tid,
            NS_MEDIA,
            &json!({
                "type": "PAUSE",
                "requestId": req_id,
                "mediaSessionId": msid,
            }),
        )
    }

    pub fn stop(&mut self) {
        if let Some(msid) = self.media_session_id {
            let req_id = self.next_req_id();
            let tid = self.transport_id.clone();
            let _ = self.send_json(
                &tid,
                NS_MEDIA,
                &json!({
                    "type": "STOP",
                    "requestId": req_id,
                    "mediaSessionId": msid,
                }),
            );
        }
        let _ = self.send_json(RECEIVER_ID, NS_CONNECTION, &json!({ "type": "CLOSE" }));
    }

    /// Periodic non-blocking heartbeat (`PING` every 4.5s) and incoming `PING` responder.
    pub fn tick_heartbeat(&mut self) {
        if self.last_ping.elapsed() >= Duration::from_millis(4500) {
            self.last_ping = Instant::now();
            let _ = self.send_json(RECEIVER_ID, NS_HEARTBEAT, &json!({ "type": "PING" }));
        }
        if let Ok(Some(msg)) = self.try_read_message() {
            self.handle_incoming(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cast_message_protobuf_round_trips() {
        let msg = CastMessage {
            source_id: "sender-txplayer".into(),
            destination_id: "receiver-0".into(),
            namespace: NS_RECEIVER.into(),
            payload_utf8: r#"{"type":"LAUNCH","appId":"CC1AD845","requestId":1}"#.into(),
        };
        let bytes = msg.encode_protobuf();
        let decoded = CastMessage::decode_protobuf(&bytes).expect("decode CastMessage");
        assert_eq!(decoded, msg);
    }

    #[test]
    fn cast_message_decode_rejects_u64_max_length_overflow_without_panicking() {
        // field 2, wire_type 2 (0x12) followed by varint u64::MAX (9x 0xFF, 0x01)
        let crafted = [0x12, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01];
        assert!(CastMessage::decode_protobuf(&crafted).is_err());
    }

    #[test]
    fn partial_header_accumulation_preserves_bytes_across_timeouts() {
        use std::cell::Cell;
        use std::collections::VecDeque;

        enum Step {
            Data(Vec<u8>),
            Timeout,
        }

        struct MockCastStream {
            steps: VecDeque<Step>,
            timeout: Cell<Option<Duration>>,
            saw_extended_timeout: Cell<bool>,
        }

        impl Read for MockCastStream {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.steps.pop_front() {
                    Some(Step::Timeout) => {
                        Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout"))
                    }
                    Some(Step::Data(mut chunk)) => {
                        let take = chunk.len().min(buf.len());
                        buf[..take].copy_from_slice(&chunk[..take]);
                        if take < chunk.len() {
                            self.steps.push_front(Step::Data(chunk.split_off(take)));
                        }
                        Ok(take)
                    }
                    None => Ok(0),
                }
            }
        }

        impl CastTransport for MockCastStream {
            fn get_read_timeout(&self) -> Option<Duration> {
                self.timeout.get()
            }

            fn set_read_timeout(&self, dur: Option<Duration>) {
                if dur == Some(Duration::from_secs(2)) {
                    self.saw_extended_timeout.set(true);
                }
                self.timeout.set(dur);
            }
        }

        let msg = CastMessage {
            source_id: "receiver-0".into(),
            destination_id: SENDER_ID.into(),
            namespace: NS_HEARTBEAT.into(),
            payload_utf8: r#"{"type":"PONG"}"#.into(),
        };
        let encoded = msg.encode_protobuf();
        let len_hdr = (encoded.len() as u32).to_be_bytes();

        let mut mock = MockCastStream {
            steps: VecDeque::from([
                Step::Timeout,
                Step::Data(vec![len_hdr[0], len_hdr[1]]),
                Step::Timeout,
                Step::Data(vec![len_hdr[2]]),
                Step::Data(vec![len_hdr[3]]),
                Step::Data(encoded),
            ]),
            timeout: Cell::new(Some(Duration::from_millis(2))),
            saw_extended_timeout: Cell::new(false),
        };

        let mut hdr_buf = [0u8; 4];
        let mut hdr_filled = 0usize;

        // 1st call: immediate timeout with 0 header bytes read
        assert!(read_cast_frame(&mut mock, &mut hdr_buf, &mut hdr_filled).unwrap().is_none());
        assert_eq!(hdr_filled, 0);

        // 2nd call: reads 2 header bytes then times out — must preserve those 2 bytes!
        assert!(read_cast_frame(&mut mock, &mut hdr_buf, &mut hdr_filled).unwrap().is_none());
        assert_eq!(hdr_filled, 2);
        assert!(mock.saw_extended_timeout.get());
        assert_eq!(mock.timeout.get(), Some(Duration::from_millis(2)));

        // 3rd call: finishes remaining 2 header bytes + payload cleanly without desync
        let decoded = read_cast_frame(&mut mock, &mut hdr_buf, &mut hdr_filled)
            .unwrap()
            .expect("should decode complete CastMessage");
        assert_eq!(decoded, msg);
        assert_eq!(hdr_filled, 0);
        assert_eq!(mock.timeout.get(), Some(Duration::from_millis(2)));
    }

    #[test]
    fn sha256_and_tofu_pinning_detect_certificate_change() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let endpoint = "192.168.1.240:8009";
        let fp1 = sha256_hex(b"cert-v1");
        let fp2 = sha256_hex(b"cert-v2");
        assert!(check_and_record_cast_tofu(endpoint, &fp1));
        assert!(check_and_record_cast_tofu(endpoint, &fp1));
        assert!(!check_and_record_cast_tofu(endpoint, &fp2));
    }
}
