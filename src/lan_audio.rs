//! Multi-protocol LAN Audio Output & Receiver Bridge (100% pure Rust, zero extra crates).
//!
//! Supports routing TxPlayer's post-DSP or bit-perfect audio stream directly to network speakers:
//! - **UPnP / DLNA (AVTransport)**: SSDP multicast discovery, XML descriptor parsing, SOAP
//!   transport control, and local HTTP lossless WAV streaming (24-bit / 16-bit PCM).
//! - **TxLink Native LAN Bridge**: Ultra-clean lossless 32-bit float PCM over TCP (up to 384 kHz)
//!   with UDP auto-discovery and built-in/headless `--receiver` mode for another PC, Mac, or
//!   Raspberry Pi plugged into speakers (e.g. Klipsch R-41PM via USB-B / Optical).
//! - **Web Audio Sink**: Live lossless WAV stream served directly by `LanRemoteServer` so any
//!   browser on the LAN (phone, tablet, laptop, TV) can act as a wireless speaker output.
//!
//! Designed cleanly so Phase 2 protocols (**Chromecast**, **AirPlay RAOP**) plug directly into
//! `LanProtocol`, `LanDeviceRegistry`, and `open_lan_output_stream`.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use crossbeam_channel::{Receiver, Sender, bounded};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use serde::{Deserialize, Serialize};

use crate::audio::{AudioEvent, VisualTap, choose_target_sample_rate, volume_to_gain};
use crate::dsp::{RealtimeDsp, SharedDspParams};
use crate::exclusive::ExclusiveDeviceGuard;
use crate::plugins::OversamplingMode;
use crate::remote::detect_lan_ip;

pub const LAN_DEVICE_PREFIX: &str = "lan://";
pub const WEB_SINK_DEVICE_ID: &str = "lan://websink/remote";
pub const MULTIROOM_TXLINK_DEVICE_ID: &str = "lan://txgroup/active";
pub const TXLINK_DISCOVERY_PORT: u16 = 7879;
pub const TXLINK_DEFAULT_PORT: u16 = 7880;
const TXLINK_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 78, 79);
const TXLINK_DISCOVER_PROBE: &[u8] = b"TXLINK_DISCOVER_V1";
const TXLINK_MAGIC: &[u8; 4] = b"TXLK";
const TXLINK_VERSION: u8 = 1;

const PKT_CONFIG: u8 = 1;
const PKT_AUDIO: u8 = 2;
const PKT_CONTROL: u8 = 3;

const CTRL_PAUSE: u8 = 1;
const CTRL_RESUME: u8 = 2;
const CTRL_FLUSH: u8 = 3;
const CTRL_STOP: u8 = 4;

/// Supported network speaker / audio bridge protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LanProtocol {
    UpnpDlna,
    TxLink,
    TxLinkGroup,
    WebSink,
    Chromecast,
    AirPlay,
}

impl LanProtocol {
    pub fn badge(self) -> &'static str {
        match self {
            LanProtocol::UpnpDlna => "DLNA",
            LanProtocol::TxLink => "TxLink",
            LanProtocol::TxLinkGroup => "Multi-Room",
            LanProtocol::WebSink => "Web",
            LanProtocol::Chromecast => "Cast",
            LanProtocol::AirPlay => "AirPlay",
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            LanProtocol::UpnpDlna => "UPnP / DLNA",
            LanProtocol::TxLink => "TxLink LAN Bridge",
            LanProtocol::TxLinkGroup => "Multi-Room TxLink Sync",
            LanProtocol::WebSink => "LAN Browser Sink",
            LanProtocol::Chromecast => "Chromecast",
            LanProtocol::AirPlay => "AirPlay",
        }
    }
}

/// Persisted room target inside the synchronized Multi-Room TxLink group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiRoomMember {
    pub device_id: String,
    pub name: String,
    pub address: String,
    /// Per-room acoustic/DAC alignment delay in milliseconds (0..=500 ms).
    #[serde(default)]
    pub delay_ms: u16,
    #[serde(default = "default_member_enabled")]
    pub enabled: bool,
}

fn default_member_enabled() -> bool {
    true
}

/// Live LAN audio behavior toggles synced from `PluginConfig`.
#[derive(Debug, Clone)]
pub struct LanRuntimeConfig {
    pub advertise_ip: String,
    pub hardware_volume: bool,
    pub bit_perfect_passthrough: bool,
    pub multiroom_members: Vec<MultiRoomMember>,
}

impl Default for LanRuntimeConfig {
    fn default() -> Self {
        Self {
            advertise_ip: String::new(),
            hardware_volume: false,
            bit_perfect_passthrough: true,
            multiroom_members: Vec::new(),
        }
    }
}

static RUNTIME_CONFIG: OnceLock<Mutex<LanRuntimeConfig>> = OnceLock::new();

pub fn get_lan_runtime_config() -> LanRuntimeConfig {
    RUNTIME_CONFIG
        .get_or_init(|| Mutex::new(LanRuntimeConfig::default()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn set_lan_runtime_config(cfg: LanRuntimeConfig) {
    if let Ok(mut g) = RUNTIME_CONFIG
        .get_or_init(|| Mutex::new(LanRuntimeConfig::default()))
        .lock()
    {
        *g = cfg;
    }
}

/// Returns the user-configured advertised LAN IPv4 (if valid) or auto-detects the active LAN IP.
pub fn effective_lan_ip() -> String {
    let cfg = get_lan_runtime_config();
    let trimmed = cfg.advertise_ip.trim();
    if !trimmed.is_empty() && trimmed.parse::<Ipv4Addr>().is_ok() {
        return trimmed.to_string();
    }
    detect_lan_ip().unwrap_or_else(|| "127.0.0.1".into())
}

/// Live currently-playing track metadata + JPEG album artwork shared across DLNA, Cast, AirPlay & Web Remote.
#[derive(Debug, Clone, Default)]
pub struct LanTrackMeta {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover_jpeg: Option<Vec<u8>>,
    pub generation: u64,
}

pub struct LiveMetaHub {
    inner: Mutex<LanTrackMeta>,
}

static GLOBAL_META_HUB: OnceLock<LiveMetaHub> = OnceLock::new();

impl LiveMetaHub {
    pub fn global() -> &'static Self {
        GLOBAL_META_HUB.get_or_init(|| Self {
            inner: Mutex::new(LanTrackMeta::default()),
        })
    }

    pub fn update(&self, title: String, artist: String, album: String, cover_path: Option<&Path>) {
        let cover_jpeg = cover_path.and_then(load_cover_as_jpeg);
        if let Ok(mut g) = self.inner.lock() {
            g.title = title;
            g.artist = artist;
            g.album = album;
            g.cover_jpeg = cover_jpeg;
            g.generation = g.generation.wrapping_add(1).max(1);
        }
    }

    pub fn snapshot(&self) -> LanTrackMeta {
        self.inner.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn generation(&self) -> u64 {
        self.inner.lock().map(|g| g.generation).unwrap_or(0)
    }

    pub fn cover_jpeg(&self) -> Option<Vec<u8>> {
        self.inner.lock().ok().and_then(|g| g.cover_jpeg.clone())
    }
}

fn load_cover_as_jpeg(path: &Path) -> Option<Vec<u8>> {
    let raw = std::fs::read(path).ok()?;
    if raw.len() >= 3 && raw[0] == 0xFF && raw[1] == 0xD8 && raw[2] == 0xFF {
        return Some(raw);
    }
    let img = image::load_from_memory(&raw).ok()?;
    let rgb = img.to_rgb8();
    let mut out = Cursor::new(Vec::with_capacity(32 * 1024));
    rgb.write_to(&mut out, image::ImageFormat::Jpeg).ok()?;
    Some(out.into_inner())
}

/// Optional original-file pass-through descriptor for Bit-Perfect DLNA / Chromecast playback.
#[derive(Debug, Clone)]
pub struct PassthroughFileSpec {
    pub path: PathBuf,
    pub mime: &'static str,
    pub ext: &'static str,
    pub codec_label: &'static str,
    pub file_size: u64,
    pub start_secs: f64,
}

pub fn passthrough_file_for_spec(
    path: &Path,
    cue_start: f64,
    cue_end: Option<f64>,
    start_offset: f64,
) -> Option<PassthroughFileSpec> {
    if cue_start > 0.01 || cue_end.is_some() {
        return None;
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let (mime, ext_static, codec_label) = match ext.as_str() {
        "flac" => ("audio/flac", "flac", "FLAC"),
        "wav" | "wave" => ("audio/wav", "wav", "WAV"),
        "aif" | "aiff" | "aifc" => ("audio/aiff", "aiff", "AIFF"),
        "mp3" => ("audio/mpeg", "mp3", "MP3"),
        "m4a" | "mp4" => ("audio/mp4", "m4a", "ALAC/AAC"),
        "ogg" | "oga" => ("audio/ogg", "ogg", "OGG"),
        _ => return None,
    };
    let file_size = std::fs::metadata(path).ok()?.len();
    if file_size == 0 {
        return None;
    }
    Some(PassthroughFileSpec {
        path: path.to_path_buf(),
        mime,
        ext: ext_static,
        codec_label,
        file_size,
        start_secs: start_offset.max(0.0),
    })
}

/// Discovered or manually added LAN audio output target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanDevice {
    /// Stable URI identifier persisted in `preferred_device` & `DeviceProfile`.
    pub id: String,
    pub name: String,
    pub protocol: LanProtocol,
    /// `host:port` (or display endpoint).
    pub address: String,
    /// UPnP AVTransport SOAP control URL.
    pub control_url: Option<String>,
    /// UPnP RenderingControl SOAP URL (optional hardware volume).
    pub rendering_url: Option<String>,
    /// Model / attached hardware description (e.g. "Klipsch R-41PM · USB DAC").
    pub model: Option<String>,
    /// Maximum PCM sample rate supported by this endpoint.
    pub max_sample_rate: u32,
    /// True if manually added by the user (preserved across SSDP/UDP rescans).
    #[serde(default)]
    pub manual: bool,
}

impl LanDevice {
    pub fn picker_label(&self) -> String {
        match &self.model {
            Some(m) if !m.is_empty() && !self.name.contains(m) => {
                format!("{} · {} [{}]", self.name, m, self.protocol.badge())
            }
            _ => format!("{} [{}]", self.name, self.protocol.badge()),
        }
    }

    pub fn short_display_name(&self) -> String {
        format!("{} ({})", self.name, self.protocol.badge())
    }
}

pub fn is_lan_device_id(id: &str) -> bool {
    id.starts_with(LAN_DEVICE_PREFIX)
}

/// Returns a human-friendly name for any `preferred_device` string (local or `lan://...`).
pub fn display_name_for_device_id(id: &str) -> String {
    if !is_lan_device_id(id) {
        return id.to_string();
    }
    if let Some(dev) = LanDeviceRegistry::global().find_by_id(id) {
        return dev.short_display_name();
    }
    if id == WEB_SINK_DEVICE_ID {
        return "LAN Browser Audio Sink (Web)".to_string();
    }
    if id == MULTIROOM_TXLINK_DEVICE_ID {
        let count = get_lan_runtime_config()
            .multiroom_members
            .iter()
            .filter(|m| m.enabled)
            .count();
        return format!("Multi-Room TxLink ({count} rooms)");
    }
    if let Some(rest) = id.strip_prefix("lan://txlink/") {
        return format!("TxLink {rest}");
    }
    if let Some(rest) = id.strip_prefix("lan://dlna/") {
        return format!("DLNA {rest}");
    }
    if let Some(rest) = id.strip_prefix("lan://cast/") {
        return format!("Chromecast {rest}");
    }
    if let Some(rest) = id.strip_prefix("lan://airplay/") {
        return format!("AirPlay {rest}");
    }
    id.to_string()
}

/// Process-wide registry of discovered & manually configured LAN audio devices.
pub struct LanDeviceRegistry {
    discovered: Mutex<Vec<LanDevice>>,
    manual: Mutex<Vec<LanDevice>>,
    web_sink_enabled: AtomicBool,
    web_sink_url: Mutex<Option<String>>,
    scanning: AtomicBool,
    last_error: Mutex<Option<String>>,
}

static GLOBAL_REGISTRY: OnceLock<LanDeviceRegistry> = OnceLock::new();

impl LanDeviceRegistry {
    pub fn global() -> &'static Self {
        GLOBAL_REGISTRY.get_or_init(|| Self {
            discovered: Mutex::new(Vec::new()),
            manual: Mutex::new(Vec::new()),
            web_sink_enabled: AtomicBool::new(false),
            web_sink_url: Mutex::new(None),
            scanning: AtomicBool::new(false),
            last_error: Mutex::new(None),
        })
    }

    pub fn is_scanning(&self) -> bool {
        self.scanning.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_web_sink_available(&self, enabled: bool, lan_url: Option<&str>) {
        self.web_sink_enabled.store(enabled, Ordering::Relaxed);
        if let Ok(mut g) = self.web_sink_url.lock() {
            *g = lan_url.map(|s| s.to_string());
        }
    }

    pub fn load_manual_devices(&self, devices: Vec<LanDevice>) {
        if let Ok(mut g) = self.manual.lock() {
            *g = devices;
        }
    }

    pub fn manual_devices(&self) -> Vec<LanDevice> {
        self.manual
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn add_manual_txlink(&self, name: &str, host_port: &str) -> Result<LanDevice> {
        let addr = normalize_host_port(host_port, TXLINK_DEFAULT_PORT)?;
        let clean_name = if name.trim().is_empty() {
            format!("TxLink ({addr})")
        } else {
            name.trim().to_string()
        };
        let dev = LanDevice {
            id: format!("lan://txlink/{addr}"),
            name: clean_name,
            protocol: LanProtocol::TxLink,
            address: addr,
            control_url: None,
            rendering_url: None,
            model: Some("Manual TxLink Bridge".into()),
            max_sample_rate: 384_000,
            manual: true,
        };
        if let Ok(mut g) = self.manual.lock() {
            g.retain(|d| d.id != dev.id);
            g.push(dev.clone());
        }
        Ok(dev)
    }

    pub fn add_manual_upnp(&self, description_url: &str) -> Result<LanDevice> {
        let url = description_url.trim();
        let mut dev = fetch_upnp_device_description(url)?;
        dev.manual = true;
        if let Ok(mut g) = self.manual.lock() {
            g.retain(|d| d.id != dev.id);
            g.push(dev.clone());
        }
        Ok(dev)
    }

    pub fn add_manual_chromecast(&self, name: &str, host_port: &str) -> Result<LanDevice> {
        let addr = normalize_host_port(host_port, crate::lan_cast::CAST_DEFAULT_PORT)?;
        let clean_name = if name.trim().is_empty() {
            format!("Chromecast ({addr})")
        } else {
            name.trim().to_string()
        };
        let dev = LanDevice {
            id: format!("lan://cast/{addr}"),
            name: clean_name,
            protocol: LanProtocol::Chromecast,
            address: addr,
            control_url: None,
            rendering_url: None,
            model: Some("Manual Chromecast".into()),
            max_sample_rate: 96_000,
            manual: true,
        };
        if let Ok(mut g) = self.manual.lock() {
            g.retain(|d| d.id != dev.id);
            g.push(dev.clone());
        }
        Ok(dev)
    }

    pub fn add_manual_airplay(&self, name: &str, host_port: &str) -> Result<LanDevice> {
        let addr = normalize_host_port(host_port, crate::lan_airplay::AIRPLAY_DEFAULT_PORT)?;
        let clean_name = if name.trim().is_empty() {
            format!("AirPlay ({addr})")
        } else {
            name.trim().to_string()
        };
        let dev = LanDevice {
            id: format!("lan://airplay/{addr}"),
            name: clean_name,
            protocol: LanProtocol::AirPlay,
            address: addr,
            control_url: Some("raop://cn=0,1;et=0".into()),
            rendering_url: None,
            model: Some("Manual AirPlay RAOP".into()),
            max_sample_rate: crate::lan_airplay::RAOP_SAMPLE_RATE,
            manual: true,
        };
        if let Ok(mut g) = self.manual.lock() {
            g.retain(|d| d.id != dev.id);
            g.push(dev.clone());
        }
        Ok(dev)
    }

    pub fn remove_manual(&self, id: &str) {
        if let Ok(mut g) = self.manual.lock() {
            g.retain(|d| d.id != id);
        }
    }

    /// Returns all currently known LAN speakers (TxLink + UPnP/DLNA + manual + Web Sink).
    pub fn list(&self) -> Vec<LanDevice> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();

        if let Ok(g) = self.discovered.lock() {
            for d in g.iter() {
                if seen.insert(d.id.clone()) {
                    out.push(d.clone());
                }
            }
        }
        if let Ok(g) = self.manual.lock() {
            for d in g.iter() {
                if seen.insert(d.id.clone()) {
                    out.push(d.clone());
                }
            }
        }
        let multi_rooms: Vec<MultiRoomMember> = get_lan_runtime_config()
            .multiroom_members
            .into_iter()
            .filter(|m| m.enabled)
            .collect();
        if !multi_rooms.is_empty() && seen.insert(MULTIROOM_TXLINK_DEVICE_ID.to_string()) {
            let names: Vec<&str> = multi_rooms.iter().map(|m| m.name.as_str()).take(3).collect();
            let suffix = if multi_rooms.len() > 3 { "…" } else { "" };
            out.push(LanDevice {
                id: MULTIROOM_TXLINK_DEVICE_ID.to_string(),
                name: format!("Multi-Room TxLink ({} rooms)", multi_rooms.len()),
                protocol: LanProtocol::TxLinkGroup,
                address: format!("{}{suffix}", names.join(" + ")),
                control_url: None,
                rendering_url: None,
                model: Some(format!("{}{suffix}", names.join(" + "))),
                max_sample_rate: 384_000,
                manual: false,
            });
        }
        if self.web_sink_enabled.load(Ordering::Relaxed) {
            let url = self
                .web_sink_url
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "LAN Remote".into());
            out.push(LanDevice {
                id: WEB_SINK_DEVICE_ID.to_string(),
                name: "LAN Browser Audio Sink".into(),
                protocol: LanProtocol::WebSink,
                address: url,
                control_url: None,
                rendering_url: None,
                model: Some("Play in any browser on Wi-Fi".into()),
                max_sample_rate: 48_000,
                manual: false,
            });
        }
        out.sort_by_key(|a| a.name.to_lowercase());
        out
    }

    pub fn find_by_id(&self, id: &str) -> Option<LanDevice> {
        if let Some(found) = self.list().into_iter().find(|d| d.id == id) {
            return Some(found);
        }
        // Fallback: allow connecting to a persisted `lan://txlink/host:port`, `lan://cast/host:port`, or `lan://airplay/host:port` even before rescan
        if let Some(addr) = id.strip_prefix("lan://txlink/") {
            return Some(LanDevice {
                id: id.to_string(),
                name: format!("TxLink ({addr})"),
                protocol: LanProtocol::TxLink,
                address: addr.to_string(),
                control_url: None,
                rendering_url: None,
                model: None,
                max_sample_rate: 384_000,
                manual: false,
            });
        }
        if let Some(addr) = id.strip_prefix("lan://cast/")
            && addr.contains(':')
        {
            return Some(LanDevice {
                id: id.to_string(),
                name: format!("Chromecast ({addr})"),
                protocol: LanProtocol::Chromecast,
                address: addr.to_string(),
                control_url: None,
                rendering_url: None,
                model: None,
                max_sample_rate: 96_000,
                manual: false,
            });
        }
        if let Some(addr) = id.strip_prefix("lan://airplay/")
            && addr.contains(':')
        {
            return Some(LanDevice {
                id: id.to_string(),
                name: format!("AirPlay ({addr})"),
                protocol: LanProtocol::AirPlay,
                address: addr.to_string(),
                control_url: None,
                rendering_url: None,
                model: None,
                max_sample_rate: crate::lan_airplay::RAOP_SAMPLE_RATE,
                manual: false,
            });
        }
        if id == WEB_SINK_DEVICE_ID {
            return Some(LanDevice {
                id: WEB_SINK_DEVICE_ID.to_string(),
                name: "LAN Browser Audio Sink".into(),
                protocol: LanProtocol::WebSink,
                address: "Web Remote".into(),
                control_url: None,
                rendering_url: None,
                model: Some("Play in any browser on Wi-Fi".into()),
                max_sample_rate: 48_000,
                manual: false,
            });
        }
        None
    }

    /// Triggers a non-blocking LAN discovery sweep (UPnP/DLNA SSDP + TxLink UDP beacon).
    pub fn refresh_async(&self) {
        if self
            .scanning
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let _ = thread::Builder::new()
            .name("txplayer-lan-discover".into())
            .spawn(move || {
                let reg = LanDeviceRegistry::global();
                let mut found = Vec::new();
                let mut err_note = None;

                // Run TxLink discovery, mDNS (Chromecast + AirPlay RAOP), and UPnP/DLNA SSDP in parallel
                let txlink_handle = thread::spawn(|| discover_txlink_receivers(Duration::from_millis(900)));
                let mdns_handle = thread::spawn(|| {
                    crate::lan_mdns::discover_mdns_devices(Duration::from_millis(1200))
                });
                let dlna_res = discover_upnp_renderers(Duration::from_millis(1200));

                match txlink_handle.join() {
                    Ok(Ok(devs)) => found.extend(devs),
                    Ok(Err(e)) => err_note = Some(format!("TxLink scan: {e}")),
                    Err(_) => {}
                }
                match mdns_handle.join() {
                    Ok(Ok(devs)) => found.extend(devs),
                    Ok(Err(e)) => {
                        if err_note.is_none() {
                            err_note = Some(format!("mDNS scan: {e}"));
                        }
                    }
                    Err(_) => {}
                }
                match dlna_res {
                    Ok(devs) => found.extend(devs),
                    Err(e) => {
                        if err_note.is_none() {
                            err_note = Some(format!("DLNA scan: {e}"));
                        }
                    }
                }

                // Deduplicate by id
                let mut deduped = Vec::new();
                let mut seen = HashSet::new();
                for dev in found {
                    if seen.insert(dev.id.clone()) {
                        deduped.push(dev);
                    }
                }

                if let Ok(mut g) = reg.discovered.lock() {
                    *g = deduped;
                }
                if let Ok(mut g) = reg.last_error.lock() {
                    *g = err_note;
                }
                reg.scanning.store(false, Ordering::Release);
            });
    }
}

fn normalize_host_port(input: &str, default_port: u16) -> Result<String> {
    let trimmed = input.trim().trim_start_matches("http://").trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(anyhow!("Address cannot be empty"));
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        let port: u16 = port_str
            .parse()
            .with_context(|| format!("Invalid port '{port_str}'"))?;
        if host.trim().is_empty() {
            return Err(anyhow!("Host cannot be empty"));
        }
        Ok(format!("{}:{port}", host.trim()))
    } else {
        Ok(format!("{trimmed}:{default_port}"))
    }
}

// ============================================================================
// Live Lossless WAV Broadcast Hub (Shared by UPnP/DLNA + Web Audio Sink)
// ============================================================================

#[derive(Debug, Clone, Copy)]
pub struct LiveStreamFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub generation: u64,
    pub active: bool,
}

