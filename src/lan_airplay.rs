//! Pure-Rust AirPlay 1 (RAOP) RTSP + RTP Lossless Audio Streaming Client.
//!
//! Streams real-time 16-bit / 44.1 kHz stereo audio to AirPlay 1 / RAOP receivers
//! (Shairport-Sync, AirPort Express, WiiM Mini/Pro, Denon/Marantz/Yamaha AVRs, Kodi, etc.)
//! using standards-compliant RTSP (`OPTIONS`, `ANNOUNCE`, `SETUP`, `RECORD`, `SET_PARAMETER`,
//! `FLUSH`, `TEARDOWN`), verbatim uncompressed ALAC (`AppleLossless`, 352 frames/packet)
//! over RTP/UDP, RTCP clock sync (`PT=212`), and an NTP timing responder (`PT=210/211`).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use rand::Rng;

use crate::lan_audio::{connect_tcp_with_timeout, effective_lan_ip};

pub const AIRPLAY_DEFAULT_PORT: u16 = 5000;
pub const RAOP_SAMPLE_RATE: u32 = 44_100;
pub const RAOP_FRAMES_PER_PACKET: usize = 352;
const NTP_EPOCH_OFFSET: u64 = 2_208_988_800; // Seconds from 1900-01-01 to 1970-01-01

/// Encodes Apple DMAP/DAAP `mlit` metadata packet (`minm` Title, `asar` Artist, `asal` Album)
/// for AirPlay RAOP `SET_PARAMETER` (`Content-Type: application/x-dmap-tagged`).
pub fn encode_raop_dmap_metadata(title: &str, artist: &str, album: &str) -> Vec<u8> {
    let mut inner = Vec::with_capacity(title.len() + artist.len() + album.len() + 32);
    let push_tag = |buf: &mut Vec<u8>, tag: &[u8; 4], val: &str| {
        if val.is_empty() {
            return;
        }
        let bytes = val.as_bytes();
        buf.extend_from_slice(tag);
        buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        buf.extend_from_slice(bytes);
    };
    push_tag(&mut inner, b"minm", title);
    push_tag(&mut inner, b"asar", artist);
    push_tag(&mut inner, b"asal", album);

    let mut out = Vec::with_capacity(inner.len() + 8);
    out.extend_from_slice(b"mlit");
    out.extend_from_slice(&(inner.len() as u32).to_be_bytes());
    out.extend_from_slice(&inner);
    out
}

/// MSB-first bit writer for verbatim Apple Lossless (ALAC) RAOP audio frames.
struct BitWriter {
    buf: Vec<u8>,
    cur: u8,
    bits_in_cur: u8,
}

impl BitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            cur: 0,
            bits_in_cur: 0,
        }
    }

    fn write_bits(&mut self, value: u32, count: u8) {
        for shift in (0..count).rev() {
            let bit = ((value >> shift) & 1) as u8;
            self.cur = (self.cur << 1) | bit;
            self.bits_in_cur += 1;
            if self.bits_in_cur == 8 {
                self.buf.push(self.cur);
                self.cur = 0;
                self.bits_in_cur = 0;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits_in_cur > 0 {
            self.cur <<= 8 - self.bits_in_cur;
            self.buf.push(self.cur);
        }
        self.buf
    }
}

/// Encodes interleaved stereo 16-bit PCM into a valid uncompressed (verbatim) ALAC packet
/// for AirPlay RAOP (`fmtp: 352 0 16 40 10 14 2 255 0 0 44100`).
pub fn encode_alac_verbatim_frame(interleaved_stereo_i16: &[i16]) -> Vec<u8> {
    let frames = interleaved_stereo_i16.len() / 2;
    let has_size = frames != RAOP_FRAMES_PER_PACKET;
    let mut bw = BitWriter::with_capacity(frames * 4 + 12);

    // ALAC stereo CPE element header (23 bits when has_size=0, 55 bits when has_size=1)
    bw.write_bits(1, 3); // ID_CPE (channel pair element = stereo)
    bw.write_bits(0, 4); // element_instance_tag
    bw.write_bits(0, 12); // unused
    bw.write_bits(if has_size { 1 } else { 0 }, 1); // hasSize flag
    bw.write_bits(0, 2); // unused wasted bytes
    bw.write_bits(1, 1); // isNotCompressed = 1 (verbatim 16-bit big-endian PCM)
    if has_size {
        bw.write_bits(frames as u32, 32);
    }

    for &sample in interleaved_stereo_i16.iter().take(frames * 2) {
        bw.write_bits(sample as u16 as u32, 16);
    }

    // ALAC terminator element: ID_END = 7 (0b111)
    bw.write_bits(7, 3);
    bw.finish()
}

/// Encodes a 12-byte RTP packet header + payload for AirPlay RAOP audio (`PT = 0x60`).
pub fn build_raop_rtp_packet(
    seq: u16,
    rtp_timestamp: u32,
    ssrc: u32,
    marker: bool,
    payload: &[u8],
) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(12 + payload.len());
    pkt.push(0x80); // V=2, P=0, X=0, CC=0
    pkt.push(if marker { 0xE0 } else { 0x60 }); // M | PT=96 (0x60)
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&rtp_timestamp.to_be_bytes());
    pkt.extend_from_slice(&ssrc.to_be_bytes());
    pkt.extend_from_slice(payload);
    pkt
}

