//! Lossless Internet Radio (HTTP/HTTPS FLAC/MP3/AAC/OGG/Icecast with live ICY titles)
//! and Subsonic / OpenSubsonic (Navidrome / Airsonic / Gonic) Network Library Client.
//!
//! Pure Rust over `TcpStream` + `native-tls` + `symphonia`, with automatic `ffmpeg` fallback
//! for HLS `.m3u8` or Opus-in-Ogg web streams.

use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use native_tls::TlsConnector;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::lan_audio::LiveMetaHub;

/// Pure-Rust RFC 1321 MD5 digest (hex lowercase), shared by Subsonic token auth & Last.fm `api_sig`.
pub fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = input.to_vec();
    let orig_bits = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&orig_bits.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            let o = i * 4;
            *w = u32::from_le_bytes([chunk[o], chunk[o + 1], chunk[o + 2], chunk[o + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    let mut hex = String::with_capacity(32);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

pub fn is_stream_url(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with("http://") || s.starts_with("https://")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RadioStation {
    pub name: String,
    pub url: String,
    pub genre: String,
    pub quality: String,
}

/// Curated audiophile lossless & studio Internet Radio directory.
pub fn builtin_radio_stations() -> Vec<RadioStation> {
    vec![
        RadioStation {
            name: "Radio Paradise — Main Mix (FLAC)".into(),
            url: "http://stream.radioparadise.com/flac".into(),
            genre: "Eclectic / Audiophile".into(),
            quality: "FLAC 16/44.1".into(),
        },
        RadioStation {
            name: "Radio Paradise — Mellow Mix (FLAC)".into(),
            url: "http://stream.radioparadise.com/mellow-flac".into(),
            genre: "Acoustic / Chill".into(),
            quality: "FLAC 16/44.1".into(),
        },
        RadioStation {
            name: "Radio Paradise — Rock Mix (FLAC)".into(),
            url: "http://stream.radioparadise.com/rock-flac".into(),
            genre: "Classic & Modern Rock".into(),
            quality: "FLAC 16/44.1".into(),
        },
        RadioStation {
            name: "Radio Paradise — Global Mix (FLAC)".into(),
            url: "http://stream.radioparadise.com/global-flac".into(),
            genre: "World / Global".into(),
            quality: "FLAC 16/44.1".into(),
        },
        RadioStation {
            name: "Mother Earth Radio — Main (Hi-Res FLAC)".into(),
            url: "https://motherearth.streamserver24.com/listen/motherearth/motherearth".into(),
            genre: "Audiophile Eclectic".into(),
            quality: "FLAC Hi-Res".into(),
        },
        RadioStation {
            name: "Mother Earth Klassik (Hi-Res FLAC)".into(),
            url: "https://motherearth.streamserver24.com/listen/motherearth_klassik/motherearth.klassik".into(),
            genre: "Classical".into(),
            quality: "FLAC Hi-Res".into(),
        },
        RadioStation {
            name: "Mother Earth Jazz (Hi-Res FLAC)".into(),
            url: "https://motherearth.streamserver24.com/listen/motherearth_jazz/motherearth.jazz".into(),
            genre: "Jazz".into(),
            quality: "FLAC Hi-Res".into(),
        },
        RadioStation {
            name: "Venice Classic Radio Italia".into(),
            url: "https://uk2.streamingpulse.com/ssl/vcr1".into(),
            genre: "Classical".into(),
            quality: "MP3 128k".into(),
        },
        RadioStation {
            name: "SomaFM — Groove Salad".into(),
            url: "https://ice2.somafm.com/groovesalad-256-mp3".into(),
            genre: "Ambient / Downtempo".into(),
            quality: "MP3 256k".into(),
        },
        RadioStation {
            name: "Jazz24 (KNKX Public Radio)".into(),
            url: "https://live.wostreaming.net/direct/ppm-jazz24mp3-ibc1".into(),
            genre: "Jazz".into(),
            quality: "MP3 128k".into(),
        },
    ]
}

// ============================================================================
// Pure-Rust HTTP / HTTPS Client (with redirects & ICY metadata stripping)
// ============================================================================

#[derive(Debug, Clone)]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_url(url: &str) -> Result<ParsedUrl> {
    let trimmed = url.trim();
    let (https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(anyhow!("URL must start with http:// or https:// ({url})"));
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let default_port = if https { 443 } else { 80 };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') => (h.to_string(), p.parse::<u16>().unwrap_or(default_port)),
        _ => (authority.to_string(), default_port),
    };
    if host.is_empty() {
        return Err(anyhow!("Empty host in URL: {url}"));
    }
    Ok(ParsedUrl {
        https,
        host,
        port,
        path_and_query: path_and_query.to_string(),
    })
}

enum NetStream {
    Plain(TcpStream),
    Tls(Box<native_tls::TlsStream<TcpStream>>),
}

impl Read for NetStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            NetStream::Plain(s) => s.read(buf),
            NetStream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for NetStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            NetStream::Plain(s) => s.write(buf),
            NetStream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            NetStream::Plain(s) => s.flush(),
            NetStream::Tls(s) => s.flush(),
        }
    }
}