impl Default for LiveStreamFormat {
    fn default() -> Self {
        Self {
            sample_rate: 44_100,
            channels: 2,
            bits_per_sample: 16,
            generation: 0,
            active: false,
        }
    }
}

/// Connects a TCP socket to `addr` (`host:port`) with a bounded connect timeout so offline
/// or blackholed LAN IPs never stall for OS SYN-retransmit durations (20–120 s).
pub(crate) fn connect_tcp_with_timeout(addr: &str, timeout: Duration) -> Result<TcpStream> {
    let addrs: Vec<SocketAddr> = addr
        .to_socket_addrs()
        .with_context(|| format!("Resolving {addr}"))?
        .collect();
    if addrs.is_empty() {
        return Err(anyhow!("No socket addresses resolved for {addr}"));
    }
    let per_addr = (timeout / addrs.len().min(4) as u32).max(Duration::from_millis(500));
    let mut last_err = None;
    for sock_addr in addrs {
        match TcpStream::connect_timeout(&sock_addr, per_addr) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .map(anyhow::Error::from)
        .unwrap_or_else(|| anyhow!("Failed to connect to {addr}")))
        .with_context(|| format!("Connecting to {addr}"))
}

/// Multi-client lossless PCM/WAV broadcast hub.
const MAX_HUB_SUBSCRIBERS: usize = 8;

pub struct LiveAudioHub {
    format: Mutex<LiveStreamFormat>,
    clients: Mutex<Vec<Sender<Arc<[u8]>>>>,
}

static WEB_SINK_HUB: OnceLock<Arc<LiveAudioHub>> = OnceLock::new();

impl LiveAudioHub {
    pub fn new() -> Self {
        Self {
            format: Mutex::new(LiveStreamFormat::default()),
            clients: Mutex::new(Vec::new()),
        }
    }

    /// Global hub served by `LanRemoteServer` at `/api/stream.wav`.
    pub fn web_sink() -> Arc<Self> {
        Arc::clone(WEB_SINK_HUB.get_or_init(|| Arc::new(Self::new())))
    }

    pub fn format(&self) -> LiveStreamFormat {
        self.format.lock().map(|g| *g).unwrap_or_default()
    }

    pub fn configure(&self, sample_rate: u32, channels: u16, bits_per_sample: u16) -> u64 {
        let mut stream_gen = 1;
        if let Ok(mut f) = self.format.lock() {
            f.sample_rate = sample_rate.max(8_000);
            f.channels = channels.clamp(1, 8);
            f.bits_per_sample = if bits_per_sample == 24 { 24 } else { 16 };
            f.generation = f.generation.wrapping_add(1).max(1);
            f.active = true;
            stream_gen = f.generation;
        }
        // Disconnect old clients cleanly so renderers/browsers pick up the fresh WAV header
        if let Ok(mut clients) = self.clients.lock() {
            clients.clear();
        }
        stream_gen
    }

    pub fn bump_generation(&self) -> u64 {
        let mut stream_gen = 1;
        if let Ok(mut f) = self.format.lock() {
            f.generation = f.generation.wrapping_add(1).max(1);
            stream_gen = f.generation;
        }
        if let Ok(mut clients) = self.clients.lock() {
            clients.clear();
        }
        stream_gen
    }

    pub fn deactivate(&self) {
        if let Ok(mut f) = self.format.lock() {
            f.active = false;
        }
        if let Ok(mut clients) = self.clients.lock() {
            clients.clear();
        }
    }