fn current_ntp_timestamp() -> (u32, u32) {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs().saturating_add(NTP_EPOCH_OFFSET) as u32;
    let frac = (((dur.subsec_nanos() as u64) << 32) / 1_000_000_000) as u32;
    (secs, frac)
}

/// Builds a 20-byte RAOP RTCP Sync packet (`PT = 212 / 0xD4`) for clock lock.
fn build_raop_sync_packet(rtp_timestamp: u32, first_sync: bool) -> [u8; 20] {
    let (ntp_sec, ntp_frac) = current_ntp_timestamp();
    let mut pkt = [0u8; 20];
    pkt[0] = if first_sync { 0x90 } else { 0x80 };
    pkt[1] = 0xD4; // PT = 212 (Sync)
    pkt[2..4].copy_from_slice(&7u16.to_be_bytes()); // length = 7 words
    // RTP time minus latency (~2 seconds = 88200 frames)
    let rtp_minus_latency = rtp_timestamp.wrapping_sub(RAOP_SAMPLE_RATE * 2);
    pkt[4..8].copy_from_slice(&rtp_minus_latency.to_be_bytes());
    pkt[8..12].copy_from_slice(&ntp_sec.to_be_bytes());
    pkt[12..16].copy_from_slice(&ntp_frac.to_be_bytes());
    pkt[16..20].copy_from_slice(&rtp_timestamp.to_be_bytes());
    pkt
}

/// Parses `server_port`, `control_port`, and `timing_port` from an RTSP `Transport:` header.
/// Rejects port `0` as invalid.
pub fn parse_rtsp_transport_ports(rtsp_response: &str) -> (Option<u16>, Option<u16>, Option<u16>) {
    let mut server_port = None;
    let mut control_port = None;
    let mut timing_port = None;

    for line in rtsp_response.lines() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("transport")
        {
            for part in v.split(';') {
                if let Some((pk, pv)) = part.trim().split_once('=') {
                    let port = pv
                        .trim()
                        .split('-')
                        .next()
                        .and_then(|s| s.parse::<u16>().ok())
                        .filter(|&p| p > 0);
                    match pk.trim().to_ascii_lowercase().as_str() {
                        "server_port" => server_port = port,
                        "control_port" => control_port = port,
                        "timing_port" => timing_port = port,
                        _ => {}
                    }
                }
            }
        }
    }
    (server_port, control_port, timing_port)
}

fn validate_raop_capabilities_hint(address: &str, capabilities_hint: Option<&str>) -> Result<()> {
    let Some(hint) = capabilities_hint else {
        return Ok(());
    };
    let trimmed = hint.trim();
    let body = trimmed.strip_prefix("raop://").unwrap_or(trimmed);
    for part in body.split(';') {
        if let Some((k, v)) = part.split_once('=')
            && k.trim().eq_ignore_ascii_case("et")
        {
            let et_field = v.trim();
            let supports_unencrypted = et_field.split(',').any(|tok| tok.trim() == "0");
            if !et_field.is_empty() && !supports_unencrypted {
                return Err(anyhow!(
                    "AirPlay device at {address} requires encrypted AirPlay 2 HAP pairing (et={et_field}); use UPnP/DLNA, Chromecast, or TxLink if supported"
                ));
            }
        }
    }
    Ok(())
}

