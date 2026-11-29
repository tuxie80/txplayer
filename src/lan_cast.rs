//! Pure-Rust Google Cast V2 client over TLS (`native-tls`) with lightweight inline Protobuf.
//!
//! Connects to Chromecast / Google TV / WiiM Pro / Cast-enabled speakers on port `8009`,
//! launches the Default Media Receiver (`CC1AD845`), and loads TxPlayer's local HTTP
//! lossless WAV stream (`audio/wav`, up to 24-bit / 96 kHz) with automatic PING/PONG heartbeat.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use native_tls::{TlsConnector, TlsStream};
use serde_json::{Value, json};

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
                    let len = read_varint(buf, &mut pos)
                        .ok_or_else(|| anyhow!("Truncated CastV2 length"))?
                        as usize;
                    if pos + len > buf.len() {
                        return Err(anyhow!("CastV2 field length exceeds payload"));
                    }
                    let slice = &buf[pos..pos + len];
                    pos += len;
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
                    if pos + 8 > buf.len() {
                        return Err(anyhow!("Truncated 64-bit CastV2 field"));
                    }
                    pos += 8;
                }
                5 => {
                    if pos + 4 > buf.len() {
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

/// Active Google Cast V2 session connected over TLS to a Chromecast / Cast speaker.
pub struct CastClient {
    tls: TlsStream<TcpStream>,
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
        let tcp = TcpStream::connect(address)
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

        let mut client = Self {
            tls,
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
        let mut len_buf = [0u8; 4];
        match self.tls.read_exact(&mut len_buf) {
            Ok(()) => {}
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > 512 * 1024 {
            return Err(anyhow!("Invalid CastV2 frame size: {len}"));
        }
        let mut body = vec![0u8; len];
        // Temporarily ensure we finish reading the rest of the frame cleanly
        let prev_to = self.tls.get_ref().read_timeout().ok().flatten();
        let _ = self
            .tls
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)));
        let res = self.tls.read_exact(&mut body);
        let _ = self.tls.get_ref().set_read_timeout(prev_to);
        res?;
        Ok(Some(CastMessage::decode_protobuf(&body)?))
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
}