    #[cfg(test)]
    pub fn client_count(&self) -> usize {
        self.clients.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn try_subscribe(&self) -> Option<(LiveStreamFormat, Receiver<Arc<[u8]>>)> {
        let fmt = self.format();
        let (tx, rx) = bounded(128);
        let mut clients = self.clients.lock().ok()?;
        if clients.len() >= MAX_HUB_SUBSCRIBERS {
            return None;
        }
        clients.push(tx);
        Some((fmt, rx))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn subscribe(&self) -> (LiveStreamFormat, Receiver<Arc<[u8]>>) {
        if let Some(sub) = self.try_subscribe() {
            sub
        } else {
            let (_tx, rx) = bounded(1);
            (self.format(), rx)
        }
    }

    pub fn broadcast_pcm(&self, chunk: impl Into<Arc<[u8]>>) {
        let shared: Arc<[u8]> = chunk.into();
        if shared.is_empty() {
            return;
        }
        if let Ok(mut clients) = self.clients.lock() {
            clients.retain(|tx| match tx.try_send(Arc::clone(&shared)) {
                Ok(()) => true,
                Err(crossbeam_channel::TrySendError::Full(_)) => true,
                Err(crossbeam_channel::TrySendError::Disconnected(_)) => false,
            });
        }
    }
}

/// Constructs a standards-compliant streaming RIFF/WAVE PCM header (44 bytes).
/// Uses `0x7FFF_FFFF` chunk sizes so DLNA renderers & web browsers stream continuously.
pub fn build_streaming_wav_header(
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
) -> [u8; 44] {
    let block_align = channels.saturating_mul(bits_per_sample / 8);
    let byte_rate = sample_rate.saturating_mul(block_align as u32);
    let data_size: u32 = 0x7FFF_F000;
    let riff_size: u32 = data_size.saturating_add(36);

    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM format = 1
    hdr[22..24].copy_from_slice(&channels.to_le_bytes());
    hdr[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&bits_per_sample.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_size.to_le_bytes());
    hdr
}

/// Encodes interleaved `f32` samples `[-1.0, 1.0]` into little-endian 16-bit or 24-bit PCM bytes.
pub fn encode_pcm_bytes(samples: &[f32], bits_per_sample: u16, out: &mut Vec<u8>) {
    out.clear();
    if bits_per_sample == 24 {
        out.reserve(samples.len() * 3);
        for &s in samples {
            let clamped = s.clamp(-1.0, 1.0);
            let v = (clamped * 8_388_607.0).round() as i32;
            let bytes = v.to_le_bytes();
            out.push(bytes[0]);
            out.push(bytes[1]);
            out.push(bytes[2]);
        }
    } else {
        out.reserve(samples.len() * 2);
        for &s in samples {
            let clamped = s.clamp(-1.0, 1.0);
            let v = (clamped * 32_767.0).round() as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// Serves a live streaming WAV HTTP response (`GET` or `HEAD`) from a `LiveAudioHub`.
pub fn serve_live_wav_http_client(
    stream: &mut TcpStream,
    hub: &Arc<LiveAudioHub>,
    head_only: bool,
    dlna_headers: bool,
) {
    let extra = if dlna_headers {
        "transferMode.dlna.org: Streaming\r\ncontentFeatures.dlna.org: DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000\r\n"
    } else {
        ""
    };
    let resp_hdr = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nCache-Control: no-store\r\nAccept-Ranges: none\r\n{extra}Connection: close\r\n\r\n"
    );
    let _ = stream.set_write_timeout(Some(Duration::from_secs(4)));
    if head_only {
        if stream.write_all(resp_hdr.as_bytes()).is_ok() {
            let _ = stream.flush();
        }
        return;
    }

    let Some((fmt, rx)) = hub.try_subscribe() else {
        let _ = stream.write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    };
    if stream.write_all(resp_hdr.as_bytes()).is_err() {
        return;
    }
    let wav_hdr = build_streaming_wav_header(fmt.sample_rate, fmt.channels, fmt.bits_per_sample);
    if stream.write_all(&wav_hdr).is_err() {
        return;
    }

    // Stream live PCM packets until client disconnects or hub resets/deactivates
    while let Ok(chunk) = rx.recv_timeout(Duration::from_secs(15)) {
        if stream.write_all(&chunk).is_err() {
            break;
        }
    }
}

/// Parses an HTTP `Range: bytes=start-end` header into inclusive `(start, end)` bounds.
pub fn parse_http_byte_range(range_hdr: &str, file_size: u64) -> Option<(u64, u64)> {
    if file_size == 0 {
        return None;
    }
    let spec = range_hdr.trim().strip_prefix("bytes=")?;
    let first_range = spec.split(',').next()?.trim();
    let (start_s, end_s) = first_range.split_once('-')?;
    if start_s.is_empty() {
        // Suffix range: bytes=-N
        let suffix: u64 = end_s.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = file_size.saturating_sub(suffix);
        return Some((start, file_size - 1));
    }
    let start: u64 = start_s.trim().parse().ok()?;
    if start >= file_size {
        return None;
    }
    let end = if end_s.trim().is_empty() {
        file_size - 1
    } else {
        end_s.trim().parse::<u64>().ok()?.min(file_size - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

fn serve_http_file_with_range(
    stream: &mut TcpStream,
    file_spec: &PassthroughFileSpec,
    range_hdr: Option<&str>,
    head_only: bool,
) {
    let total = file_spec.file_size;
    let dlna_extra = "transferMode.dlna.org: Streaming\r\ncontentFeatures.dlna.org: DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000\r\n";
    let (status, start, end) = if let Some(r) = range_hdr {
        if let Some((s, e)) = parse_http_byte_range(r, total) {
            ("206 Partial Content", s, e)
        } else {
            let err = format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(err.as_bytes());
            return;
        }
    } else {
        ("200 OK", 0, total.saturating_sub(1))
    };

    let content_len = end.saturating_sub(start) + 1;
    let range_line = if status.starts_with("206") {
        format!("Content-Range: bytes {start}-{end}/{total}\r\n")
    } else {
        String::new()
    };
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Length: {content_len}\r\nAccept-Ranges: bytes\r\n{range_line}{dlna_extra}Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        file_spec.mime
    );
    let _ = stream.set_write_timeout(Some(Duration::from_secs(6)));
    if stream.write_all(hdr.as_bytes()).is_err() || head_only {
        let _ = stream.flush();
        return;
    }

    let Ok(mut file) = File::open(&file_spec.path) else {
        return;
    };
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    let mut remaining = content_len;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        match file.read(&mut buf[..to_read]) {
            Ok(0) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).is_err() {
                    break;
                }
                remaining -= n as u64;
            }
            Err(_) => break,
        }
    }
}

fn serve_cover_http_client(stream: &mut TcpStream, head_only: bool) {
    if let Some(jpeg) = LiveMetaHub::global().cover_jpeg() {
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            jpeg.len()
        );
        if stream.write_all(hdr.as_bytes()).is_ok() && !head_only {
            let _ = stream.write_all(&jpeg);
        }
    } else {
        let _ = stream.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    }
}

/// Ephemeral local HTTP server spun up per active UPnP/DLNA or Chromecast playback stream.
/// Serves live lossless WAV (`/stream/<gen>.wav`), bit-perfect pass-through files with HTTP Range
/// (`/file/<gen>.<ext>`), and JPEG album art (`/cover/<gen>.jpg`).
struct DlnaHttpServer {
    running: Arc<AtomicBool>,
    port: u16,
    lan_ip: String,
    token: String,
    passthrough: Arc<Mutex<Option<PassthroughFileSpec>>>,
    join: Option<JoinHandle<()>>,
}

fn generate_capability_token() -> String {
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

impl DlnaHttpServer {
    fn start(hub: Arc<LiveAudioHub>, passthrough_spec: Option<PassthroughFileSpec>) -> Result<Self> {
        const MAX_DLNA_CLIENTS: usize = 16;
        let listener =
            TcpListener::bind("0.0.0.0:0").context("Binding local HTTP audio stream port")?;
        let port = listener.local_addr()?.port();
        let _ = listener.set_nonblocking(true);
        let lan_ip = effective_lan_ip();
        let running = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&running);
        let token = generate_capability_token();
        let expected_token = Arc::new(token.clone());
        let active_clients = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let passthrough = Arc::new(Mutex::new(passthrough_spec));
        let pt_arc = Arc::clone(&passthrough);

        let join = thread::Builder::new()
            .name("txplayer-dlna-http".into())
            .spawn(move || {
                while flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut sock, _)) => {
                            if active_clients.load(Ordering::Acquire) >= MAX_DLNA_CLIENTS {
                                let _ = sock.write_all(
                                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                continue;
                            }
                            active_clients.fetch_add(1, Ordering::AcqRel);
                            let h = Arc::clone(&hub);
                            let pt = Arc::clone(&pt_arc);
                            let tok = Arc::clone(&expected_token);
                            let clients_cnt = Arc::clone(&active_clients);
                            let spawned = thread::Builder::new()
                                .name("txplayer-dlna-client".into())
                                .spawn(move || {
                                    struct DecGuard(Arc<std::sync::atomic::AtomicUsize>);
                                    impl Drop for DecGuard {
                                        fn drop(&mut self) {
                                            self.0.fetch_sub(1, Ordering::AcqRel);
                                        }
                                    }
                                    let _dec = DecGuard(clients_cnt);
                                    let _ = sock.set_read_timeout(Some(Duration::from_millis(800)));
                                    let mut buf = [0u8; 4096];
                                    let mut total = 0usize;
                                    while total < buf.len() {
                                        match sock.read(&mut buf[total..]) {
                                            Ok(0) => break,
                                            Ok(n) => {
                                                total += n;
                                                if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                                                    break;
                                                }
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                    if total == 0 {
                                        return;
                                    }
                                    let req = String::from_utf8_lossy(&buf[..total]);
                                    let line = req.lines().next().unwrap_or("");
                                    let mut parts = line.split_whitespace();
                                    let method = parts.next().unwrap_or("GET");
                                    let target = parts.next().unwrap_or("/");
                                    let raw_path = target.split('?').next().unwrap_or("/");
                                    let head_only = method.eq_ignore_ascii_case("HEAD");

                                    // Verify unguessable per-session capability prefix `/<token>/...`
                                    let Some(after_slash) = raw_path.strip_prefix('/') else {
                                        let _ = sock.write_all(
                                            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                        );
                                        return;
                                    };
                                    let Some((req_tok, sub_path)) = after_slash.split_once('/') else {
                                        let _ = sock.write_all(
                                            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                        );
                                        return;
                                    };
                                    if !constant_time_eq(req_tok.as_bytes(), tok.as_bytes()) {
                                        let _ = sock.write_all(
                                            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                        );
                                        return;
                                    }

                                    if sub_path.starts_with("cover/") {
                                        serve_cover_http_client(&mut sock, head_only);
                                        return;
                                    }
                                    if sub_path.starts_with("file/") {
                                        let range_hdr = req.lines().find_map(|l| {
                                            let (k, v) = l.split_once(':')?;
                                            k.trim()
                                                .eq_ignore_ascii_case("range")
                                                .then(|| v.trim().to_string())
                                        });
                                        if let Some(spec) =
                                            pt.lock().ok().and_then(|g| g.clone())
                                        {
                                            serve_http_file_with_range(
                                                &mut sock,
                                                &spec,
                                                range_hdr.as_deref(),
                                                head_only,
                                            );
                                        } else {
                                            let _ = sock.write_all(
                                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                            );
                                        }
                                        return;
                                    }
                                    if sub_path.starts_with("stream/") {
                                        serve_live_wav_http_client(&mut sock, &h, head_only, true);
                                        return;
                                    }
                                    let _ = sock.write_all(
                                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                });
                            if spawned.is_err() {
                                active_clients.fetch_sub(1, Ordering::AcqRel);
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(60));
                        }
                    }
                }
            })
            .ok();

        Ok(Self {
            running,
            port,
            lan_ip,
            token,
            passthrough,
            join,
        })
    }

    fn stream_url(&self, stream_gen: u64) -> String {
        format!(
            "http://{}:{}/{}/stream/{stream_gen}.wav",
            self.lan_ip, self.port, self.token
        )
    }

    fn file_url(&self, stream_gen: u64, ext: &str) -> String {
        format!(
            "http://{}:{}/{}/file/{stream_gen}.{ext}",
            self.lan_ip, self.port, self.token
        )
    }

    fn cover_url(&self, meta_gen: u64) -> String {
        format!(
            "http://{}:{}/{}/cover/{meta_gen}.jpg",
            self.lan_ip, self.port, self.token
        )
    }

    #[allow(dead_code)]
    fn set_passthrough(&self, spec: Option<PassthroughFileSpec>) {
        if let Ok(mut g) = self.passthrough.lock() {
            *g = spec;
        }
    }
}

impl Drop for DlnaHttpServer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

// ============================================================================
// UPnP / DLNA Discovery & SOAP Control (Pure Rust)
// ============================================================================

pub fn discover_upnp_renderers(timeout: Duration) -> Result<Vec<LanDevice>> {
    let sock = UdpSocket::bind("0.0.0.0:0").context("Binding SSDP UDP socket")?;
    sock.set_read_timeout(Some(Duration::from_millis(200)))?;

    let targets = [
        "urn:schemas-upnp-org:service:AVTransport:1",
        "urn:schemas-upnp-org:device:MediaRenderer:1",
    ];
    for st in targets {
        let msg = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {st}\r\n\r\n"
        );
        let _ = sock.send_to(msg.as_bytes(), "239.255.255.250:1900");
    }

    let deadline = Instant::now() + timeout;
    let mut locations = HashSet::new();
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                if let Some(loc) = parse_ssdp_location(&text)
                    && ssdp_location_matches_sender(&loc, src.ip())
                {
                    locations.insert(loc);
                }
            }
            Err(_) => continue,
        }
    }

    let mut devices = Vec::new();
    for loc in locations {
        if let Ok(dev) = fetch_upnp_device_description(&loc) {
            devices.push(dev);
        }
    }
    Ok(devices)
}

pub fn parse_ssdp_location(response: &str) -> Option<String> {
    for line in response.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("location")
        {
            let val = v.trim();
            if val.starts_with("http://") {
                return Some(val.to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedHttpUrl {
    host: String,
    port: u16,
    path: String,
}

/// Verifies that an SSDP `LOCATION` URL targets the exact non-loopback LAN IP that sent the
/// UDP announcement, preventing LAN peers from triggering SSRF against `127.0.0.1` or other hosts.
pub(crate) fn ssdp_location_matches_sender(location_url: &str, sender_ip: std::net::IpAddr) -> bool {
    if sender_ip.is_loopback() || sender_ip.is_unspecified() || sender_ip.is_multicast() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(location_url.trim()) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) => {
            !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && std::net::IpAddr::V4(ip) == sender_ip
        }
        Some(url::Host::Ipv6(ip)) => {
            !ip.is_loopback() && !ip.is_unspecified() && std::net::IpAddr::V6(ip) == sender_ip
        }
        _ => false,
    }
}

fn parse_http_url(raw: &str) -> Result<ParsedHttpUrl> {
    let trimmed = raw.trim();
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(anyhow!("Control character in UPnP URL"));
    }
    let parsed = url::Url::parse(trimmed).context("Parsing UPnP HTTP URL")?;
    if parsed.scheme() != "http" {
        return Err(anyhow!("Only http:// URLs are supported for UPnP"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("Empty host in UPnP URL"))?
        .to_string();
    let port = parsed.port_or_known_default().unwrap_or(80);
    let mut path = parsed.path().to_string();
    if path.is_empty() {
        path.push('/');
    }
    if let Some(q) = parsed.query() {
        path.push('?');
        path.push_str(q);
    }
    if host.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        || path.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
    {
        return Err(anyhow!("Invalid CRLF in UPnP URL"));
    }
    Ok(ParsedHttpUrl { host, port, path })
}

/// Resolves a UPnP `<controlURL>` relative to `base_url` while enforcing strict same-origin
/// (same host and port) so a malicious device XML cannot redirect SOAP POSTs to `127.0.0.1` or
/// another host.
fn resolve_relative_url(base_url: &str, rel: &str) -> Option<String> {
    let rel = rel.trim();
    if rel.is_empty() || rel.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return None;
    }
    let base = url::Url::parse(base_url.trim()).ok()?;
    let resolved = base.join(rel).ok()?;
    if resolved.scheme() != "http"
        || resolved.host_str() != base.host_str()
        || resolved.port_or_known_default() != base.port_or_known_default()
    {
        return None;
    }
    Some(resolved.to_string())
}

fn http_get_text(url: &str, timeout: Duration) -> Result<String> {
    const MAX_UPNP_XML_BYTES: u64 = 512 * 1024;
    let parsed = parse_http_url(url)?;
    let addr = format!("{}:{}", parsed.host, parsed.port);
    let mut stream = connect_tcp_with_timeout(&addr, timeout)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: TxPlayer/1.13 UPnP/1.0\r\nConnection: close\r\n\r\n",
        parsed.path, parsed.host, parsed.port
    );
    stream.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    let _ = stream.take(MAX_UPNP_XML_BYTES).read_to_end(&mut raw);
    let (hdr_bytes, body_bytes) = split_http_head_body_bytes(&raw);
    let headers = String::from_utf8_lossy(hdr_bytes);
    if headers.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        let decoded = decode_chunked_bytes(body_bytes);
        Ok(String::from_utf8_lossy(&decoded).into_owned())
    } else {
        Ok(String::from_utf8_lossy(body_bytes).into_owned())
    }
}