fn parse_rtsp_status_code(resp: &str) -> Option<u16> {
    resp.lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse::<u16>()
        .ok()
}

fn parse_rtsp_session(resp: &str) -> Option<String> {
    for line in resp.lines() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("session")
        {
            let sess = v.split(';').next().unwrap_or("").trim();
            if !sess.is_empty() {
                return Some(sess.to_string());
            }
        }
    }
    None
}

/// Active AirPlay 1 (RAOP) RTSP/RTP audio streaming session.
pub struct AirPlayRaopClient {
    rtsp: TcpStream,
    rtsp_url: String,
    client_instance: String,
    dacp_id: String,
    active_remote: u32,
    cseq: u32,
    session_id: Option<String>,
    session_established: bool,
    audio_sock: UdpSocket,
    control_sock: UdpSocket,
    server_audio_addr: SocketAddr,
    server_control_addr: Option<SocketAddr>,
    ssrc: u32,
    seq: u16,
    rtp_timestamp: u32,
    marker_next: bool,
    packets_since_sync: u32,
    pending_i16: Vec<i16>,
    timing_stop: Arc<AtomicBool>,
    timing_join: Option<JoinHandle<()>>,
}

impl AirPlayRaopClient {
    pub fn connect(address: &str, capabilities_hint: Option<&str>) -> Result<Self> {
        // Warn clearly if mDNS TXT indicates AirPlay 2 encrypted-only (no `0` in `et=`)
        validate_raop_capabilities_hint(address, capabilities_hint)?;

        let rtsp = connect_tcp_with_timeout(address, Duration::from_secs(3))
            .with_context(|| format!("Connecting to AirPlay RAOP receiver at {address}"))?;
        let _ = rtsp.set_nodelay(true);
        let _ = rtsp.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = rtsp.set_write_timeout(Some(Duration::from_secs(3)));

        let peer_ip = rtsp.peer_addr()?.ip();
        let local_ip = rtsp
            .local_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| effective_lan_ip());