type HttpStreamConnect = (
    NetStream,
    String,
    Vec<u8>,
    Option<usize>,
    Option<String>,
    Option<String>,
);

fn connect_http_stream(
    url: &str,
    extra_headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<HttpStreamConnect> {
    let mut current_url = url.to_string();
    for _redirect in 0..6 {
        let parsed = parse_url(&current_url)?;
        let addr = format!("{}:{}", parsed.host, parsed.port);
        let tcp = TcpStream::connect(&addr).with_context(|| format!("Connecting to {addr}"))?;
        let _ = tcp.set_read_timeout(Some(timeout));
        let _ = tcp.set_write_timeout(Some(timeout));

        let mut stream = if parsed.https {
            let connector = TlsConnector::new().context("Initializing TLS")?;
            let tls = connector
                .connect(&parsed.host, tcp)
                .with_context(|| format!("TLS handshake failed with {}", parsed.host))?;
            NetStream::Tls(Box::new(tls))
        } else {
            NetStream::Plain(tcp)
        };

        let host_hdr = if (parsed.https && parsed.port == 443) || (!parsed.https && parsed.port == 80)
        {
            parsed.host.clone()
        } else {
            format!("{}:{}", parsed.host, parsed.port)
        };
        let mut req = format!(
            "GET {} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: TxPlayer/1.12\r\nAccept: */*\r\nConnection: close\r\n",
            parsed.path_and_query
        );
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        // Read response headers up to \r\n\r\n
        let mut hdr_buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 512];
        let mut header_end = None;
        while hdr_buf.len() < 16_384 {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            hdr_buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos);
                break;
            }
        }
        let end_pos = header_end.ok_or_else(|| anyhow!("Malformed HTTP response from {addr}"))?;
        let hdr_text = String::from_utf8_lossy(&hdr_buf[..end_pos]).into_owned();
        let leftover = hdr_buf[end_pos + 4..].to_vec();

        let status_line = hdr_text.lines().next().unwrap_or("");
        let status_code = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(200);

        if matches!(status_code, 301 | 302 | 303 | 307 | 308)
            && let Some(loc) = hdr_text.lines().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("location")
                    .then(|| v.trim().to_string())
            })
        {
            if loc.starts_with("http://") || loc.starts_with("https://") {
                current_url = loc;
            } else {
                let scheme = if parsed.https { "https" } else { "http" };
                current_url = format!("{scheme}://{host_hdr}{loc}");
            }
            continue;
        }
        if status_code >= 400 {
            return Err(anyhow!("HTTP {status_code} from {current_url}"));
        }

        let mut icy_metaint = None;
        let mut icy_name = None;
        let mut content_type = None;
        for line in hdr_text.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match kl.as_str() {
                    "icy-metaint" => icy_metaint = val.parse::<usize>().ok().filter(|&n| n > 0),
                    "icy-name" if !val.is_empty() => icy_name = Some(val.to_string()),
                    "content-type" if !val.is_empty() => content_type = Some(val.to_string()),
                    _ => {}
                }
            }
        }
        return Ok((stream, hdr_text, leftover, icy_metaint, icy_name, content_type));
    }
    Err(anyhow!("Too many HTTP redirects for {url}"))
}

/// Performs an HTTP/HTTPS GET and returns the full response body (handles chunked transfer encoding).
pub fn http_get_body(url: &str, timeout: Duration) -> Result<Vec<u8>> {
    let (mut stream, hdr_text, mut body, _, _, _) = connect_http_stream(url, &[], timeout)?;
    let _ = stream.read_to_end(&mut body);
    let is_chunked = hdr_text
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    if is_chunked {
        Ok(decode_chunked_bytes(&body))
    } else {
        Ok(body)
    }
}