fn split_http_head_body_bytes(raw: &[u8]) -> (&[u8], &[u8]) {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        (&raw[..pos], &raw[pos + 4..])
    } else if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
        (&raw[..pos], &raw[pos + 2..])
    } else {
        (&[], raw)
    }
}

/// Byte-level HTTP/1.1 chunked transfer decoder (never slices UTF-8 strings on raw byte offsets).
pub(crate) fn decode_chunked_bytes(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < body.len() {
        let Some(rel) = body[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&body[pos..pos + rel]).unwrap_or("");
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(len) = usize::from_str_radix(hex, 16) else {
            break;
        };
        pos += rel + 2;
        if len == 0 {
            break;
        }
        let end = pos.saturating_add(len).min(body.len());
        out.extend_from_slice(&body[pos..end]);
        pos = end;
        if body.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    if out.is_empty() {
        body.to_vec()
    } else {
        out
    }
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start_idx = xml.find(&open)?;
    let after_open = &xml[start_idx + open.len()..];
    let gt = after_open.find('>')?;
    let content = &after_open[gt + 1..];
    let end_idx = content.find(&close)?;
    Some(xml_unescape(content[..end_idx].trim()))
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn parse_upnp_device_xml(location_url: &str, xml: &str) -> Result<LanDevice> {
    let friendly_name = extract_xml_tag(xml, "friendlyName")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "UPnP Media Renderer".into());
    let model_name = extract_xml_tag(xml, "modelName").filter(|s| !s.is_empty());
    let udn = extract_xml_tag(xml, "UDN");

    let mut av_transport_url = None;
    let mut rendering_control_url = None;

    let mut cursor = xml;
    while let Some(s_start) = cursor.find("<service>") {
        let rest = &cursor[s_start + 9..];
        let Some(s_end) = rest.find("</service>") else {
            break;
        };
        let block = &rest[..s_end];
        if let (Some(stype), Some(ctrl)) = (
            extract_xml_tag(block, "serviceType"),
            extract_xml_tag(block, "controlURL"),
        ) {
            if stype.contains("AVTransport") {
                av_transport_url = resolve_relative_url(location_url, &ctrl);
            } else if stype.contains("RenderingControl") {
                rendering_control_url = resolve_relative_url(location_url, &ctrl);
            }
        }
        cursor = &rest[s_end + 10..];
    }

    let control_url = av_transport_url
        .ok_or_else(|| anyhow!("UPnP device '{friendly_name}' has no AVTransport service"))?;
    let parsed = parse_http_url(location_url)?;
    let address = format!("{}:{}", parsed.host, parsed.port);
    let slug = udn
        .as_deref()
        .and_then(|u| u.strip_prefix("uuid:"))
        .unwrap_or(&address);

    Ok(LanDevice {
        id: format!("lan://dlna/{slug}"),
        name: friendly_name,
        protocol: LanProtocol::UpnpDlna,
        address,
        control_url: Some(control_url),
        rendering_url: rendering_control_url,
        model: model_name,
        max_sample_rate: 192_000,
        manual: false,
    })
}

pub fn fetch_upnp_device_description(location_url: &str) -> Result<LanDevice> {
    let xml = http_get_text(location_url, Duration::from_millis(1600))?;
    parse_upnp_device_xml(location_url, &xml)
}

fn upnp_soap_post(
    control_url: &str,
    service: &str,
    action: &str,
    inner_xml: &str,
) -> Result<String> {
    let parsed = parse_http_url(control_url)?;
    let addr = format!("{}:{}", parsed.host, parsed.port);
    let mut stream = connect_tcp_with_timeout(&addr, Duration::from_secs(3))
        .with_context(|| format!("Connecting to UPnP control endpoint {addr}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{service}\">{inner_xml}</u:{action}></s:Body></s:Envelope>"
    );
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nContent-Length: {}\r\nSOAPACTION: \"{}#{}\"\r\nConnection: close\r\n\r\n{}",
        parsed.path,
        parsed.host,
        parsed.port,
        body.len(),
        service,
        action,
        body
    );
    stream.write_all(req.as_bytes())?;
    let mut resp = Vec::new();
    let _ = stream.take(256 * 1024).read_to_end(&mut resp);
    let text = String::from_utf8_lossy(&resp).into_owned();
    let status = text.lines().next().unwrap_or("");
    if !status.contains("200") {
        return Err(anyhow!("UPnP {action} failed: {status}"));
    }
    Ok(text)
}

#[allow(clippy::too_many_arguments)]
fn upnp_set_av_transport_uri(
    control_url: &str,
    stream_url: &str,
    meta: &LanTrackMeta,
    cover_url: Option<&str>,
    mime: &str,
    seekable: bool,
    file_size: Option<u64>,
    sample_rate: u32,
    bits_per_sample: u16,
    channels: u16,
) -> Result<()> {
    let op_flag = if seekable { "01" } else { "00" };
    let size_attr = file_size
        .map(|s| format!(" size=\"{s}\""))
        .unwrap_or_default();
    let artist_tag = if meta.artist.is_empty() {
        String::new()
    } else {
        format!("<upnp:artist>{}</upnp:artist>", xml_escape(&meta.artist))
    };
    let album_tag = if meta.album.is_empty() {
        String::new()
    } else {
        format!("<upnp:album>{}</upnp:album>", xml_escape(&meta.album))
    };
    let art_tag = cover_url
        .map(|u| format!("<upnp:albumArtURI>{}</upnp:albumArtURI>", xml_escape(u)))
        .unwrap_or_default();

    let didl = format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
         <item id=\"0\" parentID=\"-1\" restricted=\"1\">\
         <dc:title>{}</dc:title>\
         {artist_tag}{album_tag}{art_tag}\
         <upnp:class>object.item.audioItem.musicTrack</upnp:class>\
         <res protocolInfo=\"http-get:*:{mime}:DLNA.ORG_OP={op_flag};DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000\" \
         sampleFrequency=\"{sample_rate}\" bitsPerSample=\"{bits_per_sample}\" nrAudioChannels=\"{channels}\"{size_attr}>{}</res>\
         </item></DIDL-Lite>",
        xml_escape(&meta.title),
        xml_escape(stream_url)
    );
    let inner = format!(
        "<InstanceID>0</InstanceID><CurrentURI>{}</CurrentURI><CurrentURIMetaData>{}</CurrentURIMetaData>",
        xml_escape(stream_url),
        xml_escape(&didl)
    );
    upnp_soap_post(
        control_url,
        "urn:schemas-upnp-org:service:AVTransport:1",
        "SetAVTransportURI",
        &inner,
    )?;
    Ok(())
}

fn upnp_seek_rel_time(control_url: &str, seconds: f64) -> Result<()> {
    let total_s = seconds.max(0.0).round() as u64;
    let h = total_s / 3600;
    let m = (total_s % 3600) / 60;
    let s = total_s % 60;
    let target = format!("{h:02}:{m:02}:{s:02}");
    let inner = format!("<InstanceID>0</InstanceID><Unit>REL_TIME</Unit><Target>{target}</Target>");
    let _ = upnp_soap_post(
        control_url,
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Seek",
        &inner,
    );
    Ok(())
}

fn upnp_set_volume(rendering_url: &str, volume_0_to_100: u8) -> Result<()> {
    let vol = volume_0_to_100.min(100);
    let inner = format!(
        "<InstanceID>0</InstanceID><Channel>Master</Channel><DesiredVolume>{vol}</DesiredVolume>"
    );
    let _ = upnp_soap_post(
        rendering_url,
        "urn:schemas-upnp-org:service:RenderingControl:1",
        "SetVolume",
        &inner,
    );
    Ok(())
}

fn upnp_play(control_url: &str) -> Result<()> {
    upnp_soap_post(
        control_url,
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Play",
        "<InstanceID>0</InstanceID><Speed>1</Speed>",
    )?;
    Ok(())
}

fn upnp_pause(control_url: &str) -> Result<()> {
    let _ = upnp_soap_post(
        control_url,
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Pause",
        "<InstanceID>0</InstanceID>",
    );
    Ok(())
}

fn upnp_stop(control_url: &str) -> Result<()> {
    let _ = upnp_soap_post(
        control_url,
        "urn:schemas-upnp-org:service:AVTransport:1",
        "Stop",
        "<InstanceID>0</InstanceID>",
    );
    Ok(())
}

// ============================================================================
// TxLink Native LAN Bridge (Discovery, Wire Framing, Sender & Receiver)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TxLinkAnnounce {
    name: String,
    port: u16,
    output_device: String,
    max_sample_rate: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxLinkStreamHeader {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_fmt: u8, // 1 = f32 LE
    pub flags: u8,      // bit 0 = exclusive_mode, bit 1 = bit_perfect
}

impl TxLinkStreamHeader {
    pub fn encode(self) -> [u8; 14] {
        let mut buf = [0u8; 14];
        buf[0..4].copy_from_slice(TXLINK_MAGIC);
        buf[4] = TXLINK_VERSION;
        buf[5] = PKT_CONFIG;
        buf[6..10].copy_from_slice(&self.sample_rate.to_le_bytes());
        buf[10..12].copy_from_slice(&self.channels.to_le_bytes());
        buf[12] = self.sample_fmt;
        buf[13] = self.flags;
        buf
    }

    pub fn decode(buf: &[u8; 14]) -> Result<Self> {
        if &buf[0..4] != TXLINK_MAGIC || buf[4] != TXLINK_VERSION || buf[5] != PKT_CONFIG {
            return Err(anyhow!("Invalid TxLink stream header"));
        }
        let sample_rate = u32::from_le_bytes([buf[6], buf[7], buf[8], buf[9]]);
        let channels = u16::from_le_bytes([buf[10], buf[11]]);
        Ok(Self {
            sample_rate: sample_rate.clamp(8_000, 384_000),
            channels: channels.clamp(1, 8),
            sample_fmt: buf[12],
            flags: buf[13],
        })
    }

    pub fn exclusive(self) -> bool {
        (self.flags & 1) != 0
    }
}

fn sanitize_lan_label(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn discover_txlink_receivers(timeout: Duration) -> Result<Vec<LanDevice>> {
    let sock = UdpSocket::bind("0.0.0.0:0").context("Binding TxLink discovery socket")?;
    let _ = sock.set_broadcast(true);
    sock.set_read_timeout(Some(Duration::from_millis(160)))?;

    let _ = sock.send_to(TXLINK_DISCOVER_PROBE, ("255.255.255.255", TXLINK_DISCOVERY_PORT));
    let _ = sock.send_to(
        TXLINK_DISCOVER_PROBE,
        (TXLINK_MULTICAST_ADDR, TXLINK_DISCOVERY_PORT),
    );
    let _ = sock.send_to(TXLINK_DISCOVER_PROBE, ("127.0.0.1", TXLINK_DISCOVERY_PORT));

    let deadline = Instant::now() + timeout;
    let mut devices = Vec::new();
    let mut seen = HashSet::new();
    let mut buf = [0u8; 1024];

    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                if let Ok(info) = serde_json::from_slice::<TxLinkAnnounce>(&buf[..n]) {
                    if info.port == 0 {
                        continue;
                    }
                    let ip = src.ip();
                    let address = format!("{ip}:{}", info.port);
                    let id = format!("lan://txlink/{address}");
                    if seen.insert(id.clone()) {
                        devices.push(LanDevice {
                            id,
                            name: sanitize_lan_label(&info.name, "TxLink Receiver"),
                            protocol: LanProtocol::TxLink,
                            address,
                            control_url: None,
                            rendering_url: None,
                            model: Some(sanitize_lan_label(&info.output_device, "System Default")),
                            max_sample_rate: info.max_sample_rate.clamp(44_100, 384_000),
                            manual: false,
                        });
                    }
                }
            }
            Err(_) => continue,
        }
    }

    Ok(devices)
}

fn write_txlink_audio_packet(stream: &mut TcpStream, seq: u64, samples: &[f32]) -> Result<()> {
    let payload_len = (samples.len() * 4) as u32;
    let mut hdr = [0u8; 13];
    hdr[0] = PKT_AUDIO;
    hdr[1..9].copy_from_slice(&seq.to_le_bytes());
    hdr[9..13].copy_from_slice(&payload_len.to_le_bytes());
    stream.write_all(&hdr)?;

    let mut bytes = Vec::with_capacity(payload_len as usize);
    for &s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    stream.write_all(&bytes)?;
    Ok(())
}

fn write_txlink_control_packet(stream: &mut TcpStream, code: u8) -> Result<()> {
    stream.write_all(&[PKT_CONTROL, code])?;
    let _ = stream.flush();
    Ok(())
}

/// Live telemetry for the built-in TxLink Receiver (for Settings UI & headless mode).
#[derive(Debug, Clone, Default)]
pub struct TxLinkReceiverStatus {
    pub running: bool,
    pub lan_address: Option<String>,
    pub connected_peer: Option<String>,
    pub active_format: Option<String>,
    pub last_error: Option<String>,
}

/// Built-in TxLink LAN Audio Receiver server.
/// Turns any PC, Mac, or Raspberry Pi plugged into speakers (e.g. Klipsch R-41PM via USB-B/Optical)
/// into a discoverable bit-exact Hi-Res LAN speaker endpoint!
pub struct TxLinkReceiverServer {
    running: Arc<AtomicBool>,
    status: Arc<Mutex<TxLinkReceiverStatus>>,
    udp_join: Option<JoinHandle<()>>,
    tcp_join: Option<JoinHandle<()>>,
}