        let mut rng = rand::thread_rng();
        let session_num: u32 = rng.gen_range(100_000..=u32::MAX);
        let client_instance = format!("{:016X}", rng.r#gen::<u64>());
        let dacp_id = format!("{:016X}", rng.r#gen::<u64>());
        let active_remote: u32 = rng.r#gen();
        let ssrc: u32 = rng.r#gen();
        let init_seq: u16 = rng.r#gen();
        let init_ts: u32 = rng.r#gen();

        let audio_sock = UdpSocket::bind("0.0.0.0:0").context("Binding RAOP UDP audio socket")?;
        let control_sock =
            UdpSocket::bind("0.0.0.0:0").context("Binding RAOP UDP control socket")?;
        let timing_sock = UdpSocket::bind("0.0.0.0:0").context("Binding RAOP UDP timing socket")?;
        let local_cport = control_sock.local_addr()?.port();
        let local_tport = timing_sock.local_addr()?.port();

        // Spawn lightweight NTP timing responder for AirPort Express / Shairport-Sync clock sync
        let timing_stop = Arc::new(AtomicBool::new(false));
        let t_flag = Arc::clone(&timing_stop);
        let _ = timing_sock.set_read_timeout(Some(Duration::from_millis(250)));
        let timing_join = thread::Builder::new()
            .name("txplayer-raop-timing".into())
            .spawn(move || {
                let mut buf = [0u8; 64];
                while !t_flag.load(Ordering::Relaxed) {
                    if let Ok((n, src)) = timing_sock.recv_from(&mut buf)
                        && src.ip() == peer_ip
                        && n >= 32
                        && buf[1] == 0xD2
                    {
                        let (rx_s, rx_f) = current_ntp_timestamp();
                        let mut reply = [0u8; 32];
                        reply[0] = 0x80;
                        reply[1] = 0xD3; // PT = 211 (Timing Reply)
                        reply[2..4].copy_from_slice(&7u16.to_be_bytes());
                        // Copy client's transmit time into our reference time slot
                        reply[8..16].copy_from_slice(&buf[24..32]);
                        reply[16..20].copy_from_slice(&rx_s.to_be_bytes());
                        reply[20..24].copy_from_slice(&rx_f.to_be_bytes());
                        let (tx_s, tx_f) = current_ntp_timestamp();
                        reply[24..28].copy_from_slice(&tx_s.to_be_bytes());
                        reply[28..32].copy_from_slice(&tx_f.to_be_bytes());
                        let _ = timing_sock.send_to(&reply, src);
                    }
                }
            })
            .ok();

        let rtsp_url = format!("rtsp://{local_ip}/{session_num}");
        let mut client = Self {
            rtsp,
            rtsp_url,
            client_instance,
            dacp_id,
            active_remote,
            cseq: 0,
            session_id: None,
            session_established: false,
            audio_sock,
            control_sock,
            server_audio_addr: SocketAddr::new(peer_ip, 6000),
            server_control_addr: None,
            ssrc,
            seq: init_seq,
            rtp_timestamp: init_ts,
            marker_next: true,
            packets_since_sync: 0,
            pending_i16: Vec::with_capacity(RAOP_FRAMES_PER_PACKET * 4),
            timing_stop,
            timing_join,
        };

        // 1) OPTIONS
        let _ = client.rtsp_request("OPTIONS", "*", &[], None)?;

        // 2) ANNOUNCE with standard uncompressed ALAC SDP
        let sdp = format!(
            "v=0\r\n\
             o=iTunes {session_num} 0 IN IP4 {local_ip}\r\n\
             s=TxPlayer\r\n\
             c=IN IP4 {peer_ip}\r\n\
             t=0 0\r\n\
             m=audio 0 RTP/AVP 96\r\n\
             a=rtpmap:96 AppleLossless\r\n\
             a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n"
        );
        let url = client.rtsp_url.clone();
        let ann_resp = client.rtsp_request(
            "ANNOUNCE",
            &url,
            &[("Content-Type", "application/sdp")],
            Some(sdp.as_bytes()),
        )?;
        let ann_code = parse_rtsp_status_code(&ann_resp).unwrap_or(0);
        if ann_code == 401 || ann_code == 403 || ann_code == 470 {
            return Err(anyhow!(
                "AirPlay receiver rejected unencrypted RAOP ANNOUNCE (RTSP {ann_code}) — it may require AirPlay 2 pairing or a password"
            ));
        }
        if ann_code != 200 {
            return Err(anyhow!("AirPlay RAOP ANNOUNCE failed (RTSP {ann_code})"));
        }

        // 3) SETUP
        let transport_hdr = format!(
            "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port={local_cport};timing_port={local_tport}"
        );
        let setup_resp =
            client.rtsp_request("SETUP", &url, &[("Transport", &transport_hdr)], None)?;
        let setup_code = parse_rtsp_status_code(&setup_resp).unwrap_or(0);
        if setup_code != 200 {
            return Err(anyhow!("AirPlay RAOP SETUP failed (RTSP {setup_code})"));
        }
        if let Some(sess) = parse_rtsp_session(&setup_resp) {
            client.session_id = Some(sess);
        }
        let (srv_audio, srv_ctrl, _srv_timing) = parse_rtsp_transport_ports(&setup_resp);
        let audio_port = srv_audio
            .ok_or_else(|| anyhow!("AirPlay SETUP response missing server_port"))?;
        client.server_audio_addr = SocketAddr::new(peer_ip, audio_port);
        client.server_control_addr = srv_ctrl.map(|p| SocketAddr::new(peer_ip, p));

        // 4) RECORD
        let rtp_info = format!("seq={};rtptime={}", client.seq, client.rtp_timestamp);
        let rec_resp = client.rtsp_request(
            "RECORD",
            &url,
            &[("Range", "npt=0-"), ("RTP-Info", &rtp_info)],
            None,
        )?;
        let rec_code = parse_rtsp_status_code(&rec_resp).unwrap_or(0);
        if rec_code != 200 {
            return Err(anyhow!("AirPlay RAOP RECORD failed (RTSP {rec_code})"));
        }
        client.session_established = true;

        // 5) Unity 0.0 dB receiver volume (TxPlayer handles smooth 64-bit volume in DSP)
        let _ = client.rtsp_request(
            "SET_PARAMETER",
            &url,
            &[("Content-Type", "text/parameters")],
            Some(b"volume: 0.000000\r\n"),
        );

        // Send initial RTCP Sync packet
        if let Some(ctrl_addr) = client.server_control_addr {
            let sync = build_raop_sync_packet(client.rtp_timestamp, true);
            let _ = client.control_sock.send_to(&sync, ctrl_addr);
        }

        Ok(client)
    }

    fn rtsp_request(
        &mut self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<String> {
        self.cseq += 1;
        let mut req = format!(
            "{method} {uri} RTSP/1.0\r\n\
             CSeq: {}\r\n\
             User-Agent: TxPlayer/1.12\r\n\
             Client-Instance: {}\r\n\
             DACP-ID: {}\r\n\
             Active-Remote: {}\r\n",
            self.cseq, self.client_instance, self.dacp_id, self.active_remote
        );
        if let Some(ref sess) = self.session_id {
            req.push_str(&format!("Session: {sess}\r\n"));
        }
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(b) = body {
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        req.push_str("\r\n");

        let mut wire = req.into_bytes();
        if let Some(b) = body {
            wire.extend_from_slice(b);
        }
        self.rtsp.write_all(&wire)?;
        self.rtsp.flush()?;

        // Read RTSP response headers (terminated by \r\n\r\n), propagating I/O errors
        const MAX_RTSP_HEADER_BYTES: usize = 8192;
        const MAX_RTSP_BODY_BYTES: usize = 64 * 1024;
        let mut resp = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        let mut found_end = false;
        while resp.len() < MAX_RTSP_HEADER_BYTES {
            match self.rtsp.read(&mut byte) {
                Ok(0) => {
                    return Err(anyhow!(
                        "AirPlay RTSP peer closed connection before complete response headers"
                    ));
                }
                Ok(_) => {
                    resp.push(byte[0]);
                    if resp.ends_with(b"\r\n\r\n") {
                        found_end = true;
                        break;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e).context("Reading AirPlay RTSP response headers"),
            }
        }
        if !found_end {
            return Err(anyhow!(
                "AirPlay RTSP response headers exceeded {MAX_RTSP_HEADER_BYTES} bytes"
            ));
        }

        let hdr_text = String::from_utf8_lossy(&resp).into_owned();
        let content_len = hdr_text
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        if content_len > MAX_RTSP_BODY_BYTES {
            return Err(anyhow!(
                "AirPlay RTSP response body ({content_len} bytes) exceeds limit"
            ));
        }
        if content_len > 0 {
            let mut body_discard = vec![0u8; content_len];
            self.rtsp
                .read_exact(&mut body_discard)
                .context("Draining AirPlay RTSP response body")?;
        }

        Ok(hdr_text)
    }

    /// Streams interleaved stereo `f32` samples as 352-frame verbatim ALAC RTP/UDP packets.
    pub fn send_stereo_f32(&mut self, samples: &[f32]) -> Result<()> {
        for &s in samples {
            let v = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
            self.pending_i16.push(v);
        }

        let chunk_samples = RAOP_FRAMES_PER_PACKET * 2;
        while self.pending_i16.len() >= chunk_samples {
            let frame_slice: Vec<i16> = self.pending_i16.drain(..chunk_samples).collect();
            let payload = encode_alac_verbatim_frame(&frame_slice);
            let rtp = build_raop_rtp_packet(
                self.seq,
                self.rtp_timestamp,
                self.ssrc,
                self.marker_next,
                &payload,
            );
            self.audio_sock.send_to(&rtp, self.server_audio_addr)?;
            self.marker_next = false;
            self.seq = self.seq.wrapping_add(1);
            self.rtp_timestamp = self.rtp_timestamp.wrapping_add(RAOP_FRAMES_PER_PACKET as u32);

            self.packets_since_sync += 1;
            if self.packets_since_sync >= 125 {
                self.packets_since_sync = 0;
                if let Some(ctrl_addr) = self.server_control_addr {
                    let sync = build_raop_sync_packet(self.rtp_timestamp, false);
                    let _ = self.control_sock.send_to(&sync, ctrl_addr);
                }
            }
        }
        Ok(())
    }

    /// Pushes live track Title / Artist / Album metadata to AirPlay receiver displays (DMAP/DAAP).
    pub fn send_metadata(&mut self, title: &str, artist: &str, album: &str) {
        let dmap = encode_raop_dmap_metadata(title, artist, album);
        let url = self.rtsp_url.clone();
        let rtp_info = format!("rtptime={}", self.rtp_timestamp);
        let _ = self.rtsp_request(
            "SET_PARAMETER",
            &url,
            &[
                ("Content-Type", "application/x-dmap-tagged"),
                ("RTP-Info", &rtp_info),
            ],
            Some(&dmap),
        );
    }

    /// Pushes JPEG album artwork to AirPlay receiver displays via RTSP `SET_PARAMETER`.
    pub fn send_artwork_jpeg(&mut self, jpeg_bytes: &[u8]) {
        if jpeg_bytes.is_empty() {
            return;
        }
        let url = self.rtsp_url.clone();
        let rtp_info = format!("rtptime={}", self.rtp_timestamp);
        let _ = self.rtsp_request(
            "SET_PARAMETER",
            &url,
            &[("Content-Type", "image/jpeg"), ("RTP-Info", &rtp_info)],
            Some(jpeg_bytes),
        );
    }

    pub fn flush(&mut self) {
        self.pending_i16.clear();
        self.marker_next = true;
        let url = self.rtsp_url.clone();
        let rtp_info = format!("seq={};rtptime={}", self.seq, self.rtp_timestamp);
        let _ = self.rtsp_request("FLUSH", &url, &[("RTP-Info", &rtp_info)], None);
    }

    pub fn teardown(&mut self) {
        self.timing_stop.store(true, Ordering::SeqCst);
        if self.session_established {
            self.session_established = false;
            let url = self.rtsp_url.clone();
            let _ = self.rtsp_request("TEARDOWN", &url, &[], None);
        }
        if let Some(j) = self.timing_join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for AirPlayRaopClient {
    fn drop(&mut self) {
        self.teardown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_raop_dmap_metadata_container() {
        let dmap = encode_raop_dmap_metadata("Nocturne Op. 9 No. 2", "Chopin", "Nocturnes");
        assert_eq!(&dmap[0..4], b"mlit");
        let inner_len = u32::from_be_bytes([dmap[4], dmap[5], dmap[6], dmap[7]]) as usize;
        assert_eq!(dmap.len(), 8 + inner_len);
        assert!(dmap.windows(4).any(|w| w == b"minm"));
        assert!(dmap.windows(4).any(|w| w == b"asar"));
        assert!(dmap.windows(4).any(|w| w == b"asal"));
    }

    #[test]
    fn encodes_verbatim_alac_352_frame_packet_with_exact_bit_length() {
        let samples = vec![0i16; RAOP_FRAMES_PER_PACKET * 2];
        let pkt = encode_alac_verbatim_frame(&samples);
        // 23 header bits + (352 * 2 * 16 = 11264) sample bits + 3 ID_END bits = 11290 bits -> 1412 bytes
        assert_eq!(pkt.len(), 1412);
        // Top 3 bits must be ID_CPE = 1 (0b001_0000_0 = 0x20)
        assert_eq!(pkt[0] >> 5, 1);
    }

    #[test]
    fn builds_valid_raop_rtp_header_and_marker_bit() {
        let p1 = build_raop_rtp_packet(42, 1000, 0x1122_3344, true, &[1, 2, 3]);
        assert_eq!(p1[0], 0x80);
        assert_eq!(p1[1], 0xE0); // Marker set + PT=96
        assert_eq!(u16::from_be_bytes([p1[2], p1[3]]), 42);
        assert_eq!(u32::from_be_bytes([p1[4], p1[5], p1[6], p1[7]]), 1000);
        assert_eq!(u32::from_be_bytes([p1[8], p1[9], p1[10], p1[11]]), 0x1122_3344);
        assert_eq!(&p1[12..], &[1, 2, 3]);

        let p2 = build_raop_rtp_packet(43, 1352, 0x1122_3344, false, &[4]);
        assert_eq!(p2[1], 0x60); // Marker cleared + PT=96
    }

    #[test]
    fn parses_rtsp_setup_transport_ports() {
        let resp = "RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: 12345678\r\nTransport: RTP/AVP/UDP;unicast;mode=record;server_port=6000;control_port=6001;timing_port=6002\r\n\r\n";
        assert_eq!(parse_rtsp_status_code(resp), Some(200));
        assert_eq!(parse_rtsp_session(resp).as_deref(), Some("12345678"));
        assert_eq!(
            parse_rtsp_transport_ports(resp),
            (Some(6000), Some(6001), Some(6002))
        );
    }

    #[test]
    fn raop_client_completes_rtsp_handshake_and_streams_rtp_audio() {
        use std::net::TcpListener;

        let audio_rx = UdpSocket::bind("127.0.0.1:0").expect("bind mock audio udp");
        let audio_port = audio_rx.local_addr().unwrap().port();
        let _ = audio_rx.set_read_timeout(Some(Duration::from_secs(2)));

        let rtsp_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock rtsp");
        let rtsp_port = rtsp_listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = rtsp_listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
            let mut methods = Vec::new();
            loop {
                let mut hdr_bytes = Vec::new();
                let mut b = [0u8; 1];
                let mut eof = false;
                while hdr_bytes.len() < 4096 {
                    match sock.read(&mut b) {
                        Ok(0) => {
                            eof = true;
                            break;
                        }
                        Ok(_) => {
                            hdr_bytes.push(b[0]);
                            if hdr_bytes.ends_with(b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => {
                            eof = true;
                            break;
                        }
                    }
                }
                if eof || hdr_bytes.is_empty() {
                    break;
                }
                let text = String::from_utf8_lossy(&hdr_bytes);
                let content_len: usize = text
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = sock.read_exact(&mut body);
                }
                let method = text
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().next())
                    .unwrap_or("")
                    .to_string();
                let cseq = text
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("cseq").then(|| v.trim().to_string())
                    })
                    .unwrap_or_else(|| "1".into());
                methods.push(method.clone());
                let extra = if method == "SETUP" {
                    format!(
                        "Session: RAOPTEST1\r\nTransport: RTP/AVP/UDP;unicast;mode=record;server_port={audio_port};control_port={audio_port};timing_port={audio_port}\r\n"
                    )
                } else {
                    String::new()
                };
                let resp = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{extra}\r\n");
                let _ = sock.write_all(resp.as_bytes());
                if method == "TEARDOWN" {
                    break;
                }
            }
            methods
        });

        let mut client =
            AirPlayRaopClient::connect(&format!("127.0.0.1:{rtsp_port}"), Some("raop://cn=0,1;et=0"))
                .expect("RAOP handshake should succeed");
        let samples = vec![0.25_f32; RAOP_FRAMES_PER_PACKET * 2];
        client.send_stereo_f32(&samples).expect("send RTP packet");

        let mut udp_pkt = [0u8; 2048];
        let mut got_audio_rtp = false;
        for _ in 0..4 {
            if let Ok((n, _)) = audio_rx.recv_from(&mut udp_pkt)
                && n > 12
                && udp_pkt[0] == 0x80
                && (udp_pkt[1] & 0x7F) == 0x60
            {
                got_audio_rtp = true;
                break;
            }
        }
        assert!(got_audio_rtp, "expected RAOP RTP audio packet (PT=96)");

        client.flush();
        client.teardown();
        let methods = server.join().unwrap();
        assert_eq!(
            methods,
            vec![
                "OPTIONS",
                "ANNOUNCE",
                "SETUP",
                "RECORD",
                "SET_PARAMETER",
                "FLUSH",
                "TEARDOWN"
            ]
        );
    }

    #[test]
    fn et_inside_cn_cannot_bypass_airplay2_encryption_guard() {
        // Forged `;et=0` or `,et=0` inside `cn=` must not bypass a subsequent `et=4`
        assert!(validate_raop_capabilities_hint("192.168.1.50:5000", Some("raop://cn=0;et=0;et=4")).is_err());
        assert!(validate_raop_capabilities_hint("192.168.1.50:5000", Some("raop://cn=0,et=0;et=4")).is_err());
        assert!(validate_raop_capabilities_hint("192.168.1.50:5000", Some("raop://et=3,5")).is_err());
        // Legitimate unencrypted RAOP (`et` contains `0`) succeeds
        assert!(validate_raop_capabilities_hint("192.168.1.50:5000", Some("raop://cn=0,1;et=0,1")).is_ok());
        assert!(validate_raop_capabilities_hint("192.168.1.50:5000", Some("raop://cn=0,1;et=0")).is_ok());
    }

    #[test]
    fn parse_rtsp_transport_ports_rejects_zero_port() {
        let resp = "RTSP/1.0 200 OK\r\nTransport: RTP/AVP/UDP;unicast;server_port=0;control_port=0;timing_port=6002\r\n\r\n";
        assert_eq!(parse_rtsp_transport_ports(resp), (None, None, Some(6002)));
    }
}