/// Performs an HTTP/HTTPS POST with custom headers and body.
pub fn http_post_body(
    url: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    payload: &[u8],
    timeout: Duration,
) -> Result<(u16, String)> {
    let parsed = parse_url(url)?;
    let addr = format!("{}:{}", parsed.host, parsed.port);
    let tcp = TcpStream::connect(&addr).with_context(|| format!("Connecting to {addr}"))?;
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));

    let mut stream = if parsed.https {
        let connector = TlsConnector::new().context("Initializing TLS")?;
        let tls = connector
            .connect(&parsed.host, tcp)
            .with_context(|| format!("TLS handshake failed with {}", parsed.host))?;
        NetStream::Tls(Box::new(tls))
    } else {
        NetStream::Plain(tcp)
    };

    let host_hdr = if (parsed.https && parsed.port == 443) || (!parsed.https && parsed.port == 80) {
        parsed.host.clone()
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };
    let mut req = format!(
        "POST {} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: TxPlayer/1.12\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        parsed.path_and_query,
        payload.len()
    );
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");

    let mut wire = req.into_bytes();
    wire.extend_from_slice(payload);
    stream.write_all(&wire)?;
    stream.flush()?;

    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

fn decode_chunked_bytes(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(rel_end) = data[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let line = String::from_utf8_lossy(&data[pos..pos + rel_end]);
        let hex = line.split(';').next().unwrap_or("").trim();
        let Ok(len) = usize::from_str_radix(hex, 16) else {
            break;
        };
        pos += rel_end + 2;
        if len == 0 || pos + len > data.len() {
            break;
        }
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len;
        if data.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    if out.is_empty() {
        data.to_vec()
    } else {
        out
    }
}

/// Parses Shoutcast/Icecast inline `StreamTitle='Artist - Track';` metadata blocks.
pub fn parse_icy_stream_title(meta_bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(meta_bytes);
    let key = "StreamTitle='";
    let start = text.find(key)? + key.len();
    let rest = &text[start..];
    let end = rest.find("';").or_else(|| rest.find('\''))?;
    let title = rest[..end].trim();
    if title.is_empty() {
        None
    } else {
        Some(title.to_string())
    }
}

/// Symphonia `MediaSource` wrapper that transparently strips inline ICY metadata blocks
/// and updates `LiveMetaHub` + `live_title` whenever a radio station changes tracks!
struct IcyStreamSource {
    stream: NetStream,
    leftover: Vec<u8>,
    leftover_pos: usize,
    metaint: Option<usize>,
    bytes_until_meta: usize,
    station_name: String,
    live_title: Arc<Mutex<Option<String>>>,
}

impl IcyStreamSource {
    fn read_raw(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.leftover_pos < self.leftover.len() {
            let avail = self.leftover.len() - self.leftover_pos;
            let take = avail.min(buf.len());
            buf[..take].copy_from_slice(&self.leftover[self.leftover_pos..self.leftover_pos + take]);
            self.leftover_pos += take;
            return Ok(take);
        }
        self.stream.read(buf)
    }

    fn read_raw_exact(&mut self, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.read_raw(buf)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream ended"));
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }
}

impl Read for IcyStreamSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(metaint) = self.metaint else {
            return self.read_raw(buf);
        };
        if self.bytes_until_meta == 0 {
            let mut len_b = [0u8; 1];
            self.read_raw_exact(&mut len_b)?;
            let meta_len = (len_b[0] as usize) * 16;
            if meta_len > 0 {
                let mut meta_buf = vec![0u8; meta_len];
                self.read_raw_exact(&mut meta_buf)?;
                if let Some(title) = parse_icy_stream_title(&meta_buf) {
                    if let Ok(mut g) = self.live_title.lock() {
                        *g = Some(title.clone());
                    }
                    let (artist, song) = title
                        .split_once(" - ")
                        .map(|(a, t)| (a.trim().to_string(), t.trim().to_string()))
                        .unwrap_or_else(|| (self.station_name.clone(), title));
                    LiveMetaHub::global().update(song, artist, self.station_name.clone(), None);
                }
            }
            self.bytes_until_meta = metaint;
        }
        let max_read = buf.len().min(self.bytes_until_meta);
        let n = self.read_raw(&mut buf[..max_read])?;
        self.bytes_until_meta -= n;
        Ok(n)
    }
}

impl Seek for IcyStreamSource {
    fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "HTTP live streams are not seekable",
        ))
    }
}

impl MediaSource for IcyStreamSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