impl TxLinkReceiverServer {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            status: Arc::new(Mutex::new(TxLinkReceiverStatus::default())),
            udp_join: None,
            tcp_join: None,
        }
    }

    #[allow(dead_code)]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> TxLinkReceiverStatus {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(j) = self.udp_join.take() {
            let _ = j.join();
        }
        if let Some(j) = self.tcp_join.take() {
            let _ = j.join();
        }
        if let Ok(mut st) = self.status.lock() {
            st.running = false;
            st.connected_peer = None;
            st.active_format = None;
        }
    }

    pub fn start(
        &mut self,
        receiver_name: String,
        port: u16,
        local_device: Option<String>,
        exclusive_default: bool,
    ) {
        self.stop();
        let port = port.clamp(1024, 65535);
        let listener = match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => l,
            Err(e) => {
                if let Ok(mut st) = self.status.lock() {
                    st.running = false;
                    st.last_error = Some(format!("TxLink port {port} unavailable: {e}"));
                }
                return;
            }
        };
        let _ = listener.set_nonblocking(true);

        let lan_ip = effective_lan_ip();
        let lan_addr = format!("{lan_ip}:{port}");
        let flag = Arc::new(AtomicBool::new(true));
        self.running = Arc::clone(&flag);

        if let Ok(mut st) = self.status.lock() {
            st.running = true;
            st.lan_address = Some(lan_addr);
            st.connected_peer = None;
            st.active_format = None;
            st.last_error = None;
        }

        // 1) UDP Discovery Responder thread (port 7879)
        let udp_flag = Arc::clone(&flag);
        let ann_name = if receiver_name.trim().is_empty() {
            "TxPlayer Receiver".to_string()
        } else {
            receiver_name.trim().to_string()
        };
        let ann_dev = local_device
            .clone()
            .or_else(crate::audio::default_output_device_name)
            .unwrap_or_else(|| "System Default".into());
        self.udp_join = thread::Builder::new()
            .name("txlink-udp-announce".into())
            .spawn(move || {
                if let Ok(udp) = UdpSocket::bind(("0.0.0.0", TXLINK_DISCOVERY_PORT)) {
                    let _ = udp.join_multicast_v4(&TXLINK_MULTICAST_ADDR, &Ipv4Addr::UNSPECIFIED);
                    let _ = udp.set_read_timeout(Some(Duration::from_millis(250)));
                    let mut buf = [0u8; 256];
                    let mut last_reply: Option<Instant> = None;
                    while udp_flag.load(Ordering::Relaxed) {
                        if let Ok((n, src)) = udp.recv_from(&mut buf)
                            && &buf[..n] == TXLINK_DISCOVER_PROBE
                        {
                            let now = Instant::now();
                            if last_reply
                                .is_some_and(|prev| now.duration_since(prev) < Duration::from_millis(200))
                            {
                                continue;
                            }
                            last_reply = Some(now);
                            let payload = TxLinkAnnounce {
                                name: ann_name.clone(),
                                port,
                                output_device: ann_dev.clone(),
                                max_sample_rate: 384_000,
                            };
                            if let Ok(json) = serde_json::to_vec(&payload) {
                                let _ = udp.send_to(&json, src);
                            }
                        }
                    }
                }
            })
            .ok();

        // 2) TCP Audio Stream Acceptor thread
        let tcp_flag = Arc::clone(&flag);
        let status_arc = Arc::clone(&self.status);
        self.tcp_join = thread::Builder::new()
            .name("txlink-receiver".into())
            .spawn(move || {
                while tcp_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            let _ = stream.set_nodelay(true);
                            handle_txlink_receiver_session(
                                stream,
                                peer,
                                &tcp_flag,
                                local_device.as_deref(),
                                exclusive_default,
                                &status_arc,
                            );
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(25));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(80));
                        }
                    }
                }
            })
            .ok();
    }
}

impl Drop for TxLinkReceiverServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_txlink_receiver_session(
    mut stream: TcpStream,
    peer: SocketAddr,
    running: &Arc<AtomicBool>,
    preferred_local_device: Option<&str>,
    exclusive_default: bool,
    status: &Arc<Mutex<TxLinkReceiverStatus>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut hdr_buf = [0u8; 14];
    if stream.read_exact(&mut hdr_buf).is_err() {
        return;
    }
    let Ok(cfg) = TxLinkStreamHeader::decode(&hdr_buf) else {
        return;
    };
    if cfg.sample_fmt != 1 {
        return;
    }

    // Never allow a remote unauthenticated client header bit to escalate exclusive hardware lock
    // beyond the local receiver's `exclusive_default` policy.
    let Ok((cpal_stream, mut prod, flush_gen, active_rate, dev_name, _guard)) =
        open_receiver_cpal_stream(
            preferred_local_device,
            cfg.sample_rate,
            cfg.channels,
            exclusive_default && cfg.exclusive(),
        )
    else {
        if let Ok(mut st) = status.lock() {
            st.last_error = Some("Receiver could not open local audio output device".into());
        }
        return;
    };

    if let Ok(mut st) = status.lock() {
        st.connected_peer = Some(peer.ip().to_string());
        st.active_format = Some(format!(
            "32-bit float · {:.1} kHz · {}ch → {}",
            active_rate as f64 / 1000.0,
            cfg.channels,
            dev_name
        ));
        st.last_error = None;
    }

    let mut started = false;
    let mut paused = false;
    let mut last_activity = Instant::now();
    let prebuffer_samples = ((active_rate as usize) * (cfg.channels as usize) * 80) / 1000;
    let mut payload_buf = Vec::<u8>::with_capacity(16_384);
    let mut samples_buf = Vec::<f32>::with_capacity(4096);

    while running.load(Ordering::Relaxed) {
        let mut ptype = [0u8; 1];
        match stream.read_exact(&mut ptype) {
            Ok(()) => {
                last_activity = Instant::now();
            }
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                // Drop idle sessions (30s active, 5min paused) so a stalled client cannot permanently
                // lock the receiver and its audio device.
                let idle_limit = if paused {
                    Duration::from_secs(300)
                } else {
                    Duration::from_secs(30)
                };
                if last_activity.elapsed() > idle_limit {
                    break;
                }
                continue;
            }
            Err(_) => break,
        }

        match ptype[0] {
            PKT_AUDIO => {
                let mut meta = [0u8; 12];
                if stream.read_exact(&mut meta).is_err() {
                    break;
                }
                let payload_len = u32::from_le_bytes([meta[8], meta[9], meta[10], meta[11]]) as usize;
                if payload_len == 0 || payload_len > 4 * 1024 * 1024 || !payload_len.is_multiple_of(4) {
                    break;
                }
                payload_buf.resize(payload_len, 0);
                if stream.read_exact(&mut payload_buf).is_err() {
                    break;
                }
                samples_buf.clear();
                for chunk in payload_buf.as_chunks::<4>().0 {
                    let s = f32::from_le_bytes(*chunk);
                    samples_buf.push(if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 });
                }

                let mut offset = 0;
                while offset < samples_buf.len() && running.load(Ordering::Relaxed) {
                    let pushed = prod.push_slice(&samples_buf[offset..]);
                    offset += pushed;
                    if !started && prod.occupied_len() >= prebuffer_samples {
                        let _ = cpal_stream.play();
                        started = true;
                        paused = false;
                    }
                    if pushed == 0 {
                        thread::sleep(Duration::from_millis(2));
                    }
                }
                if !started && prod.occupied_len() >= prebuffer_samples {
                    let _ = cpal_stream.play();
                    started = true;
                    paused = false;
                }
            }
            PKT_CONTROL => {
                let mut code = [0u8; 1];
                if stream.read_exact(&mut code).is_err() {
                    break;
                }
                match code[0] {
                    CTRL_PAUSE => {
                        let _ = cpal_stream.pause();
                        started = false;
                        paused = true;
                    }
                    CTRL_RESUME => {
                        paused = false;
                        let _ = cpal_stream.play();
                        started = true;
                    }
                    CTRL_FLUSH => {
                        flush_gen.fetch_add(1, Ordering::Release);
                    }
                    CTRL_STOP => break,
                    _ => {}
                }
            }
            _ => break,
        }
    }

    let _ = cpal_stream.pause();
    if let Ok(mut st) = status.lock() {
        st.connected_peer = None;
        st.active_format = None;
    }
}

type ReceiverStreamBundle = (
    Stream,
    HeapProd<f32>,
    Arc<AtomicU64>,
    u32,
    String,
    ExclusiveDeviceGuard,
);