enum HttpDecoderInner {
    Symphonia {
        format: Box<dyn FormatReader>,
        decoder: Box<dyn Decoder>,
        track_id: u32,
        sample_buf: Option<(usize, SampleBuffer<f32>)>,
    },
    Ffmpeg {
        child: Child,
        reader: BufReader<ChildStdout>,
    },
}

/// Live HTTP/HTTPS streaming audio decoder (pure-Rust Symphonia primary, `ffmpeg` fallback).
pub struct HttpStreamDecoder {
    inner: HttpDecoderInner,
    pub sample_rate: u32,
    pub channels: usize,
    pub bit_depth: Option<u32>,
    #[allow(dead_code)]
    pub station_name: Option<String>,
    #[allow(dead_code)]
    pub live_title: Arc<Mutex<Option<String>>>,
}

impl HttpStreamDecoder {
    pub fn open(url: &str) -> Result<Self> {
        // HLS playlists (.m3u8) go straight to ffmpeg streaming decoder
        if url.to_ascii_lowercase().contains(".m3u8") {
            return Self::open_ffmpeg_stream(url, None);
        }
        match Self::open_symphonia_stream(url) {
            Ok(dec) => Ok(dec),
            Err(sym_err) => Self::open_ffmpeg_stream(url, Some(sym_err)),
        }
    }

    fn open_symphonia_stream(url: &str) -> Result<Self> {
        let (stream, _hdr, leftover, metaint, icy_name, content_type) =
            connect_http_stream(url, &[("Icy-MetaData", "1")], Duration::from_secs(8))?;
        let live_title = Arc::new(Mutex::new(None));
        let station = icy_name.clone().unwrap_or_else(|| "Internet Radio".into());
        let src = IcyStreamSource {
            stream,
            leftover,
            leftover_pos: 0,
            metaint,
            bytes_until_meta: metaint.unwrap_or(0),
            station_name: station,
            live_title: Arc::clone(&live_title),
        };
        let mss = MediaSourceStream::new(Box::new(src), MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        if let Some(ref ct) = content_type {
            let ct_clean = ct.split(';').next().unwrap_or("").trim();
            hint.mime_type(ct_clean);
            if ct_clean.contains("flac") {
                hint.with_extension("flac");
            } else if ct_clean.contains("mpeg") {
                hint.with_extension("mp3");
            } else if ct_clean.contains("aac") {
                hint.with_extension("aac");
            } else if ct_clean.contains("ogg") {
                hint.with_extension("ogg");
            }
        }
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .context("Probing HTTP audio stream")?;
        let format = probed.format;
        let track = format
            .default_track()
            .ok_or_else(|| anyhow!("HTTP stream contains no audio track"))?;
        let params = track.codec_params.clone();
        if params.codec == CODEC_TYPE_NULL {
            return Err(anyhow!("Unsupported HTTP stream codec"));
        }
        let track_id = track.id;
        let sample_rate = params.sample_rate.unwrap_or(44_100);
        let channels = params.channels.map(|c| c.count()).unwrap_or(2).max(1);
        let bit_depth = params.bits_per_sample.or(params.bits_per_coded_sample);
        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .context("Creating stream decoder")?;

        Ok(Self {
            inner: HttpDecoderInner::Symphonia {
                format,
                decoder,
                track_id,
                sample_buf: None,
            },
            sample_rate,
            channels,
            bit_depth,
            station_name: icy_name,
            live_title,
        })
    }

    fn open_ffmpeg_stream(url: &str, sym_err: Option<anyhow::Error>) -> Result<Self> {
        let ffmpeg_bin = crate::tagger::find_ffmpeg()
            .unwrap_or_else(|| std::path::PathBuf::from("ffmpeg"));
        let mut child = Command::new(ffmpeg_bin)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-reconnect",
                "1",
                "-reconnect_streamed",
                "1",
                "-i",
                url,
                "-f",
                "f32le",
                "-ac",
                "2",
                "-ar",
                "48000",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| match sym_err {
                Some(se) => anyhow!("Stream decode failed ({se}); ffmpeg fallback unavailable: {e}"),
                None => anyhow!("HLS/stream playback requires ffmpeg: {e}"),
            })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Failed to capture ffmpeg stream pipe"))?;
        Ok(Self {
            inner: HttpDecoderInner::Ffmpeg {
                child,
                reader: BufReader::with_capacity(64 * 1024, stdout),
            },
            sample_rate: 48_000,
            channels: 2,
            bit_depth: Some(24),
            station_name: None,
            live_title: Arc::new(Mutex::new(None)),
        })
    }

    pub fn read_pcm_frames(&mut self, max_frames: usize, out: &mut Vec<f32>) -> Result<usize> {
        out.clear();
        match &mut self.inner {
            HttpDecoderInner::Symphonia {
                format,
                decoder,
                track_id,
                sample_buf,
            } => loop {
                let packet = match format.next_packet() {
                    Ok(p) => p,
                    Err(SymphoniaError::IoError(e))
                        if e.kind() == io::ErrorKind::UnexpectedEof =>
                    {
                        return Ok(0);
                    }
                    Err(SymphoniaError::ResetRequired) => {
                        decoder.reset();
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                if packet.track_id() != *track_id {
                    continue;
                }
                match decoder.decode(&packet) {
                    Ok(audio) => {
                        let spec = *audio.spec();
                        let ch = spec.channels.count().max(1);
                        let cap = audio.capacity();
                        let sb = match sample_buf {
                            Some((c, s)) if *c >= cap => s,
                            slot => {
                                *slot = Some((cap, SampleBuffer::<f32>::new(cap as u64, spec)));
                                &mut slot.as_mut().unwrap().1
                            }
                        };
                        sb.copy_interleaved_ref(audio);
                        out.extend_from_slice(sb.samples());
                        self.channels = ch;
                        return Ok(out.len() / ch);
                    }
                    Err(SymphoniaError::DecodeError(_)) => continue,
                    Err(e) => return Err(e.into()),
                }
            },
            HttpDecoderInner::Ffmpeg { reader, .. } => {
                let want_bytes = max_frames.max(256) * self.channels * 4;
                let mut buf = vec![0u8; want_bytes];
                let mut total = 0;
                while total < 4 * self.channels {
                    let n = reader.read(&mut buf[total..])?;
                    if n == 0 {
                        break;
                    }
                    total += n;
                }
                let aligned = (total / (4 * self.channels)) * (4 * self.channels);
                if aligned == 0 {
                    return Ok(0);
                }
                for chunk in buf[..aligned].as_chunks::<4>().0 {
                    out.push(f32::from_le_bytes(*chunk));
                }
                Ok(out.len() / self.channels)
            }
        }
    }
}

impl Drop for HttpStreamDecoder {
    fn drop(&mut self) {
        if let HttpDecoderInner::Ffmpeg { child, .. } = &mut self.inner {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ============================================================================
// Subsonic / OpenSubsonic (Navidrome / Airsonic / Gonic) Library Client
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubsonicConfig {
    #[serde(default)]
    pub server_url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Debug, Clone)]
pub struct SubsonicTrack {
    #[allow(dead_code)]
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_secs: Option<f64>,
    pub suffix: String,
    pub bit_rate: Option<u32>,
    pub stream_url: String,
}

#[derive(Debug, Clone)]
pub struct SubsonicAlbum {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub song_count: u32,
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn subsonic_auth_query(cfg: &SubsonicConfig) -> String {
    let salt = "txp7880";
    let token = md5_hex(format!("{}{salt}", cfg.password).as_bytes());
    format!(
        "u={}&t={token}&s={salt}&v=1.16.1&c=TxPlayer&f=json",
        percent_encode(cfg.username.trim())
    )
}

fn subsonic_base(cfg: &SubsonicConfig) -> Result<String> {
    let base = cfg.server_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(anyhow!("Enter a Subsonic / Navidrome server URL first"));
    }
    Ok(base.to_string())
}

pub fn subsonic_stream_url(cfg: &SubsonicConfig, song_id: &str) -> String {
    let base = cfg.server_url.trim().trim_end_matches('/');
    let auth = subsonic_auth_query(cfg);
    format!(
        "{base}/rest/stream.view?id={}&format=raw&{auth}",
        percent_encode(song_id)
    )
}

fn subsonic_call(cfg: &SubsonicConfig, endpoint: &str, extra_query: &str) -> Result<Value> {
    let base = subsonic_base(cfg)?;
    let auth = subsonic_auth_query(cfg);
    let url = if extra_query.is_empty() {
        format!("{base}/rest/{endpoint}?{auth}")
    } else {
        format!("{base}/rest/{endpoint}?{extra_query}&{auth}")
    };
    let bytes = http_get_body(&url, Duration::from_secs(6))?;
    let val: Value =
        serde_json::from_slice(&bytes).context("Parsing Subsonic JSON response")?;
    let root = val
        .get("subsonic-response")
        .ok_or_else(|| anyhow!("Unexpected Subsonic response format"))?;
    if root.get("status").and_then(|s| s.as_str()) != Some("ok") {
        let msg = root
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("Authentication or server error");
        return Err(anyhow!("Subsonic error: {msg}"));
    }
    Ok(root.clone())
}

pub fn subsonic_ping(cfg: &SubsonicConfig) -> Result<String> {
    let root = subsonic_call(cfg, "ping.view", "")?;
    let srv_type = root
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("Subsonic");
    let ver = root
        .get("serverVersion")
        .or_else(|| root.get("version"))
        .and_then(|v| v.as_str())
        .unwrap_or("1.16");
    Ok(format!("Connected to {srv_type} ({ver})"))
}

fn parse_subsonic_song(cfg: &SubsonicConfig, item: &Value) -> Option<SubsonicTrack> {
    let id = item.get("id")?.as_str()?.to_string();
    let title = item
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Untitled")
        .to_string();
    let artist = item
        .get("artist")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Artist")
        .to_string();
    let album = item
        .get("album")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let duration_secs = item.get("duration").and_then(|v| v.as_f64());
    let suffix = item
        .get("suffix")
        .and_then(|v| v.as_str())
        .unwrap_or("flac")
        .to_ascii_uppercase();
    let bit_rate = item
        .get("bitRate")
        .and_then(|v| v.as_u64())
        .map(|b| b as u32);
    let stream_url = subsonic_stream_url(cfg, &id);
    Some(SubsonicTrack {
        id,
        title,
        artist,
        album,
        duration_secs,
        suffix,
        bit_rate,
        stream_url,
    })
}

pub fn subsonic_recent_albums(cfg: &SubsonicConfig) -> Result<Vec<SubsonicAlbum>> {
    let root = subsonic_call(cfg, "getAlbumList2.view", "type=newest&size=40")?;
    let mut albums = Vec::new();
    if let Some(arr) = root
        .get("albumList2")
        .and_then(|l| l.get("album"))
        .and_then(|a| a.as_array())
    {
        for item in arr {
            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                albums.push(SubsonicAlbum {
                    id: id.to_string(),
                    name: item
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Untitled Album")
                        .to_string(),
                    artist: item
                        .get("artist")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown Artist")
                        .to_string(),
                    song_count: item
                        .get("songCount")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32,
                });
            }
        }
    }
    Ok(albums)
}

pub fn subsonic_album_tracks(cfg: &SubsonicConfig, album_id: &str) -> Result<Vec<SubsonicTrack>> {
    let root = subsonic_call(
        cfg,
        "getAlbum.view",
        &format!("id={}", percent_encode(album_id)),
    )?;
    let mut tracks = Vec::new();
    if let Some(arr) = root
        .get("album")
        .and_then(|a| a.get("song"))
        .and_then(|s| s.as_array())
    {
        for item in arr {
            if let Some(t) = parse_subsonic_song(cfg, item) {
                tracks.push(t);
            }
        }
    }
    Ok(tracks)
}

pub fn subsonic_search(cfg: &SubsonicConfig, query: &str) -> Result<Vec<SubsonicTrack>> {
    let root = subsonic_call(
        cfg,
        "search3.view",
        &format!(
            "query={}&songCount=40&albumCount=0&artistCount=0",
            percent_encode(query.trim())
        ),
    )?;
    let mut tracks = Vec::new();
    if let Some(arr) = root
        .get("searchResult3")
        .and_then(|s| s.get("song"))
        .and_then(|a| a.as_array())
    {
        for item in arr {
            if let Some(t) = parse_subsonic_song(cfg, item) {
                tracks.push(t);
            }
        }
    }
    Ok(tracks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }

    #[test]
    fn parses_icy_stream_title_correctly() {
        let meta = b"StreamTitle='Bill Evans - Waltz for Debby';StreamUrl='';\0\0\0";
        assert_eq!(
            parse_icy_stream_title(meta).as_deref(),
            Some("Bill Evans - Waltz for Debby")
        );
        assert_eq!(parse_icy_stream_title(b"StreamTitle='';"), None);
    }

    #[test]
    fn builds_valid_subsonic_stream_url_with_salted_token() {
        let cfg = SubsonicConfig {
            server_url: "https://music.local:4533/".into(),
            username: "tuxie".into(),
            password: "secret".into(),
        };
        let url = subsonic_stream_url(&cfg, "song-42");
        assert!(url.starts_with("https://music.local:4533/rest/stream.view?id=song-42&format=raw&"));
        assert!(url.contains("u=tuxie"));
        assert!(url.contains("s=txp7880"));
        assert!(url.contains("c=TxPlayer"));
    }
}