fn open_receiver_cpal_stream(
    preferred: Option<&str>,
    target_rate: u32,
    channels: u16,
    exclusive: bool,
) -> Result<ReceiverStreamBundle> {
    let host = cpal::default_host();
    let device = if let Some(wanted) = preferred {
        host.output_devices()
            .ok()
            .and_then(|mut it| it.find(|d| d.to_string() == wanted))
            .or_else(|| host.default_output_device())
    } else {
        host.default_output_device()
    }
    .context("No local output device available for TxLink Receiver")?;

    let dev_name = device.to_string();
    let default_cfg = device.default_output_config()?;
    let ranges: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_output_configs()
        .map(|it| it.filter(|r| r.channels() >= 1).collect())
        .unwrap_or_default();
    let bounds: Vec<(u32, u32)> = ranges
        .iter()
        .map(|r| (r.min_sample_rate(), r.max_sample_rate()))
        .collect();
    let chosen_rate =
        choose_target_sample_rate(target_rate, &bounds, OversamplingMode::Native).unwrap_or(default_cfg.sample_rate());
    let guard = ExclusiveDeviceGuard::acquire(&dev_name, chosen_rate, exclusive, true);

    let best = ranges
        .into_iter()
        .filter(|r| chosen_rate >= r.min_sample_rate() && chosen_rate <= r.max_sample_rate())
        .min_by_key(|r| {
            let ch_diff = (r.channels() as u32).abs_diff(channels as u32);
            let fmt_rank = match r.sample_format() {
                SampleFormat::F32 => 0,
                SampleFormat::I32 => 1,
                SampleFormat::I16 => 2,
                _ => 3,
            };
            (ch_diff, fmt_rank)
        })
        .map(|r| r.with_sample_rate(chosen_rate))
        .unwrap_or(default_cfg);

    let out_ch = best.channels() as usize;
    let in_ch = channels.max(1) as usize;
    let out_rate = best.sample_rate();
    let cfg = StreamConfig {
        channels: best.channels(),
        sample_rate: out_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let rb_len = (out_rate as usize) * in_ch * 2;
    let (prod, mut cons) = HeapRb::<f32>::new(rb_len).split();
    let flush_gen = Arc::new(AtomicU64::new(0));
    let cb_flush = Arc::clone(&flush_gen);
    let mut seen_gen = 0u64;

    macro_rules! build_rx_stream {
        ($sample_ty:ty, $conv:expr) => {
            device.build_output_stream(
                cfg,
                move |data: &mut [$sample_ty], _| {
                    let g = cb_flush.load(Ordering::Acquire);
                    if g != seen_gen {
                        cons.clear();
                        seen_gen = g;
                    }
                    for frame in data.chunks_mut(out_ch) {
                        if cons.occupied_len() >= in_ch {
                            let mut l = 0.0_f32;
                            let mut r = 0.0_f32;
                            for ci in 0..in_ch {
                                let s = cons.try_pop().unwrap_or(0.0);
                                if ci == 0 {
                                    l = s;
                                } else if ci == 1 {
                                    r = s;
                                }
                            }
                            if in_ch == 1 {
                                r = l;
                            }
                            for (ci, slot) in frame.iter_mut().enumerate() {
                                let v = if ci == 0 { l } else if ci == 1 { r } else { 0.0 };
                                *slot = ($conv)(v);
                            }
                        } else {
                            for slot in frame.iter_mut() {
                                *slot = ($conv)(0.0);
                            }
                        }
                    }
                },
                |_| {},
                None,
            )?
        };
    }

    let stream = match best.sample_format() {
        SampleFormat::F32 => build_rx_stream!(f32, |v: f32| v.clamp(-1.0, 1.0)),
        SampleFormat::I32 => {
            build_rx_stream!(i32, |v: f32| (v.clamp(-1.0, 1.0) * i32::MAX as f32) as i32)
        }
        SampleFormat::I16 => {
            build_rx_stream!(i16, |v: f32| (v.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        }
        _ => build_rx_stream!(f32, |v: f32| v.clamp(-1.0, 1.0)),
    };

    Ok((stream, prod, flush_gen, out_rate, dev_name, guard))
}

/// Runs TxPlayer in headless LAN Speaker Receiver mode (`txplayer --receiver ...`).
/// Ideal for a Raspberry Pi or spare PC connected to Klipsch R-41PM via USB-B or Optical!
pub fn run_headless_receiver(
    name: String,
    port: u16,
    device: Option<String>,
    exclusive: bool,
) -> Result<()> {
    let mut server = TxLinkReceiverServer::new();
    server.start(name.clone(), port, device.clone(), exclusive);
    let st = server.status();
    if let Some(err) = st.last_error {
        return Err(anyhow!(err));
    }
    println!(
        "TxPlayer TxLink Receiver '{}' listening on {} (output: {})",
        name,
        st.lan_address.as_deref().unwrap_or("0.0.0.0"),
        device
            .or_else(crate::audio::default_output_device_name)
            .unwrap_or_else(|| "System Default".into())
    );
    println!("Press Ctrl+C to stop.");
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

// ============================================================================
// Unified Paced LAN Output Stream (Drop-in companion to cpal::Stream)
// ============================================================================

const CMD_NONE: u8 = 0;
const CMD_PLAY: u8 = 1;
const CMD_PAUSE: u8 = 2;

pub struct LanOutputStream {
    playing: Arc<AtomicBool>,
    pending_cmd: Arc<AtomicU8>,
    stop_flag: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl LanOutputStream {
    pub fn play(&self) -> Result<()> {
        self.playing.store(true, Ordering::Release);
        self.pending_cmd.store(CMD_PLAY, Ordering::Release);
        Ok(())
    }

    pub fn pause(&self) -> Result<()> {
        self.playing.store(false, Ordering::Release);
        self.pending_cmd.store(CMD_PAUSE, Ordering::Release);
        Ok(())
    }
}

impl Drop for LanOutputStream {
    fn drop(&mut self) {
        self.playing.store(false, Ordering::Release);
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

/// Opens a paced real-time LAN output sink (UPnP/DLNA, Chromecast, AirPlay RAOP, TxLink,
/// Multi-Room TxLink Sync, or Web Audio Sink) wired identically to TxPlayer's 64-bit DSP chain and `VisualTap`.
/// Returns `(stream, producer, output_rate, channels, format_label, is_file_passthrough)`.
#[allow(clippy::too_many_arguments)]
pub fn open_lan_output_stream(
    device: &LanDevice,
    source_rate: u32,
    oversampling: OversamplingMode,
    exclusive_mode: bool,
    passthrough_candidate: Option<PassthroughFileSpec>,
    volume: &Arc<AtomicU32>,
    rg_gain: &Arc<AtomicU32>,
    linear_volume: &Arc<AtomicBool>,
    bit_perfect: &Arc<AtomicBool>,
    direct_volume_lock: &Arc<AtomicBool>,
    visual_tap: &Arc<VisualTap>,
    dsp_params: &Arc<SharedDspParams>,
    played_frames: &Arc<AtomicU64>,
    seek_generation: &Arc<AtomicU64>,
    seek_target_secs: &Arc<AtomicU64>,
    events: &Sender<AudioEvent>,
) -> Result<(LanOutputStream, HeapProd<f32>, u32, usize, String, bool)> {
    let runtime_cfg = get_lan_runtime_config();
    let max_rate = device.max_sample_rate.clamp(44_100, 384_000);
    let bounds = [(44_100_u32, max_rate)];
    let target_rate = match device.protocol {
        LanProtocol::WebSink => {
            if source_rate.is_multiple_of(44_100) {
                44_100
            } else {
                48_000
            }
        }
        LanProtocol::AirPlay => crate::lan_airplay::RAOP_SAMPLE_RATE,
        _ => choose_target_sample_rate(source_rate, &bounds, oversampling)
            .unwrap_or_else(|| source_rate.clamp(44_100, max_rate)),
    };
    let channels: usize = 2;

    let use_passthrough = runtime_cfg.bit_perfect_passthrough
        && bit_perfect.load(Ordering::Relaxed)
        && matches!(device.protocol, LanProtocol::UpnpDlna | LanProtocol::Chromecast)
        && passthrough_candidate.is_some();
    let passthrough_spec = if use_passthrough {
        passthrough_candidate
    } else {
        None
    };

    let (bits_per_sample, format_label) = match device.protocol {
        LanProtocol::TxLink => (32u16, "TxLink LAN 32-bit float PCM".to_string()),
        LanProtocol::TxLinkGroup => (32u16, "Multi-Room TxLink 32-bit float PCM".to_string()),
        LanProtocol::UpnpDlna => {
            if let Some(ref pt) = passthrough_spec {
                (24u16, format!("UPnP/DLNA Bit-Perfect Pass-Through ({})", pt.codec_label))
            } else {
                let bits = if target_rate > 48_000 { 24u16 } else { 16u16 };
                (bits, format!("UPnP/DLNA {bits}-bit WAV"))
            }
        }
        LanProtocol::WebSink => (16u16, "LAN Web Sink 16-bit WAV".to_string()),
        LanProtocol::Chromecast => {
            if let Some(ref pt) = passthrough_spec {
                (24u16, format!("Chromecast Bit-Perfect Pass-Through ({})", pt.codec_label))
            } else {
                let bits = if target_rate > 48_000 { 24u16 } else { 16u16 };
                (bits, format!("Chromecast {bits}-bit WAV"))
            }
        }
        LanProtocol::AirPlay => (16u16, "AirPlay RAOP 16-bit ALAC".to_string()),
    };

    let hw_vol_active = runtime_cfg.hardware_volume
        && match device.protocol {
            LanProtocol::UpnpDlna => device.rendering_url.is_some(),
            LanProtocol::Chromecast => true,
            _ => false,
        };

    struct MultiRoomPeer {
        name: String,
        tcp: TcpStream,
        seq: u64,
        delay_line: VecDeque<f32>,
        delay_samples: usize,
        alive: bool,
    }

    // Establish initial transport connection synchronously so errors surface cleanly in UI!
    enum LanBackend {
        TxLink {
            tcp: TcpStream,
            seq: u64,
        },
        TxLinkMulti {
            peers: Vec<MultiRoomPeer>,
            scratch: Vec<f32>,
        },
        UpnpDlna {
            control_url: String,
            rendering_url: Option<String>,
            hub: Arc<LiveAudioHub>,
            http: DlnaHttpServer,
            bits: u16,
            passthrough: Option<PassthroughFileSpec>,
            started_remote: bool,
        },
        WebSink {
            hub: Arc<LiveAudioHub>,
        },
        Chromecast {
            client: Box<crate::lan_cast::CastClient>,
            hub: Arc<LiveAudioHub>,
            http: DlnaHttpServer,
            bits: u16,
            passthrough: Option<PassthroughFileSpec>,
            loaded: bool,
        },
        AirPlay {
            client: Box<crate::lan_airplay::AirPlayRaopClient>,
        },
    }

    let initial_meta = LiveMetaHub::global().snapshot();

    let backend = match device.protocol {
        LanProtocol::TxLink => {
            let mut tcp = connect_tcp_with_timeout(&device.address, Duration::from_secs(3))
                .with_context(|| format!("Connecting to TxLink receiver at {}", device.address))?;
            let _ = tcp.set_nodelay(true);
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(3)));
            let flags = (if exclusive_mode { 1 } else { 0 })
                | (if bit_perfect.load(Ordering::Relaxed) { 2 } else { 0 });
            let hdr = TxLinkStreamHeader {
                sample_rate: target_rate,
                channels: channels as u16,
                sample_fmt: 1,
                flags,
            };
            tcp.write_all(&hdr.encode())
                .context("Sending TxLink stream header")?;
            LanBackend::TxLink { tcp, seq: 0 }
        }
        LanProtocol::TxLinkGroup => {
            let enabled: Vec<MultiRoomMember> = runtime_cfg
                .multiroom_members
                .into_iter()
                .filter(|m| m.enabled)
                .collect();
            if enabled.is_empty() {
                return Err(anyhow!(
                    "Multi-Room TxLink Group has no enabled rooms — configure rooms in Settings → Plugins"
                ));
            }
            let flags = (if exclusive_mode { 1 } else { 0 })
                | (if bit_perfect.load(Ordering::Relaxed) { 2 } else { 0 });
            let hdr = TxLinkStreamHeader {
                sample_rate: target_rate,
                channels: channels as u16,
                sample_fmt: 1,
                flags,
            };
            let hdr_bytes = hdr.encode();
            let mut peers = Vec::new();
            let mut last_err = None;
            for member in enabled {
                match connect_tcp_with_timeout(&member.address, Duration::from_secs(3)) {
                    Ok(mut tcp) => {
                        let _ = tcp.set_nodelay(true);
                        let _ = tcp.set_write_timeout(Some(Duration::from_secs(3)));
                        if let Err(e) = tcp.write_all(&hdr_bytes) {
                            last_err = Some(format!("{}: {e}", member.name));
                            continue;
                        }
                        let delay_frames = ((member.delay_ms.min(500) as usize)
                            * (target_rate as usize))
                            / 1000;
                        let delay_samples = delay_frames * channels;
                        let mut delay_line = VecDeque::with_capacity(delay_samples + 4096);
                        delay_line.resize(delay_samples, 0.0_f32);
                        peers.push(MultiRoomPeer {
                            name: member.name,
                            tcp,
                            seq: 0,
                            delay_line,
                            delay_samples,
                            alive: true,
                        });
                    }
                    Err(e) => {
                        last_err = Some(format!("{} ({}): {e}", member.name, member.address));
                    }
                }
            }
            if peers.is_empty() {
                return Err(anyhow!(
                    "No Multi-Room TxLink peers connected ({})",
                    last_err.unwrap_or_else(|| "unreachable".into())
                ));
            }
            LanBackend::TxLinkMulti {
                peers,
                scratch: Vec::with_capacity(4096),
            }
        }
        LanProtocol::UpnpDlna => {
            let control_url = device
                .control_url
                .clone()
                .ok_or_else(|| anyhow!("UPnP device '{}' missing AVTransport URL", device.name))?;
            let hub = Arc::new(LiveAudioHub::new());
            let stream_gen = hub.configure(target_rate, channels as u16, bits_per_sample);
            let http = DlnaHttpServer::start(Arc::clone(&hub), passthrough_spec.clone())?;
            let cover_url = initial_meta
                .cover_jpeg
                .as_ref()
                .map(|_| http.cover_url(initial_meta.generation));
            if let Some(ref pt) = passthrough_spec {
                let url = http.file_url(stream_gen, pt.ext);
                upnp_set_av_transport_uri(
                    &control_url,
                    &url,
                    &initial_meta,
                    cover_url.as_deref(),
                    pt.mime,
                    true,
                    Some(pt.file_size),
                    target_rate,
                    bits_per_sample,
                    channels as u16,
                )?;
            } else {
                let url = http.stream_url(stream_gen);
                upnp_set_av_transport_uri(
                    &control_url,
                    &url,
                    &initial_meta,
                    cover_url.as_deref(),
                    "audio/wav",
                    false,
                    None,
                    target_rate,
                    bits_per_sample,
                    channels as u16,
                )?;
            }
            LanBackend::UpnpDlna {
                control_url,
                rendering_url: device.rendering_url.clone(),
                hub,
                http,
                bits: bits_per_sample,
                passthrough: passthrough_spec,
                started_remote: false,
            }
        }
        LanProtocol::WebSink => {
            let hub = LiveAudioHub::web_sink();
            hub.configure(target_rate, channels as u16, 16);
            LanBackend::WebSink { hub }
        }
        LanProtocol::Chromecast => {
            let client = crate::lan_cast::CastClient::connect(&device.address)?;
            let hub = Arc::new(LiveAudioHub::new());
            let _ = hub.configure(target_rate, channels as u16, bits_per_sample);
            let http = DlnaHttpServer::start(Arc::clone(&hub), passthrough_spec.clone())?;
            LanBackend::Chromecast {
                client: Box::new(client),
                hub,
                http,
                bits: bits_per_sample,
                passthrough: passthrough_spec,
                loaded: false,
            }
        }
        LanProtocol::AirPlay => {
            let mut client = crate::lan_airplay::AirPlayRaopClient::connect(
                &device.address,
                device.control_url.as_deref(),
            )?;
            if !initial_meta.title.is_empty() {
                client.send_metadata(&initial_meta.title, &initial_meta.artist, &initial_meta.album);
            }
            if let Some(ref jpg) = initial_meta.cover_jpeg {
                client.send_artwork_jpeg(jpg);
            }
            LanBackend::AirPlay {
                client: Box::new(client),
            }
        }
    };

    let rb_samples = (target_rate as usize) * channels * 3;
    let (producer, mut consumer): (HeapProd<f32>, HeapCons<f32>) = HeapRb::<f32>::new(rb_samples).split();

    let playing = Arc::new(AtomicBool::new(false));
    let pending_cmd = Arc::new(AtomicU8::new(CMD_NONE));
    let stop_flag = Arc::new(AtomicBool::new(false));

    let t_playing = Arc::clone(&playing);
    let t_cmd = Arc::clone(&pending_cmd);
    let t_stop = Arc::clone(&stop_flag);
    let volume = Arc::clone(volume);
    let rg_gain = Arc::clone(rg_gain);
    let linear_volume = Arc::clone(linear_volume);
    let bit_perfect = Arc::clone(bit_perfect);
    let direct_volume_lock = Arc::clone(direct_volume_lock);
    let visual_tap = Arc::clone(visual_tap);
    let dsp_params = Arc::clone(dsp_params);
    let played_frames = Arc::clone(played_frames);
    let seek_generation = Arc::clone(seek_generation);
    let seek_target_secs = Arc::clone(seek_target_secs);
    let events = events.clone();

    let join = thread::Builder::new()
        .name("txplayer-lan-out".into())
        .spawn(move || {
            let mut backend = backend;
            let mut dsp = RealtimeDsp::new(target_rate, &dsp_params);
            let mut seen_gen = seek_generation.load(Ordering::Acquire);
            let mut seen_meta_gen = initial_meta.generation;
            let mut write_cursor = visual_tap.write_pos.load(Ordering::Relaxed);
            let mut smoothed_gain = if direct_volume_lock.load(Ordering::Relaxed) || hw_vol_active {
                1.0
            } else {
                volume_to_gain(
                    f32::from_bits(volume.load(Ordering::Relaxed)),
                    linear_volume.load(Ordering::Relaxed),
                )
            };
            let gain_alpha = (1.0 - (-1.0_f32 / (target_rate.max(8_000) as f32 * 0.0045)).exp())
                .clamp(0.0005, 0.05);

            let mut last_hw_vol: Option<f32> = None;
            let mut last_hw_vol_sent = Instant::now() - Duration::from_secs(1);

            // ~10 ms pacing block
            let block_frames = ((target_rate as usize) / 100).max(128);
            let mut out_f32 = vec![0.0_f32; block_frames * channels];
            let mut pcm_bytes = Vec::<u8>::with_capacity(block_frames * channels * 3);
            let mut clock_origin = Instant::now();
            let mut paced_frames: u64 = 0;

            while !t_stop.load(Ordering::Acquire) {
                if let LanBackend::Chromecast { ref mut client, .. } = backend {
                    client.tick_heartbeat();
                }

                // Hardware Volume Sync (UPnP RenderingControl / Chromecast SET_VOLUME)
                if hw_vol_active
                    && !direct_volume_lock.load(Ordering::Relaxed)
                    && last_hw_vol_sent.elapsed() >= Duration::from_millis(120)
                {
                    let cur_v = f32::from_bits(volume.load(Ordering::Relaxed)).clamp(0.0, 1.0);
                    let changed = last_hw_vol.is_none_or(|prev| (prev - cur_v).abs() >= 0.01);
                    if changed {
                        last_hw_vol = Some(cur_v);
                        last_hw_vol_sent = Instant::now();
                        match &mut backend {
                            LanBackend::UpnpDlna {
                                rendering_url: Some(rurl),
                                ..
                            } => {
                                let pct = (cur_v * 100.0).round().clamp(0.0, 100.0) as u8;
                                let _ = upnp_set_volume(rurl, pct);
                            }
                            LanBackend::Chromecast { client, .. } => {
                                let _ = client.set_volume(cur_v);
                            }
                            _ => {}
                        }
                    }
                }

                // Live Track Metadata & Artwork push on gapless transitions!
                let cur_meta_gen = LiveMetaHub::global().generation();
                if cur_meta_gen != seen_meta_gen {
                    seen_meta_gen = cur_meta_gen;
                    let meta = LiveMetaHub::global().snapshot();
                    if let LanBackend::AirPlay { client } = &mut backend {
                        if !meta.title.is_empty() {
                            client.send_metadata(&meta.title, &meta.artist, &meta.album);
                        }
                        if let Some(ref jpg) = meta.cover_jpeg {
                            client.send_artwork_jpeg(jpg);
                        }
                    }
                }

                // Handle play / pause transitions on the network backend
                match t_cmd.swap(CMD_NONE, Ordering::AcqRel) {
                    CMD_PLAY => {
                        clock_origin = Instant::now();
                        paced_frames = 0;
                        match &mut backend {
                            LanBackend::TxLink { tcp, .. } => {
                                let _ = write_txlink_control_packet(tcp, CTRL_RESUME);
                            }
                            LanBackend::TxLinkMulti { peers, .. } => {
                                for p in peers.iter_mut().filter(|p| p.alive) {
                                    if write_txlink_control_packet(&mut p.tcp, CTRL_RESUME).is_err() {
                                        p.alive = false;
                                    }
                                }
                            }
                            LanBackend::UpnpDlna {
                                control_url,
                                passthrough,
                                started_remote,
                                ..
                            } => {
                                if let Err(e) = upnp_play(control_url) {
                                    let _ = events.send(AudioEvent::Error(format!(
                                        "DLNA Play failed: {e}"
                                    )));
                                } else {
                                    if !*started_remote
                                        && let Some(pt) = passthrough
                                        && pt.start_secs > 0.5
                                    {
                                        let _ = upnp_seek_rel_time(control_url, pt.start_secs);
                                    }
                                    *started_remote = true;
                                }
                            }
                            LanBackend::WebSink { .. } => {}
                            LanBackend::Chromecast {
                                client,
                                hub,
                                http,
                                passthrough,
                                loaded,
                                ..
                            } => {
                                if !*loaded {
                                    let meta = LiveMetaHub::global().snapshot();
                                    let cover_url = meta
                                        .cover_jpeg
                                        .as_ref()
                                        .map(|_| http.cover_url(meta.generation));
                                    let g = hub.format().generation;
                                    let load_res = if let Some(pt) = passthrough {
                                        let url = http.file_url(g, pt.ext);
                                        client.load_media(
                                            &url,
                                            pt.mime,
                                            true,
                                            &meta.title,
                                            &meta.artist,
                                            &meta.album,
                                            cover_url.as_deref(),
                                            pt.start_secs,
                                        )
                                    } else {
                                        let url = http.stream_url(g);
                                        client.load_media(
                                            &url,
                                            "audio/wav",
                                            false,
                                            &meta.title,
                                            &meta.artist,
                                            &meta.album,
                                            cover_url.as_deref(),
                                            0.0,
                                        )
                                    };
                                    if let Err(e) = load_res {
                                        let _ = events.send(AudioEvent::Error(format!(
                                            "Chromecast LOAD failed: {e}"
                                        )));
                                    } else {
                                        *loaded = true;
                                    }
                                } else if let Err(e) = client.play() {
                                    let _ = events.send(AudioEvent::Error(format!(
                                        "Chromecast PLAY failed: {e}"
                                    )));
                                }
                            }
                            LanBackend::AirPlay { .. } => {}
                        }
                    }
                    CMD_PAUSE => match &mut backend {
                        LanBackend::TxLink { tcp, .. } => {
                            let _ = write_txlink_control_packet(tcp, CTRL_PAUSE);
                        }
                        LanBackend::TxLinkMulti { peers, .. } => {
                            for p in peers.iter_mut().filter(|p| p.alive) {
                                if write_txlink_control_packet(&mut p.tcp, CTRL_PAUSE).is_err() {
                                    p.alive = false;
                                }
                            }
                        }
                        LanBackend::UpnpDlna { control_url, .. } => {
                            let _ = upnp_pause(control_url);
                        }
                        LanBackend::WebSink { .. } => {}
                        LanBackend::Chromecast { client, .. } => {
                            let _ = client.pause();
                        }
                        LanBackend::AirPlay { client } => {
                            client.flush();
                        }
                    },
                    _ => {}
                }

                // Handle seek flushes cleanly across all LAN protocols
                let gen_now = seek_generation.load(Ordering::Acquire);
                if gen_now != seen_gen {
                    consumer.clear();
                    dsp.reset_state();
                    seen_gen = gen_now;
                    clock_origin = Instant::now();
                    paced_frames = 0;
                    let target_secs = f64::from_bits(seek_target_secs.load(Ordering::Acquire));
                    match &mut backend {
                        LanBackend::TxLink { tcp, .. } => {
                            let _ = write_txlink_control_packet(tcp, CTRL_FLUSH);
                        }
                        LanBackend::TxLinkMulti { peers, .. } => {
                            for p in peers.iter_mut().filter(|p| p.alive) {
                                p.delay_line.clear();
                                p.delay_line.resize(p.delay_samples, 0.0_f32);
                                if write_txlink_control_packet(&mut p.tcp, CTRL_FLUSH).is_err() {
                                    p.alive = false;
                                }
                            }
                        }
                        LanBackend::UpnpDlna {
                            control_url,
                            hub,
                            http,
                            bits,
                            passthrough,
                            started_remote,
                            ..
                        } => {
                            if passthrough.is_some() {
                                let _ = upnp_seek_rel_time(control_url, target_secs);
                            } else {
                                let new_gen = hub.bump_generation();
                                let url = http.stream_url(new_gen);
                                let meta = LiveMetaHub::global().snapshot();
                                let cover_url = meta
                                    .cover_jpeg
                                    .as_ref()
                                    .map(|_| http.cover_url(meta.generation));
                                let _ = upnp_stop(control_url);
                                if upnp_set_av_transport_uri(
                                    control_url,
                                    &url,
                                    &meta,
                                    cover_url.as_deref(),
                                    "audio/wav",
                                    false,
                                    None,
                                    target_rate,
                                    *bits,
                                    channels as u16,
                                )
                                .is_ok()
                                    && *started_remote
                                    && t_playing.load(Ordering::Acquire)
                                {
                                    let _ = upnp_play(control_url);
                                }
                            }
                        }
                        LanBackend::WebSink { hub } => {
                            hub.bump_generation();
                        }
                        LanBackend::Chromecast {
                            client,
                            hub,
                            http,
                            passthrough,
                            loaded,
                            ..
                        } => {
                            if passthrough.is_some() {
                                if *loaded {
                                    let _ = client.seek(target_secs);
                                }
                            } else {
                                let new_gen = hub.bump_generation();
                                if *loaded && t_playing.load(Ordering::Acquire) {
                                    let meta = LiveMetaHub::global().snapshot();
                                    let cover_url = meta
                                        .cover_jpeg
                                        .as_ref()
                                        .map(|_| http.cover_url(meta.generation));
                                    let url = http.stream_url(new_gen);
                                    let _ = client.load_media(
                                        &url,
                                        "audio/wav",
                                        false,
                                        &meta.title,
                                        &meta.artist,
                                        &meta.album,
                                        cover_url.as_deref(),
                                        0.0,
                                    );
                                }
                            }
                        }
                        LanBackend::AirPlay { client } => {
                            client.flush();
                        }
                    }
                }

                if !t_playing.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(12));
                    continue;
                }

                // Real-time monotonic clock pacing (keeps 88-key Piano & LAN buffer dead steady)
                let target_elapsed =
                    Duration::from_secs_f64(paced_frames as f64 / target_rate as f64);
                let now_elapsed = clock_origin.elapsed();
                if target_elapsed > now_elapsed {
                    let wait = (target_elapsed - now_elapsed).min(Duration::from_millis(25));
                    thread::sleep(wait);
                }

                dsp.sync(&dsp_params);
                let bp = bit_perfect.load(Ordering::Relaxed);
                let vol_lock = direct_volume_lock.load(Ordering::Relaxed) || hw_vol_active;
                let rg = if bp {
                    1.0
                } else {
                    f32::from_bits(rg_gain.load(Ordering::Relaxed)).clamp(0.1, 4.0)
                };
                let target_gain = if vol_lock {
                    rg
                } else {
                    volume_to_gain(
                        f32::from_bits(volume.load(Ordering::Relaxed)),
                        linear_volume.load(Ordering::Relaxed),
                    ) * rg
                };

                let mut sum_sq_l = 0.0_f32;
                let mut sum_sq_r = 0.0_f32;
                let mut sum_lr = 0.0_f32;
                let mut peak_l = 0.0_f32;
                let mut peak_r = 0.0_f32;
                let mut frame_count = 0usize;

                for fi in 0..block_frames {
                    smoothed_gain += (target_gain - smoothed_gain) * gain_alpha;
                    let effective_gain = if vol_lock && bp && (smoothed_gain - 1.0).abs() < 1e-5 {
                        1.0
                    } else {
                        smoothed_gain
                    };
                    if consumer.occupied_len() >= channels {
                        let raw_l = consumer.try_pop().unwrap_or(0.0);
                        let raw_r = consumer.try_pop().unwrap_or(0.0);
                        let (proc_l, proc_r) = if bp {
                            (raw_l, raw_r)
                        } else {
                            dsp.process_stereo(raw_l, raw_r)
                        };
                        out_f32[fi * 2] = (proc_l * effective_gain).clamp(-1.0, 1.0);
                        out_f32[fi * 2 + 1] = (proc_r * effective_gain).clamp(-1.0, 1.0);

                        let vis_scale = if target_gain <= 0.0001 { 0.12 } else { 1.0 };
                        let vl = proc_l * vis_scale;
                        let vr = proc_r * vis_scale;
                        visual_tap.push_callback_frame(&mut write_cursor, vl, vr);
                        sum_sq_l += vl * vl;
                        sum_sq_r += vr * vr;
                        sum_lr += vl * vr;
                        peak_l = peak_l.max(vl.abs());
                        peak_r = peak_r.max(vr.abs());
                        frame_count += 1;
                    } else {
                        out_f32[fi * 2] = 0.0;
                        out_f32[fi * 2 + 1] = 0.0;
                        visual_tap.push_callback_frame(&mut write_cursor, 0.0, 0.0);
                    }
                }

                paced_frames += block_frames as u64;
                if frame_count > 0 {
                    played_frames.fetch_add(frame_count as u64, Ordering::Relaxed);
                    let n = frame_count as f32;
                    let rms_l = (sum_sq_l / n).sqrt().min(1.0);
                    let rms_r = (sum_sq_r / n).sqrt().min(1.0);
                    let denom = (sum_sq_l * sum_sq_r).sqrt();
                    let corr = if denom > 1e-7 {
                        (sum_lr / denom).clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    visual_tap.commit(write_cursor, rms_l, rms_r, peak_l, peak_r, corr);
                }

                // Dispatch block to network sink
                match &mut backend {
                    LanBackend::TxLink { tcp, seq } => {
                        *seq = seq.wrapping_add(1);
                        if let Err(e) = write_txlink_audio_packet(tcp, *seq, &out_f32) {
                            let _ = events.send(AudioEvent::Error(format!(
                                "TxLink stream disconnected: {e}"
                            )));
                            break;
                        }
                    }
                    LanBackend::TxLinkMulti { peers, scratch } => {
                        let mut any_alive = false;
                        for peer in peers.iter_mut() {
                            if !peer.alive {
                                continue;
                            }
                            peer.seq = peer.seq.wrapping_add(1);
                            let slice: &[f32] = if peer.delay_samples == 0 {
                                &out_f32
                            } else {
                                scratch.clear();
                                for &s in &out_f32 {
                                    peer.delay_line.push_back(s);
                                    scratch.push(peer.delay_line.pop_front().unwrap_or(0.0));
                                }
                                scratch.as_slice()
                            };
                            if let Err(e) = write_txlink_audio_packet(&mut peer.tcp, peer.seq, slice) {
                                peer.alive = false;
                                let _ = events.send(AudioEvent::Error(format!(
                                    "Multi-Room peer '{}' disconnected: {e}",
                                    peer.name
                                )));
                            } else {
                                any_alive = true;
                            }
                        }
                        if !any_alive {
                            break;
                        }
                    }
                    LanBackend::UpnpDlna {
                        hub,
                        bits,
                        passthrough,
                        ..
                    } => {
                        if passthrough.is_none() {
                            encode_pcm_bytes(&out_f32, *bits, &mut pcm_bytes);
                            hub.broadcast_pcm(pcm_bytes.as_slice());
                        }
                    }
                    LanBackend::WebSink { hub } => {
                        encode_pcm_bytes(&out_f32, 16, &mut pcm_bytes);
                        hub.broadcast_pcm(pcm_bytes.as_slice());
                    }
                    LanBackend::Chromecast {
                        hub,
                        bits,
                        passthrough,
                        ..
                    } => {
                        if passthrough.is_none() {
                            encode_pcm_bytes(&out_f32, *bits, &mut pcm_bytes);
                            hub.broadcast_pcm(pcm_bytes.as_slice());
                        }
                    }
                    LanBackend::AirPlay { client } => {
                        if let Err(e) = client.send_stereo_f32(&out_f32) {
                            let _ = events.send(AudioEvent::Error(format!(
                                "AirPlay RAOP stream error: {e}"
                            )));
                            break;
                        }
                    }
                }
            }

            // Clean transport shutdown
            match &mut backend {
                LanBackend::TxLink { tcp, .. } => {
                    let _ = write_txlink_control_packet(tcp, CTRL_STOP);
                }
                LanBackend::TxLinkMulti { peers, .. } => {
                    for p in peers.iter_mut().filter(|p| p.alive) {
                        let _ = write_txlink_control_packet(&mut p.tcp, CTRL_STOP);
                    }
                }
                LanBackend::UpnpDlna {
                    control_url, hub, ..
                } => {
                    let _ = upnp_stop(control_url);
                    hub.deactivate();
                }
                LanBackend::WebSink { hub } => {
                    hub.deactivate();
                }
                LanBackend::Chromecast { client, hub, .. } => {
                    client.stop();
                    hub.deactivate();
                }
                LanBackend::AirPlay { client } => {
                    client.teardown();
                }
            }
        })
        .context("Spawning LAN output thread")?;

    Ok((
        LanOutputStream {
            playing,
            pending_cmd,
            stop_flag,
            join: Some(join),
        },
        producer,
        target_rate,
        channels,
        format_label,
        use_passthrough,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssdp_location_header_case_insensitively() {
        let resp = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nlocation: http://192.168.1.42:49152/description.xml\r\nST: urn:schemas-upnp-org:service:AVTransport:1\r\n\r\n";
        assert_eq!(
            parse_ssdp_location(resp).as_deref(),
            Some("http://192.168.1.42:49152/description.xml")
        );
    }

    #[test]
    fn parses_upnp_renderer_xml_and_resolves_relative_control_urls() {
        let xml = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <friendlyName>Living Room Klipsch (WiiM)</friendlyName>
    <modelName>WiiM Mini</modelName>
    <UDN>uuid:wiim-1234-abcd</UDN>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
        <controlURL>/upnp/control/rendertransport1</controlURL>
      </service>
      <service>
        <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
        <controlURL>control/rendercontrol1</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#;
        let dev = parse_upnp_device_xml("http://192.168.1.42:49152/desc/device.xml", xml)
            .expect("should parse UPnP renderer XML");
        assert_eq!(dev.id, "lan://dlna/wiim-1234-abcd");
        assert_eq!(dev.name, "Living Room Klipsch (WiiM)");
        assert_eq!(dev.model.as_deref(), Some("WiiM Mini"));
        assert_eq!(
            dev.control_url.as_deref(),
            Some("http://192.168.1.42:49152/upnp/control/rendertransport1")
        );
        assert_eq!(
            dev.rendering_url.as_deref(),
            Some("http://192.168.1.42:49152/desc/control/rendercontrol1")
        );
    }

    #[test]
    fn txlink_stream_header_round_trips() {
        let hdr = TxLinkStreamHeader {
            sample_rate: 192_000,
            channels: 2,
            sample_fmt: 1,
            flags: 3,
        };
        let encoded = hdr.encode();
        let decoded = TxLinkStreamHeader::decode(&encoded).expect("header decode");
        assert_eq!(decoded, hdr);
        assert!(decoded.exclusive());
    }

    #[test]
    fn streaming_wav_header_has_valid_riff_pcm_fields() {
        let hdr = build_streaming_wav_header(96_000, 2, 24);
        assert_eq!(&hdr[0..4], b"RIFF");
        assert_eq!(&hdr[8..12], b"WAVE");
        assert_eq!(&hdr[12..16], b"fmt ");
        assert_eq!(u16::from_le_bytes([hdr[20], hdr[21]]), 1); // PCM
        assert_eq!(u16::from_le_bytes([hdr[22], hdr[23]]), 2); // Stereo
        assert_eq!(u32::from_le_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]), 96_000);
        assert_eq!(u16::from_le_bytes([hdr[32], hdr[33]]), 6); // block align = 2 * 3
        assert_eq!(u16::from_le_bytes([hdr[34], hdr[35]]), 24);
        assert_eq!(&hdr[36..40], b"data");
    }

    #[test]
    fn encode_pcm_bytes_handles_16_and_24_bit() {
        let mut out = Vec::new();
        encode_pcm_bytes(&[0.0, 1.0, -1.0], 16, &mut out);
        assert_eq!(out.len(), 6);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 0);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), 32_767);
        assert_eq!(i16::from_le_bytes([out[4], out[5]]), -32_767);

        encode_pcm_bytes(&[1.0, -1.0], 24, &mut out);
        assert_eq!(out.len(), 6);
        assert_eq!(&out[0..3], &[0xFF, 0xFF, 0x7F]);
    }

    #[test]
    fn live_audio_hub_broadcasts_caps_subscribers_and_resets_generation() {
        let hub = Arc::new(LiveAudioHub::new());
        let g1 = hub.configure(48_000, 2, 16);
        let (fmt, rx) = hub.subscribe();
        assert_eq!(fmt.sample_rate, 48_000);
        assert_eq!(fmt.generation, g1);
        assert_eq!(hub.client_count(), 1);
        hub.broadcast_pcm(vec![1, 2, 3, 4]);
        assert_eq!(rx.try_recv().unwrap().as_ref(), &[1, 2, 3, 4]);

        // Cap active subscribers at MAX_HUB_SUBSCRIBERS (8)
        let mut extra_rxs = Vec::new();
        for _ in 1..MAX_HUB_SUBSCRIBERS {
            let (_f, r) = hub.try_subscribe().expect("within subscriber cap");
            extra_rxs.push(r);
        }
        assert_eq!(hub.client_count(), MAX_HUB_SUBSCRIBERS);
        assert!(hub.try_subscribe().is_none(), "subscriber cap must reject overflow");
        drop(extra_rxs);

        let g2 = hub.bump_generation();
        assert!(g2 > g1);
        assert_eq!(hub.client_count(), 0);

        // Sanitize TxLink receiver labels (strip control chars, cap to 128 chars)
        let dirty = format!("Hi\r\n\x07{}", "x".repeat(200));
        let clean = sanitize_lan_label(&dirty, "fallback");
        assert!(!clean.chars().any(char::is_control));
        assert_eq!(clean.chars().count(), 128);
    }

    #[test]
    fn manual_txlink_normalizes_default_port() {
        let reg = LanDeviceRegistry::global();
        let dev = reg
            .add_manual_txlink("Klipsch R-41PM", "192.168.1.50")
            .expect("manual txlink");
        assert_eq!(dev.id, "lan://txlink/192.168.1.50:7880");
        assert_eq!(dev.address, "192.168.1.50:7880");
        assert!(is_lan_device_id(&dev.id));
        reg.remove_manual(&dev.id);
    }

    #[test]
    fn dlna_http_server_streams_wav_header_and_live_pcm_over_tcp() {
        let hub = Arc::new(LiveAudioHub::new());
        let stream_gen = hub.configure(44_100, 2, 16);
        let server = DlnaHttpServer::start(Arc::clone(&hub), None).expect("start dlna http server");

        // 1) HEAD probe (required by Sonos/WiiM/Denon/TVs) with valid capability token
        {
            let mut head_sock = TcpStream::connect(("127.0.0.1", server.port)).expect("connect HEAD");
            let _ = head_sock.set_read_timeout(Some(Duration::from_secs(2)));
            head_sock
                .write_all(
                    format!(
                        "HEAD /{}/stream/{stream_gen}.wav HTTP/1.1\r\nHost: localhost\r\n\r\n",
                        server.token
                    )
                    .as_bytes(),
                )
                .unwrap();
            let mut resp = Vec::new();
            let _ = head_sock.read_to_end(&mut resp);
            let txt = String::from_utf8_lossy(&resp);
            assert!(txt.contains("HTTP/1.1 200 OK"));
            assert!(txt.contains("Content-Type: audio/wav"));
            assert!(txt.contains("transferMode.dlna.org: Streaming"));
        }

        // 2) GET live audio stream receives valid RIFF/WAVE + broadcasted PCM bytes
        let mut get_sock = TcpStream::connect(("127.0.0.1", server.port)).expect("connect GET");
        let _ = get_sock.set_read_timeout(Some(Duration::from_secs(2)));
        get_sock
            .write_all(
                format!(
                    "GET /{}/stream/{stream_gen}.wav HTTP/1.1\r\nHost: localhost\r\n\r\n",
                    server.token
                )
                .as_bytes(),
            )
            .unwrap();

        // Wait briefly for client to subscribe, then broadcast a PCM frame and close hub
        for _ in 0..30 {
            if hub.client_count() > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let mut pcm = Vec::new();
        encode_pcm_bytes(&[0.5, -0.5], 16, &mut pcm);
        hub.broadcast_pcm(pcm.clone());
        thread::sleep(Duration::from_millis(25));
        hub.deactivate();

        let mut received = Vec::new();
        let _ = get_sock.read_to_end(&mut received);
        let hdr_end = received
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let body = &received[hdr_end + 4..];
        assert!(body.len() >= 44 + pcm.len());
        assert_eq!(&body[0..4], b"RIFF");
        assert_eq!(&body[8..12], b"WAVE");
        assert_eq!(&body[44..44 + pcm.len()], pcm.as_slice());
    }

    #[test]
    fn txlink_wire_packets_stream_lossless_f32_over_tcp() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut hdr = [0u8; 14];
            sock.read_exact(&mut hdr).unwrap();
            let cfg = TxLinkStreamHeader::decode(&hdr).unwrap();
            assert_eq!(cfg.sample_rate, 96_000);
            assert_eq!(cfg.channels, 2);

            let mut ptype = [0u8; 1];
            sock.read_exact(&mut ptype).unwrap();
            assert_eq!(ptype[0], PKT_AUDIO);
            let mut meta = [0u8; 12];
            sock.read_exact(&mut meta).unwrap();
            let seq = u64::from_le_bytes(meta[0..8].try_into().unwrap());
            let len = u32::from_le_bytes(meta[8..12].try_into().unwrap()) as usize;
            assert_eq!(seq, 7);
            assert_eq!(len, 16);
            let mut data = vec![0u8; len];
            sock.read_exact(&mut data).unwrap();
            let samples: Vec<f32> = data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            assert_eq!(samples, vec![0.25, -0.25, 0.75, -0.75]);

            let mut ctrl = [0u8; 2];
            sock.read_exact(&mut ctrl).unwrap();
            assert_eq!(ctrl, [PKT_CONTROL, CTRL_STOP]);
        });

        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let hdr = TxLinkStreamHeader {
            sample_rate: 96_000,
            channels: 2,
            sample_fmt: 1,
            flags: 1,
        };
        client.write_all(&hdr.encode()).unwrap();
        write_txlink_audio_packet(&mut client, 7, &[0.25, -0.25, 0.75, -0.75]).unwrap();
        write_txlink_control_packet(&mut client, CTRL_STOP).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn parses_http_byte_ranges_correctly() {
        assert_eq!(parse_http_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_http_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_http_byte_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_http_byte_range("bytes=0-9999", 1000), Some((0, 999)));
        assert_eq!(parse_http_byte_range("bytes=1000-1005", 1000), None);
    }

    #[test]
    fn dlna_http_server_serves_passthrough_file_with_206_range_and_cover_jpeg() {
        let tmp_dir = std::env::temp_dir();
        let tmp_audio = tmp_dir.join("txplayer_test_passthrough.flac");
        let tmp_cover = tmp_dir.join("txplayer_test_cover.jpg");
        std::fs::write(&tmp_audio, b"0123456789ABCDEF").unwrap();
        let fake_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0xFF, 0xD9];
        std::fs::write(&tmp_cover, &fake_jpeg).unwrap();

        LiveMetaHub::global().update(
            "Test Track".into(),
            "Test Artist".into(),
            "Test Album".into(),
            Some(&tmp_cover),
        );
        let pt = passthrough_file_for_spec(&tmp_audio, 0.0, None, 0.0).expect("passthrough spec");
        assert_eq!(pt.mime, "audio/flac");
        let hub = Arc::new(LiveAudioHub::new());
        let server = DlnaHttpServer::start(hub, Some(pt)).expect("start server");

        // 0) Unauthenticated path without capability token -> 403 Forbidden
        let mut unauth = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        let _ = unauth.set_read_timeout(Some(Duration::from_secs(2)));
        unauth
            .write_all(b"GET /file/1.flac HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut uresp = Vec::new();
        let _ = unauth.read_to_end(&mut uresp);
        assert!(String::from_utf8_lossy(&uresp).contains("HTTP/1.1 403 Forbidden"));

        // 1) Byte-range GET /<token>/file/1.flac -> 206 Partial Content
        let mut sock = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
        let req1 = format!(
            "GET /{}/file/1.flac HTTP/1.1\r\nHost: localhost\r\nRange: bytes=4-9\r\n\r\n",
            server.token
        );
        sock.write_all(req1.as_bytes()).unwrap();
        let mut resp = Vec::new();
        let _ = sock.read_to_end(&mut resp);
        let text = String::from_utf8_lossy(&resp);
        assert!(text.contains("HTTP/1.1 206 Partial Content"));
        assert!(text.contains("Content-Type: audio/flac"));
        assert!(text.contains("Content-Range: bytes 4-9/16"));
        assert!(text.ends_with("456789"));

        // 2) Cover JPEG endpoint /<token>/cover/1.jpg -> 200 OK + exact JPEG bytes
        let mut csock = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        let _ = csock.set_read_timeout(Some(Duration::from_secs(2)));
        let req2 = format!(
            "GET /{}/cover/1.jpg HTTP/1.1\r\nHost: localhost\r\n\r\n",
            server.token
        );
        csock.write_all(req2.as_bytes()).unwrap();
        let mut cresp = Vec::new();
        let _ = csock.read_to_end(&mut cresp);
        let sep = cresp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let chdr = String::from_utf8_lossy(&cresp[..sep]);
        assert!(chdr.contains("HTTP/1.1 200 OK"));
        assert!(chdr.contains("Content-Type: image/jpeg"));
        assert_eq!(&cresp[sep + 4..], fake_jpeg.as_slice());

        let _ = std::fs::remove_file(&tmp_audio);
        let _ = std::fs::remove_file(&tmp_cover);
    }

    #[test]
    fn upnp_ssrf_origin_pinning_and_byte_chunked_decoder() {
        let sender: std::net::IpAddr = "192.168.1.42".parse().unwrap();
        assert!(ssdp_location_matches_sender(
            "http://192.168.1.42:1400/xml/device.xml",
            sender
        ));
        assert!(!ssdp_location_matches_sender(
            "http://127.0.0.1:7878/api/cmd",
            sender
        ));
        assert!(!ssdp_location_matches_sender(
            "http://192.168.1.99:1400/xml/device.xml",
            sender
        ));

        // Same-origin controlURL enforcement
        assert_eq!(
            resolve_relative_url(
                "http://192.168.1.42:1400/xml/device.xml",
                "/MediaRenderer/AVTransport/Control"
            )
            .as_deref(),
            Some("http://192.168.1.42:1400/MediaRenderer/AVTransport/Control")
        );
        assert!(
            resolve_relative_url(
                "http://192.168.1.42:1400/xml/device.xml",
                "http://127.0.0.1:7878/api/cmd"
            )
            .is_none()
        );

        // Multi-byte UTF-8 character split across two HTTP chunks must never panic
        let chunked = b"1\r\n\xC3\r\n1\r\n\xA9\r\n0\r\n\r\n";
        let decoded = decode_chunked_bytes(chunked);
        assert_eq!(std::str::from_utf8(&decoded).unwrap(), "é");
    }

    #[test]
    fn effective_lan_ip_honors_valid_override_and_ignores_invalid() {
        let prev = get_lan_runtime_config();
        set_lan_runtime_config(LanRuntimeConfig {
            advertise_ip: "192.168.55.10".into(),
            ..Default::default()
        });
        assert_eq!(effective_lan_ip(), "192.168.55.10");

        set_lan_runtime_config(LanRuntimeConfig {
            advertise_ip: "not-an-ip".into(),
            ..Default::default()
        });
        assert_ne!(effective_lan_ip(), "not-an-ip");
        set_lan_runtime_config(prev);
    }
}
