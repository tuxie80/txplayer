use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use lofty::config::WriteOptions;
use lofty::error::{ErrorKind as LoftyErrorKind, LoftyError};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, Tag};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::library::data_directory;
use crate::metadata::Track;
use crate::plugins::{TagProviderConfig, ToolHealth};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TagCandidate {
    pub source: String,
    pub score: u8,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub year: Option<String>,
    pub genre: Option<String>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub duration_secs: Option<f64>,
    pub external_id: Option<String>,
    #[serde(default)]
    pub artwork_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TrackHashes {
    pub file_sha256: String,
    pub audio_sha256: String,
    pub duration_ms: Option<u64>,
    pub chromaprint: Option<(u32, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupStrategy {
    ByName,
    ByHash,
    All,
}

#[derive(Debug, Clone, Default)]
pub struct EditableTags {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub composer: String,
    pub conductor: String,
    pub orchestra: String,
    pub work: String,
    pub label: String,
    pub catalog_number: String,
    pub comment: String,
    pub custom_tags: String,
    pub year: String,
    pub genre: String,
    pub track_number: String,
    pub disc_number: String,
}

impl EditableTags {
    pub fn from_track(track: &Track) -> Self {
        Self {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            album_artist: track.album_artist.clone().unwrap_or_default(),
            composer: track.composer.clone().unwrap_or_default(),
            conductor: track.conductor.clone().unwrap_or_default(),
            orchestra: track.orchestra.clone().unwrap_or_default(),
            work: track.work.clone().unwrap_or_default(),
            label: track.label.clone().unwrap_or_default(),
            catalog_number: track.catalog_number.clone().unwrap_or_default(),
            comment: track.comment.clone().unwrap_or_default(),
            custom_tags: track.custom_tags.join(", "),
            year: track.year.clone().unwrap_or_default(),
            genre: track.genre.clone().unwrap_or_default(),
            track_number: track
                .track_number
                .map(|n| n.to_string())
                .unwrap_or_default(),
            disc_number: track
                .disc_number
                .map(|n| n.to_string())
                .unwrap_or_default(),
        }
    }

    pub fn apply_to_track(&self, track: &mut Track, batch_mode: bool) {
        if !batch_mode && !self.title.trim().is_empty() {
            track.title = self.title.trim().to_string();
        }
        if !self.artist.trim().is_empty() {
            track.artist = self.artist.trim().to_string();
        }
        if !self.album.trim().is_empty() {
            track.album = self.album.trim().to_string();
        }
        if !self.album_artist.trim().is_empty() || !batch_mode {
            track.album_artist = non_empty(&self.album_artist);
        }
        if !self.composer.trim().is_empty() || !batch_mode {
            track.composer = non_empty(&self.composer);
        }
        if !self.conductor.trim().is_empty() || !batch_mode {
            track.conductor = non_empty(&self.conductor);
        }
        if !self.orchestra.trim().is_empty() || !batch_mode {
            track.orchestra = non_empty(&self.orchestra);
        }
        if !self.work.trim().is_empty() || !batch_mode {
            track.work = non_empty(&self.work);
        }
        if !self.label.trim().is_empty() || !batch_mode {
            track.label = non_empty(&self.label);
        }
        if !self.catalog_number.trim().is_empty() || !batch_mode {
            track.catalog_number = non_empty(&self.catalog_number);
        }
        if !self.comment.trim().is_empty() || !batch_mode {
            track.comment = non_empty(&self.comment);
        }
        if !self.custom_tags.trim().is_empty() || !batch_mode {
            let parsed: Vec<String> = self
                .custom_tags
                .split([',', ';'])
                .map(|s| s.trim().trim_start_matches('#').to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if !batch_mode {
                track.custom_tags = parsed;
            } else {
                for tag in parsed {
                    if !track.custom_tags.iter().any(|x| x.eq_ignore_ascii_case(&tag)) {
                        track.custom_tags.push(tag);
                    }
                }
            }
        }
        if !self.year.trim().is_empty() || !batch_mode {
            track.year = non_empty(&self.year);
        }
        if !self.genre.trim().is_empty() || !batch_mode {
            track.genre = non_empty(&self.genre);
        }
        if !batch_mode {
            track.track_number = self.track_number.trim().parse().ok();
            track.disc_number = self.disc_number.trim().parse().ok();
        }
    }
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// Pure-Rust batch metadata transformations for cleaning classical & audiophile rips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchTagTransform {
    /// Parse `01 - Artist - Title` or `01. Title` from filename into Track #, Artist & Title.
    ParseFromFilename,
    /// Swap `Artist` ↔ `Composer` (fixes classical rips tagged with Composer in Artist).
    SwapArtistComposer,
    /// Strip leading track number prefixes like `01 - `, `02. `, `1-03 ` from Title.
    StripLeadingTrackNumbers,
    /// Normalize Title & Album to smart Title Case while preserving `Op.`, `No.`, `BWV`, Roman numerals.
    SmartTitleCase,
    /// Case-sensitive find & replace across Title, Artist, Album, Composer, and Work.
    FindReplace { find: String, replace: String },
    /// Append a `#custom-tag` to every selected track.
    AddCustomTag(String),
    /// Sequentially assign Track # `1..=N` in the selected order.
    AutoNumberTracks,
}

fn strip_leading_track_num(s: &str) -> (Option<u32>, String) {
    let trimmed = s.trim();
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    // Optional disc prefix like "1-02 " or "2-01."
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i > 3 {
        return (None, trimmed.to_string());
    }
    let first_num = trimmed[..i].parse::<u32>().ok();
    let mut track_num = first_num;
    let mut rest_idx = i;
    // Check disc-track form e.g. `1-04 Title`
    if i <= 2 && rest_idx < bytes.len() && bytes[rest_idx] == b'-' {
        let mut j = rest_idx + 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > rest_idx + 1 && j - (rest_idx + 1) <= 3 {
            track_num = trimmed[rest_idx + 1..j].parse::<u32>().ok();
            rest_idx = j;
        }
    }
    // Require a separator after the number (`.`, `-`, `_`, `)`, or whitespace)
    let after = &trimmed[rest_idx..];
    let sep_stripped = after.trim_start_matches([' ', '.', '-', '_', ')']);
    if sep_stripped.len() == after.len() || sep_stripped.is_empty() {
        return (None, trimmed.to_string());
    }
    (track_num, sep_stripped.trim().to_string())
}

fn is_preserved_acronym_or_roman(word: &str) -> bool {
    let clean = word.trim_matches(|c: char| !c.is_alphanumeric());
    if clean.is_empty() {
        return false;
    }
    let upper = clean.to_uppercase();
    matches!(
        upper.as_str(),
        "II" | "III"
            | "IV"
            | "VI"
            | "VII"
            | "VIII"
            | "IX"
            | "XI"
            | "XII"
            | "BWV"
            | "KV"
            | "RV"
            | "HOB"
            | "SACD"
            | "DSD"
            | "PCM"
            | "BBC"
            | "LSO"
            | "BSO"
            | "NYP"
            | "DG"
            | "ECM"
    )
}

fn smart_title_case(input: &str) -> String {
    let minor = [
        "a", "an", "and", "as", "at", "by", "de", "der", "des", "di", "du", "et", "for", "from",
        "in", "la", "le", "of", "on", "or", "the", "to", "und", "van", "von", "with",
    ];
    let words: Vec<&str> = input.split_whitespace().collect();
    let total = words.len();
    words
        .into_iter()
        .enumerate()
        .map(|(idx, w)| {
            if is_preserved_acronym_or_roman(w) {
                return w.to_uppercase();
            }
            let lower = w.to_lowercase();
            if idx > 0 && idx + 1 < total && minor.contains(&lower.as_str()) {
                return lower;
            }
            // Capitalize first alphabetic character, preserving leading punctuation like `(` or `"`
            let mut out = String::with_capacity(w.len());
            let mut cap_next = true;
            for ch in lower.chars() {
                if cap_next && ch.is_alphabetic() {
                    for up in ch.to_uppercase() {
                        out.push(up);
                    }
                    cap_next = false;
                } else {
                    out.push(ch);
                    if ch == '-' || ch == '/' {
                        cap_next = true;
                    }
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Applies a batch metadata transform to a single track. Returns `true` if any field changed.
pub fn apply_batch_transform(
    track: &mut Track,
    transform: &BatchTagTransform,
    seq_index: usize,
) -> bool {
    match transform {
        BatchTagTransform::ParseFromFilename => {
            let Some(stem) = track.path.file_stem().and_then(|s| s.to_str()) else {
                return false;
            };
            let normalized = stem.replace('_', " ");
            let (parsed_num, remainder) = strip_leading_track_num(&normalized);
            let mut changed = false;
            if let Some(n) = parsed_num
                && track.track_number != Some(n)
            {
                track.track_number = Some(n);
                changed = true;
            }
            let parts: Vec<&str> = remainder
                .split(" - ")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if parts.len() >= 2 {
                let new_artist = parts[0].to_string();
                let new_title = parts[1..].join(" - ");
                if !new_artist.is_empty() && track.artist != new_artist {
                    track.artist = new_artist;
                    changed = true;
                }
                if !new_title.is_empty() && track.title != new_title {
                    track.title = new_title;
                    changed = true;
                }
            } else if !remainder.is_empty() && track.title != remainder {
                track.title = remainder;
                changed = true;
            }
            changed
        }
        BatchTagTransform::SwapArtistComposer => {
            let prev_artist = track.artist.trim().to_string();
            let prev_comp = track.composer.clone().unwrap_or_default().trim().to_string();
            if prev_artist.is_empty() && prev_comp.is_empty() {
                return false;
            }
            track.composer = non_empty(&prev_artist);
            track.artist = if prev_comp.is_empty() {
                "Unknown Artist".into()
            } else {
                prev_comp
            };
            true
        }
        BatchTagTransform::StripLeadingTrackNumbers => {
            let (parsed_num, stripped) = strip_leading_track_num(&track.title);
            let mut changed = false;
            if stripped != track.title && !stripped.is_empty() {
                track.title = stripped;
                changed = true;
            }
            if track.track_number.is_none()
                && let Some(n) = parsed_num
            {
                track.track_number = Some(n);
                changed = true;
            }
            changed
        }
        BatchTagTransform::SmartTitleCase => {
            let new_title = smart_title_case(&track.title);
            let new_album = smart_title_case(&track.album);
            let mut changed = false;
            if !new_title.is_empty() && new_title != track.title {
                track.title = new_title;
                changed = true;
            }
            if !new_album.is_empty() && new_album != track.album {
                track.album = new_album;
                changed = true;
            }
            changed
        }
        BatchTagTransform::FindReplace { find, replace } => {
            if find.is_empty() {
                return false;
            }
            let mut changed = false;
            if track.title.contains(find.as_str()) {
                track.title = track.title.replace(find.as_str(), replace.as_str());
                changed = true;
            }
            if track.artist.contains(find.as_str()) {
                track.artist = track.artist.replace(find.as_str(), replace.as_str());
                changed = true;
            }
            if track.album.contains(find.as_str()) {
                track.album = track.album.replace(find.as_str(), replace.as_str());
                changed = true;
            }
            if let Some(ref mut comp) = track.composer
                && comp.contains(find.as_str())
            {
                *comp = comp.replace(find.as_str(), replace.as_str());
                changed = true;
            }
            if let Some(ref mut work) = track.work
                && work.contains(find.as_str())
            {
                *work = work.replace(find.as_str(), replace.as_str());
                changed = true;
            }
            changed
        }
        BatchTagTransform::AddCustomTag(raw) => {
            let clean = raw.trim().trim_start_matches('#').to_lowercase();
            if clean.is_empty()
                || track
                    .custom_tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(&clean))
            {
                return false;
            }
            track.custom_tags.push(clean);
            true
        }
        BatchTagTransform::AutoNumberTracks => {
            let num = (seq_index + 1) as u32;
            if track.track_number == Some(num) {
                false
            } else {
                track.track_number = Some(num);
                true
            }
        }
    }
}

const MAX_HASH_CACHE_ENTRIES: usize = 10_000;

fn hash_cache_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Persistent local Hash -> Verified Tags map so previously matched/saved hashes resolve instantly.
#[derive(Debug, Default, Serialize, Deserialize)]
struct HashTagCache {
    by_hash: HashMap<String, TagCandidate>,
}

impl HashTagCache {
    fn path() -> PathBuf {
        data_directory().join("tag_hash_cache.json")
    }

    fn load_unlocked() -> Self {
        std::fs::read(Self::path())
            .ok()
            .and_then(|d| serde_json::from_slice(&d).ok())
            .unwrap_or_default()
    }

    fn load() -> Self {
        let _guard = hash_cache_lock().lock().unwrap_or_else(|e| e.into_inner());
        Self::load_unlocked()
    }

    fn save_unlocked(&self) {
        let p = Self::path();
        if let Ok(data) = serde_json::to_vec_pretty(self) {
            let _ = crate::platform::atomic_write_bytes(&p, &data);
        }
    }
}

pub fn record_hash_cache(hashes: &TrackHashes, track: &Track) {
    let _guard = hash_cache_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut cache = HashTagCache::load_unlocked();
    let short_id: String = hashes.audio_sha256.chars().take(16).collect();
    let candidate = TagCandidate {
        source: "Hash Cache".into(),
        score: 100,
        title: Some(track.title.clone()),
        artist: Some(track.artist.clone()),
        album: Some(track.album.clone()),
        album_artist: track.album_artist.clone(),
        year: track.year.clone(),
        genre: track.genre.clone(),
        track_number: track.track_number,
        disc_number: track.disc_number,
        duration_secs: track.duration,
        external_id: (!short_id.is_empty()).then_some(short_id),
        artwork_url: None,
    };
    if cache.by_hash.len() >= MAX_HASH_CACHE_ENTRIES {
        let to_drop = cache.by_hash.len() - MAX_HASH_CACHE_ENTRIES + 2;
        let keys: Vec<String> = cache.by_hash.keys().take(to_drop).cloned().collect();
        for k in keys {
            cache.by_hash.remove(&k);
        }
    }
    if !hashes.file_sha256.is_empty() {
        cache
            .by_hash
            .insert(hashes.file_sha256.clone(), candidate.clone());
    }
    if !hashes.audio_sha256.is_empty() {
        cache.by_hash.insert(hashes.audio_sha256.clone(), candidate);
    }
    cache.save_unlocked();
}

/// Fast audio-body content hash (reads only 256 KB from middle payload — <1 ms even on 250 MB Hi-Res FLAC).
pub fn compute_fast_audio_hash(path: &Path, duration_secs: Option<f64>) -> Result<TrackHashes> {
    let mut audio_file = File::open(path).with_context(|| format!("Opening {}", path.display()))?;
    let file_len = audio_file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut audio_hasher = Sha256::new();
    let skip_start = if file_len > 512 * 1024 {
        file_len / 2
    } else {
        (file_len / 8).min(65_536)
    };
    use std::io::Seek;
    let _ = audio_file.seek(std::io::SeekFrom::Start(skip_start));
    let mut buf = [0u8; 65536];
    let mut remaining = 262_144usize;
    while remaining > 0 {
        let to_read = remaining.min(buf.len());
        let n = audio_file.read(&mut buf[..to_read])?;
        if n == 0 {
            break;
        }
        audio_hasher.update(&buf[..n]);
        remaining -= n;
    }
    let duration_ms = duration_secs.map(|d| (d * 1000.0).round() as u64);
    if let Some(ms) = duration_ms {
        audio_hasher.update(&ms.to_le_bytes());
    }
    let audio_sha256 = audio_hasher.finalize_hex();
    Ok(TrackHashes {
        file_sha256: String::new(),
        audio_sha256,
        duration_ms,
        chromaprint: None,
    })
}

/// Computes full-file SHA-256, audio-content SHA-256, and optional Chromaprint (called lazily on Hash lookup).
pub fn compute_track_hashes(path: &Path, duration_secs: Option<f64>) -> Result<TrackHashes> {
    let mut fast = compute_fast_audio_hash(path, duration_secs)?;
    let mut file = File::open(path).with_context(|| format!("Opening {}", path.display()))?;
    let mut full_hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        full_hasher.update(&buf[..n]);
    }
    fast.file_sha256 = full_hasher.finalize_hex();
    fast.chromaprint = run_fpcalc(path);
    Ok(fast)
}

pub fn detect_tool_health() -> ToolHealth {
    ToolHealth {
        ffmpeg_path: find_ffmpeg(),
        fpcalc_path: find_fpcalc(),
        curl_available: find_curl().is_some(),
    }
}

/// Creates a `Command` configured to NEVER flash a console window on Windows GUI builds.
fn hidden_command<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file()
        && std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// Pure-Rust PATH executable search (zero subprocesses spawned, zero flashing console windows!).
fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        #[cfg(target_os = "windows")]
        {
            // Strictly resolve `.exe` binaries on Windows (never `.bat`/`.cmd` via implicit cmd.exe).
            let with_exe = dir.join(format!("{name}.exe"));
            if with_exe.is_file() {
                return Some(with_exe);
            }
            if name.to_ascii_lowercase().ends_with(".exe") {
                let direct = dir.join(name);
                if direct.is_file() {
                    return Some(direct);
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let direct = dir.join(name);
            if is_executable_file(&direct) {
                return Some(direct);
            }
        }
    }
    None
}

fn find_curl() -> Option<PathBuf> {
    for candidate in ["/usr/bin/curl", "/opt/homebrew/bin/curl", "/usr/local/bin/curl"] {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    find_in_path("curl")
}

fn find_fpcalc() -> Option<PathBuf> {
    for candidate in [
        "/opt/homebrew/bin/fpcalc",
        "/usr/local/bin/fpcalc",
        "/usr/bin/fpcalc",
    ] {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    find_in_path("fpcalc")
}

fn run_fpcalc(path: &Path) -> Option<(u32, String)> {
    let bin = find_fpcalc()?;
    let out = hidden_command(bin)
        .arg("-json")
        .arg("--")
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let json: Value = serde_json::from_slice(&out.stdout).ok()?;
    let dur = json.get("duration")?.as_f64()?.round() as u32;
    let fp = json.get("fingerprint")?.as_str()?.to_string();
    Some((dur, fp))
}

/// Runs online tag lookup honoring enabled TagProviderConfig plugins.
pub fn lookup_online(
    track: &Track,
    query_title: &str,
    query_artist: &str,
    hashes: Option<&TrackHashes>,
    strategy: LookupStrategy,
    acoustid_api_key: &str,
    providers: &TagProviderConfig,
) -> (Vec<TagCandidate>, Option<String>, Option<TrackHashes>) {
    let mut results = Vec::new();
    let mut notes = Vec::new();
    let mut computed_full_hashes: Option<TrackHashes> = None;

    // Lazily compute full SHA-256 + Chromaprint when Hash lookup is actually requested
    let effective_hashes = if matches!(strategy, LookupStrategy::ByHash | LookupStrategy::All)
        && hashes.is_none_or(|h| h.file_sha256.is_empty())
    {
        if let Ok(full) = compute_track_hashes(&track.path, track.duration) {
            computed_full_hashes = Some(full);
            computed_full_hashes.as_ref()
        } else {
            hashes
        }
    } else {
        hashes
    };

    // 1. Local hash cache (instant)
    if providers.local_hash_cache
        && let Some(h) = effective_hashes
        && matches!(strategy, LookupStrategy::ByHash | LookupStrategy::All)
    {
        let cache = HashTagCache::load();
        let hit = if !h.file_sha256.is_empty() {
            cache
                .by_hash
                .get(&h.file_sha256)
                .or_else(|| cache.by_hash.get(&h.audio_sha256))
        } else {
            cache.by_hash.get(&h.audio_sha256)
        };
        if let Some(hit) = hit {
            results.push(hit.clone());
        }
    }

    // 2. AcoustID fingerprint lookup (if enabled + fpcalc present)
    if providers.acoustid
        && matches!(strategy, LookupStrategy::ByHash | LookupStrategy::All)
        && let Some(h) = effective_hashes
        && let Some((dur, fp)) = &h.chromaprint
    {
        let key = if acoustid_api_key.trim().is_empty() {
            "8XaBELgH"
        } else {
            acoustid_api_key.trim()
        };
        match query_acoustid(key, *dur, fp) {
            Ok(mut hits) => results.append(&mut hits),
            Err(e) => notes.push(format!("AcoustID: {e}")),
        }
    }

    let mut hit_musicbrainz = false;

    // 3. Hash/Duration + Filename stem lookup on MusicBrainz
    if providers.musicbrainz && matches!(strategy, LookupStrategy::ByHash | LookupStrategy::All) {
        let dur_ms = effective_hashes
            .and_then(|h| h.duration_ms)
            .or_else(|| track.duration.map(|d| (d * 1000.0).round() as u64));
        let stem = clean_filename_stem(&track.path);
        if let Some(ms) = dur_ms {
            let q = if stem.is_empty() {
                format!("dur:[{} TO {}]", ms.saturating_sub(2500), ms + 2500)
            } else {
                format!(
                    "{} AND dur:[{} TO {}]",
                    escape_lucene(&stem),
                    ms.saturating_sub(3500),
                    ms + 3500
                )
            };
            hit_musicbrainz = true;
            match query_musicbrainz(&q, "MusicBrainz (Hash/Dur)") {
                Ok(mut hits) => results.append(&mut hits),
                Err(e) => notes.push(format!("MusicBrainz Hash/Dur: {e}")),
            }
        }
    }

    // 4. Name/Metadata lookup on MusicBrainz + iTunes
    if matches!(strategy, LookupStrategy::ByName | LookupStrategy::All) {
        let title = if query_title.trim().is_empty() {
            clean_filename_stem(&track.path)
        } else {
            query_title.trim().to_string()
        };
        let artist = if query_artist.trim().eq_ignore_ascii_case("unknown artist") {
            String::new()
        } else {
            query_artist.trim().to_string()
        };

        if !title.is_empty() || !artist.is_empty() {
            if providers.musicbrainz {
                let mb_q = match (!title.is_empty(), !artist.is_empty()) {
                    (true, true) => format!(
                        "recording:\"{}\" AND artist:\"{}\"",
                        escape_lucene(&title),
                        escape_lucene(&artist)
                    ),
                    (true, false) => format!("recording:\"{}\"", escape_lucene(&title)),
                    (false, true) => format!("artist:\"{}\"", escape_lucene(&artist)),
                    (false, false) => String::new(),
                };
                if !mb_q.is_empty() {
                    // Respect MusicBrainz strict 1 req/sec rate limit to avoid HTTP 503
                    if hit_musicbrainz {
                        thread::sleep(Duration::from_millis(1050));
                    }
                    match query_musicbrainz(&mb_q, "MusicBrainz") {
                        Ok(mut hits) => results.append(&mut hits),
                        Err(e) => notes.push(format!("MusicBrainz: {e}")),
                    }
                }
            }

            if providers.itunes {
                let itunes_term = format!("{artist} {title}").trim().to_string();
                if !itunes_term.is_empty() {
                    match query_itunes(&itunes_term) {
                        Ok(mut hits) => results.append(&mut hits),
                        Err(e) => notes.push(format!("iTunes: {e}")),
                    }
                }
            }
        }
    }

    // Deduplicate and rank by match score (and proximity to track duration)
    let target_dur = track.duration;
    results.sort_by(|a, b| {
        let bonus = |c: &TagCandidate| -> i32 {
            let dur_bonus = match (target_dur, c.duration_secs) {
                (Some(t), Some(d)) if (t - d).abs() < 3.0 => 12,
                (Some(t), Some(d)) if (t - d).abs() < 8.0 => 5,
                _ => 0,
            };
            c.score as i32 + dur_bonus
        };
        bonus(b).cmp(&bonus(a))
    });

    let err_summary = if results.is_empty() && !notes.is_empty() {
        Some(notes.join(" · "))
    } else {
        None
    };
    (results, err_summary, computed_full_hashes)
}

/// Validates an outbound lookup/artwork URL against SSRF (loopback/link-local/non-HTTP)
/// and CLI option injection (leading `-` or control characters).
fn validate_external_http_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return Err(anyhow!("Invalid external URL"));
    }
    let parsed = url::Url::parse(trimmed).context("Parsing external URL")?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(anyhow!("Only http(s) URLs are allowed"));
    }
    match parsed.host() {
        Some(url::Host::Domain(d)) => {
            let lower = d.to_ascii_lowercase();
            if lower == "localhost" || lower.ends_with(".localhost") {
                return Err(anyhow!("Refusing loopback host in external URL"));
            }
        }
        Some(url::Host::Ipv4(ip)) => {
            if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_private() {
                return Err(anyhow!("Refusing private/loopback IP in external URL"));
            }
        }
        Some(url::Host::Ipv6(ip)) => {
            if ip.is_loopback() || ip.is_unspecified() {
                return Err(anyhow!("Refusing loopback IPv6 in external URL"));
            }
        }
        None => return Err(anyhow!("External URL missing host")),
    }
    Ok(parsed.to_string())
}

fn curl_get_json(url: &str) -> Result<Value> {
    let safe_url = validate_external_http_url(url)?;
    let curl = find_curl().ok_or_else(|| anyhow!("curl not found on system"))?;
    let output = hidden_command(curl)
        .args([
            "-sS",
            "--fail",
            "-L",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-filesize",
            "8388608",
            "--max-time",
            "10",
            "-H",
            "User-Agent: TxPlayer/1.13 (https://tuxie.eu/txplayer)",
            "-H",
            "Accept: application/json",
            "--",
            &safe_url,
        ])
        .output()
        .context("Running curl for online tag lookup")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("Network error: {}", stderr.trim()));
    }
    let val: Value = serde_json::from_slice(&output.stdout).context("Parsing JSON response")?;
    Ok(val)
}

fn query_musicbrainz(query: &str, source_label: &str) -> Result<Vec<TagCandidate>> {
    let url = format!(
        "https://musicbrainz.org/ws/2/recording/?query={}&fmt=json&limit=8",
        url_encode(query)
    );
    let json = curl_get_json(&url)?;
    let Some(recordings) = json.get("recordings").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for rec in recordings {
        let title = rec.get("title").and_then(Value::as_str).map(String::from);
        let score = rec
            .get("score")
            .and_then(Value::as_u64)
            .unwrap_or(80)
            .min(100) as u8;
        let duration_secs = rec
            .get("length")
            .and_then(Value::as_f64)
            .map(|ms| ms / 1000.0);
        let artist = rec
            .get("artist-credit")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        item.get("name")
                            .and_then(Value::as_str)
                            .or_else(|| item.pointer("/artist/name").and_then(Value::as_str))
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty());

        let first_release = rec
            .get("releases")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first());
        let album = first_release
            .and_then(|r| r.get("title"))
            .and_then(Value::as_str)
            .map(String::from);
        let year = first_release
            .and_then(|r| r.get("date"))
            .and_then(Value::as_str)
            .map(|d| d.chars().take(4).collect::<String>())
            .filter(|s| !s.is_empty());
        let track_number = first_release
            .and_then(|r| r.pointer("/media/0/track/0/number"))
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u32>().ok());
        let genre = rec
            .get("tags")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|t| t.get("name"))
            .and_then(Value::as_str)
            .map(title_case);
        let external_id = rec.get("id").and_then(Value::as_str).map(String::from);

        out.push(TagCandidate {
            source: source_label.into(),
            score,
            title,
            artist: artist.clone(),
            album,
            album_artist: artist,
            year,
            genre,
            track_number,
            disc_number: None,
            duration_secs,
            external_id,
            artwork_url: None,
        });
    }
    Ok(out)
}

fn query_itunes(term: &str) -> Result<Vec<TagCandidate>> {
    let url = format!(
        "https://itunes.apple.com/search?term={}&media=music&entity=song&limit=8",
        url_encode(term)
    );
    let json = curl_get_json(&url)?;
    let Some(items) = json.get("results").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let title = item
            .get("trackName")
            .and_then(Value::as_str)
            .map(String::from);
        let artist = item
            .get("artistName")
            .and_then(Value::as_str)
            .map(String::from);
        let album = item
            .get("collectionName")
            .and_then(Value::as_str)
            .map(String::from);
        let year = item
            .get("releaseDate")
            .and_then(Value::as_str)
            .map(|d| d.chars().take(4).collect::<String>())
            .filter(|s| !s.is_empty());
        let genre = item
            .get("primaryGenreName")
            .and_then(Value::as_str)
            .map(String::from);
        let track_number = item
            .get("trackNumber")
            .and_then(Value::as_u64)
            .map(|n| n as u32);
        let disc_number = item
            .get("discNumber")
            .and_then(Value::as_u64)
            .map(|n| n as u32);
        let duration_secs = item
            .get("trackTimeMillis")
            .and_then(Value::as_f64)
            .map(|ms| ms / 1000.0);
        let external_id = item
            .get("trackId")
            .and_then(Value::as_u64)
            .map(|id| id.to_string());
        let artwork_url = item
            .get("artworkUrl100")
            .and_then(Value::as_str)
            .map(|u| u.replace("100x100bb", "600x600bb"));

        out.push(TagCandidate {
            source: "iTunes".into(),
            score: (92usize.saturating_sub(idx * 4)).max(55) as u8,
            title,
            artist: artist.clone(),
            album,
            album_artist: artist,
            year,
            genre,
            track_number,
            disc_number,
            duration_secs,
            external_id,
            artwork_url,
        });
    }
    Ok(out)
}

fn query_acoustid(api_key: &str, duration: u32, fingerprint: &str) -> Result<Vec<TagCandidate>> {
    let url = format!(
        "https://api.acoustid.org/v2/lookup?client={}&meta=recordings+releasegroups+compress&duration={}&fingerprint={}",
        url_encode(api_key),
        duration,
        url_encode(fingerprint)
    );
    let json = curl_get_json(&url)?;
    let Some(items) = json.get("results").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in items {
        let score = (item.get("score").and_then(Value::as_f64).unwrap_or(0.8) * 100.0)
            .round()
            .clamp(1.0, 100.0) as u8;
        if let Some(recs) = item.get("recordings").and_then(Value::as_array) {
            for rec in recs.iter().take(3) {
                let title = rec.get("title").and_then(Value::as_str).map(String::from);
                let artist = rec
                    .get("artists")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.get("name").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|s| !s.is_empty());
                let album = rec
                    .pointer("/releasegroups/0/title")
                    .and_then(Value::as_str)
                    .map(String::from);
                let duration_secs = rec.get("duration").and_then(Value::as_f64);
                let external_id = rec.get("id").and_then(Value::as_str).map(String::from);
                out.push(TagCandidate {
                    source: "AcoustID".into(),
                    score,
                    title,
                    artist: artist.clone(),
                    album,
                    album_artist: artist,
                    year: None,
                    genre: None,
                    track_number: None,
                    disc_number: None,
                    duration_secs,
                    external_id,
                    artwork_url: None,
                });
            }
        }
    }
    Ok(out)
}

/// Downloads a cover artwork image from an online candidate URL into the local cover cache.
pub fn download_cover_artwork(url: &str, track_id: u64, cover_dir: &Path) -> Result<PathBuf> {
    let safe_url = validate_external_http_url(url)?;
    std::fs::create_dir_all(cover_dir)?;
    let out_path = cover_dir.join(format!("{track_id:016x}_fetched.jpg"));
    let tmp_path = crate::platform::unique_temp_path_beside(&out_path, "cover_tmp");
    let curl = find_curl().ok_or_else(|| anyhow!("curl not found on system"))?;
    let output = hidden_command(curl)
        .args([
            "-sS",
            "--fail",
            "-L",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-filesize",
            "10485760",
            "--max-time",
            "12",
            "-o",
        ])
        .arg(&tmp_path)
        .arg("--")
        .arg(&safe_url)
        .output()
        .context("Downloading cover artwork")?;
    if !output.status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(anyhow!("Failed to download artwork"));
    }
    let bytes = std::fs::read(&tmp_path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp_path);
    })?;
    if bytes.len() < 128 || bytes.len() > 10 * 1024 * 1024 {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(anyhow!("Downloaded artwork size invalid"));
    }
    if image::guess_format(&bytes).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(anyhow!("Downloaded artwork is not a supported image format"));
    }
    crate::platform::atomic_replace_file(&tmp_path, &out_path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp_path);
    })?;
    Ok(out_path)
}

/// Builds ffmpeg `-metadata` args cleanly, explicitly clearing emptied optional fields in single-track edit.
fn build_ffmpeg_metadata_args(track: &Track, clear_empty_optionals: bool) -> Vec<String> {
    let mut args = Vec::with_capacity(18);
    let mut push = |k: &str, v: &str| {
        args.push("-metadata".into());
        args.push(format!("{k}={v}"));
    };
    push("title", &track.title);
    push("artist", &track.artist);
    push("album", &track.album);
    if let Some(aa) = &track.album_artist {
        push("album_artist", aa);
    } else if clear_empty_optionals {
        push("album_artist", "");
    }
    if let Some(year) = &track.year {
        push("date", year);
    } else if clear_empty_optionals {
        push("date", "");
    }
    if let Some(genre) = &track.genre {
        push("genre", genre);
    } else if clear_empty_optionals {
        push("genre", "");
    }
    if let Some(num) = track.track_number {
        push("track", &num.to_string());
    } else if clear_empty_optionals {
        push("track", "");
    }
    if let Some(disc) = track.disc_number {
        push("disc", &disc.to_string());
    } else if clear_empty_optionals {
        push("disc", "");
    }
    for (key, val) in [
        ("composer", &track.composer),
        ("conductor", &track.conductor),
        ("orchestra", &track.orchestra),
        ("grouping", &track.work),
        ("publisher", &track.label),
        ("catalognumber", &track.catalog_number),
        ("comment", &track.comment),
    ] {
        if let Some(v) = val {
            push(key, v);
        } else if clear_empty_optionals {
            push(key, "");
        }
    }
    args
}

fn set_or_clear_text(tag: &mut Tag, key: ItemKey, value: &Option<String>, clear_empty: bool) {
    if let Some(v) = value {
        tag.insert_text(key, v.clone());
    } else if clear_empty {
        tag.remove_key(&key);
    }
}

fn apply_track_to_lofty_tag(tag: &mut Tag, track: &Track, clear_empty_optionals: bool) {
    tag.set_title(track.title.clone());
    tag.set_artist(track.artist.clone());
    tag.set_album(track.album.clone());

    if let Some(year_str) = &track.year {
        let trimmed = year_str.trim();
        if let Ok(year) = trimmed.parse::<u32>() {
            tag.remove_year();
            tag.set_year(year);
        } else if !trimmed.is_empty() {
            tag.remove_year();
            if !tag.insert_text(ItemKey::RecordingDate, trimmed.to_string())
                && let Some(year) = trimmed.get(..4).and_then(|s| s.parse::<u32>().ok())
            {
                tag.set_year(year);
            }
        } else if clear_empty_optionals {
            tag.remove_year();
        }
    } else if clear_empty_optionals {
        tag.remove_year();
    }

    if let Some(genre) = &track.genre {
        tag.set_genre(genre.clone());
    } else if clear_empty_optionals {
        tag.remove_genre();
    }

    if let Some(num) = track.track_number {
        tag.set_track(num);
    } else if clear_empty_optionals {
        tag.remove_track();
    }

    if let Some(disc) = track.disc_number {
        tag.set_disk(disc);
    } else if clear_empty_optionals {
        tag.remove_disk();
    }

    if let Some(comment) = &track.comment {
        tag.set_comment(comment.clone());
    } else if clear_empty_optionals {
        tag.remove_comment();
    }

    set_or_clear_text(
        tag,
        ItemKey::AlbumArtist,
        &track.album_artist,
        clear_empty_optionals,
    );
    set_or_clear_text(
        tag,
        ItemKey::Composer,
        &track.composer,
        clear_empty_optionals,
    );
    set_or_clear_text(
        tag,
        ItemKey::Conductor,
        &track.conductor,
        clear_empty_optionals,
    );
    set_or_clear_text(
        tag,
        ItemKey::CatalogNumber,
        &track.catalog_number,
        clear_empty_optionals,
    );
    // Orchestra maps to PERFORMER in Vorbis/APE, which metadata.rs reads back into `orchestra`.
    set_or_clear_text(
        tag,
        ItemKey::Performer,
        &track.orchestra,
        clear_empty_optionals,
    );

    // ContentGroup maps to TIT1 (ID3v2), GROUPING (Vorbis), ©grp (MP4), Grouping (APE),
    // which Symphonia reads directly into StandardTagKey::ContentGroup -> `track.work`.
    if let Some(work) = &track.work {
        tag.insert_text(ItemKey::ContentGroup, work.clone());
    } else if clear_empty_optionals {
        tag.remove_key(&ItemKey::ContentGroup);
        tag.remove_key(&ItemKey::Work);
    }

    // Publisher maps to TPUB (ID3v2) and PUBLISHER (Vorbis), while MP4/APE map ItemKey::Label.
    if let Some(label) = &track.label {
        tag.remove_key(&ItemKey::Publisher);
        tag.remove_key(&ItemKey::Label);
        if !tag.insert_text(ItemKey::Publisher, label.clone()) {
            tag.insert_text(ItemKey::Label, label.clone());
        }
    } else if clear_empty_optionals {
        tag.remove_key(&ItemKey::Publisher);
        tag.remove_key(&ItemKey::Label);
    }
}

fn write_tags_with_lofty(
    tmp_path: &Path,
    track: &Track,
    clear_empty_optionals: bool,
) -> std::result::Result<(), LoftyError> {
    let mut tagged_file = Probe::open(tmp_path)?.guess_file_type()?.read()?;
    let tag = if tagged_file.primary_tag().is_some() {
        tagged_file.primary_tag_mut()
    } else if tagged_file.first_tag().is_some() {
        tagged_file.first_tag_mut()
    } else {
        let tag_type = tagged_file.primary_tag_type();
        tagged_file.insert_tag(Tag::new(tag_type));
        tagged_file.primary_tag_mut()
    }
    .ok_or_else(|| LoftyError::new(LoftyErrorKind::UnsupportedTag))?;

    apply_track_to_lofty_tag(tag, track, clear_empty_optionals);
    tagged_file.save_to_path(tmp_path, WriteOptions::default())?;
    Ok(())
}

fn write_tags_with_ffmpeg(
    ffmpeg: PathBuf,
    track: &Track,
    clear_empty_optionals: bool,
) -> Result<()> {
    let ext = track
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("flac");
    let tmp_path = crate::platform::unique_temp_path_beside(&track.path, &format!("tag_tmp.{ext}"));
    let abs_input = std::fs::canonicalize(&track.path).unwrap_or_else(|_| track.path.clone());

    let mut cmd = hidden_command(ffmpeg);
    cmd.args(["-y", "-v", "error", "-i"])
        .arg(&abs_input)
        .args(["-map", "0", "-c", "copy"]);

    for arg in build_ffmpeg_metadata_args(track, clear_empty_optionals) {
        cmd.arg(arg);
    }
    cmd.arg(&tmp_path);

    let output = cmd.output().context("Running ffmpeg to write file tags")?;
    if !output.status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("ffmpeg tag write failed: {}", err.trim()));
    }
    let meta = std::fs::metadata(&tmp_path)?;
    if meta.len() == 0 {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(anyhow!("ffmpeg produced an empty file"));
    }
    if let Err(err) = std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp_path)
        .and_then(|f| f.sync_all())
    {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).context("Flushing ffmpeg tagged temp file");
    }
    if let Err(err) = crate::platform::atomic_replace_file(&tmp_path, &track.path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).context("Replacing original file with tagged file");
    }
    Ok(())
}

/// Losslessly writes metadata tags directly into the audio file using pure-Rust `lofty`
/// with a crash-safe copy → edit → fsync → atomic replace workflow (falling back to atomic
/// `ffmpeg -c copy` only for container formats unsupported by `lofty`).
/// Refuses virtual CUE tracks and raw/untaggable container formats so monolithic album
/// images and embedded CUESHEET blocks are never corrupted.
pub fn write_tags_to_file(track: &Track, clear_empty_optionals: bool) -> Result<()> {
    if track.cue_start.is_some() || track.cue_end.is_some() {
        return Err(anyhow!(
            "Cannot write file tags directly into a CUE/SACD virtual track; edit library metadata or the .cue sheet instead"
        ));
    }
    let ext_lower = track
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext_lower.as_str(), "bin" | "iso" | "dsf" | "dff" | "") {
        return Err(anyhow!(
            "Direct file tag writing is not supported for .{ext_lower} containers (changes saved in library only)"
        ));
    }
    let ext = track
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("flac");
    let _parent = track
        .path
        .parent()
        .ok_or_else(|| anyhow!("Track has no parent directory"))?;
    let tmp_path = crate::platform::unique_temp_path_beside(&track.path, &format!("tag_tmp.{ext}"));

    if let Err(err) = std::fs::copy(&track.path, &tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("Copying {} to temp file", track.path.display()));
    }

    match write_tags_with_lofty(&tmp_path, track, clear_empty_optionals) {
        Ok(()) => {
            if let Err(err) = std::fs::OpenOptions::new()
                .write(true)
                .open(&tmp_path)
                .and_then(|f| f.sync_all())
            {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err).context("Flushing tagged temp file");
            }
            if let Err(err) = crate::platform::atomic_replace_file(&tmp_path, &track.path) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err).context("Replacing original file with tagged file");
            }
            Ok(())
        }
        Err(lofty_err)
            if matches!(
                lofty_err.kind(),
                LoftyErrorKind::UnknownFormat | LoftyErrorKind::UnsupportedTag
            ) =>
        {
            let _ = std::fs::remove_file(&tmp_path);
            if let Some(ffmpeg) = find_ffmpeg() {
                write_tags_with_ffmpeg(ffmpeg, track, clear_empty_optionals)
            } else {
                Err(anyhow!(
                    "Unsupported tag format for lofty ({lofty_err}) and ffmpeg not found"
                ))
            }
        }
        Err(lofty_err) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(anyhow!("Failed to write tags with lofty: {lofty_err}"))
        }
    }
}

pub(crate) fn find_ffmpeg() -> Option<PathBuf> {
    for candidate in [
        "/opt/homebrew/bin/ffmpeg",
        "/usr/local/bin/ffmpeg",
        "/usr/bin/ffmpeg",
    ] {
        let p = PathBuf::from(candidate);
        if is_executable_file(&p) {
            return Some(p);
        }
    }
    find_in_path("ffmpeg")
}

fn clean_filename_stem(path: &Path) -> String {
    let raw = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .replace(['_', '.', '-'], " ");
    // Strip leading track numbers like "01 " or "02 - "
    let trimmed = raw
        .trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ')
        .trim();
    if trimmed.is_empty() {
        raw.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn escape_lucene(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for c in input.chars() {
        if matches!(
            c,
            '+' | '-'
                | '&'
                | '|'
                | '!'
                | '('
                | ')'
                | '{'
                | '}'
                | '['
                | ']'
                | '^'
                | '"'
                | '~'
                | '*'
                | '?'
                | ':'
                | '\\'
                | '/'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn title_case(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Compact pure-Rust FIPS 180-4 SHA-256 implementation (zero external crate dependencies).
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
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

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            buffer: [0; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buffer[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (i, &wi) in w.iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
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
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    fn finalize_hex(mut self) -> String {
        let bits = self.total_bits;
        self.buffer[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buffer[self.buf_len..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buffer[self.buf_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bits.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut hex = String::with_capacity(64);
        use std::fmt::Write;
        for word in self.state {
            let _ = write!(hex, "{word:08x}");
        }
        hex
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_abc_vector() {
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            h.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn url_encode_handles_spaces_and_symbols() {
        assert_eq!(url_encode("Chopin Op.9/2"), "Chopin%20Op.9%2F2");
    }

    #[test]
    fn ffmpeg_metadata_args_clears_emptied_optional_fields() {
        let track = Track {
            id: 1,
            path: PathBuf::from("/tmp/test.flac"),
            title: "Prelude".into(),
            artist: "Bach".into(),
            album: "WTC".into(),
            album_artist: None,
            track_number: Some(1),
            disc_number: None,
            year: None,
            genre: None,
            duration: Some(120.0),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            channels: Some(2),
            codec: "FLAC".into(),
            nominal_bitrate: None,
            cover_path: None,
            cue_start: None,
            cue_end: None,
            rg_track_gain_db: None,
            rg_track_peak: None,
            rg_album_gain_db: None,
            rg_album_peak: None,
            lyrics: None,
            composer: None,
            conductor: None,
            orchestra: None,
            work: None,
            label: None,
            catalog_number: None,
            comment: None,
            custom_tags: Vec::new(),
            dr_score: None,
            integrated_lufs: None,
            true_peak_dbtp: None,
            effective_bandwidth_hz: None,
            authenticity: None,
            play_count: 0,
            last_played_at: None,
            rating: 0,
            added_at: 0,
        };
        let args = build_ffmpeg_metadata_args(&track, true);
        assert!(args.contains(&"genre=".to_string()));
        assert!(args.contains(&"date=".to_string()));
        assert!(args.contains(&"album_artist=".to_string()));
        assert!(args.contains(&"track=1".to_string()));
    }

    #[test]
    fn batch_tag_transforms_parse_swap_case_replace_and_number() {
        let mut t = Track {
            id: 7,
            path: PathBuf::from("/music/04 - Glenn Gould - goldberg variations bwv 988.flac"),
            title: "04. goldberg variations bwv 988 iii (live)".into(),
            artist: "Johann Sebastian Bach".into(),
            album: "the goldberg variations".into(),
            album_artist: None,
            track_number: None,
            disc_number: None,
            year: Some("1981".into()),
            genre: Some("Classical".into()),
            duration: Some(180.0),
            sample_rate: Some(96_000),
            bit_depth: Some(24),
            channels: Some(2),
            codec: "FLAC".into(),
            nominal_bitrate: None,
            cover_path: None,
            cue_start: None,
            cue_end: None,
            rg_track_gain_db: None,
            rg_track_peak: None,
            rg_album_gain_db: None,
            rg_album_peak: None,
            lyrics: None,
            composer: Some("Glenn Gould".into()),
            conductor: None,
            orchestra: None,
            work: None,
            label: None,
            catalog_number: None,
            comment: None,
            custom_tags: Vec::new(),
            dr_score: None,
            integrated_lufs: None,
            true_peak_dbtp: None,
            effective_bandwidth_hz: None,
            authenticity: None,
            play_count: 0,
            last_played_at: None,
            rating: 0,
            added_at: 0,
        };

        assert!(apply_batch_transform(
            &mut t,
            &BatchTagTransform::StripLeadingTrackNumbers,
            0
        ));
        assert_eq!(t.track_number, Some(4));
        assert_eq!(t.title, "goldberg variations bwv 988 iii (live)");

        assert!(apply_batch_transform(
            &mut t,
            &BatchTagTransform::SmartTitleCase,
            0
        ));
        assert_eq!(t.title, "Goldberg Variations BWV 988 III (Live)");
        assert_eq!(t.album, "The Goldberg Variations");

        assert!(apply_batch_transform(
            &mut t,
            &BatchTagTransform::SwapArtistComposer,
            0
        ));
        assert_eq!(t.artist, "Glenn Gould");
        assert_eq!(t.composer.as_deref(), Some("Johann Sebastian Bach"));

        assert!(apply_batch_transform(
            &mut t,
            &BatchTagTransform::FindReplace {
                find: "(Live)".into(),
                replace: "(1981 Studio)".into()
            },
            0
        ));
        assert!(t.title.ends_with("(1981 Studio)"));

        assert!(apply_batch_transform(
            &mut t,
            &BatchTagTransform::AddCustomTag("#Reference".into()),
            0
        ));
        assert_eq!(t.custom_tags, vec!["reference".to_string()]);

        assert!(apply_batch_transform(
            &mut t,
            &BatchTagTransform::AutoNumberTracks,
            2
        ));
        assert_eq!(t.track_number, Some(3));

        assert!(apply_batch_transform(
            &mut t,
            &BatchTagTransform::ParseFromFilename,
            0
        ));
        assert_eq!(t.track_number, Some(4));
        assert_eq!(t.artist, "Glenn Gould");
        assert_eq!(t.title, "goldberg variations bwv 988");
    }

    #[test]
    fn write_tags_refuses_cue_virtual_tracks_and_validates_urls() {
        let cue_track = Track {
            id: 99,
            path: PathBuf::from("/music/Album.flac"),
            title: "Track 1".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            album_artist: None,
            track_number: Some(1),
            disc_number: None,
            year: None,
            genre: None,
            duration: Some(180.0),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            channels: Some(2),
            codec: "FLAC".into(),
            nominal_bitrate: None,
            cover_path: None,
            cue_start: Some(120.0),
            cue_end: Some(300.0),
            rg_track_gain_db: None,
            rg_track_peak: None,
            rg_album_gain_db: None,
            rg_album_peak: None,
            lyrics: None,
            composer: None,
            conductor: None,
            orchestra: None,
            work: None,
            label: None,
            catalog_number: None,
            comment: None,
            custom_tags: Vec::new(),
            dr_score: None,
            integrated_lufs: None,
            true_peak_dbtp: None,
            effective_bandwidth_hz: None,
            authenticity: None,
            play_count: 0,
            last_played_at: None,
            rating: 0,
            added_at: 0,
        };
        assert!(write_tags_to_file(&cue_track, false).is_err());

        assert!(validate_external_http_url("https://musicbrainz.org/ws/2/recording").is_ok());
        assert!(validate_external_http_url("file:///etc/passwd").is_err());
        assert!(validate_external_http_url("--output=/tmp/pwn").is_err());
        assert!(validate_external_http_url("http://127.0.0.1:7878/api/cmd").is_err());
        assert!(validate_external_http_url("http://169.254.169.254/latest/meta-data").is_err());
    }

    #[test]
    fn escape_lucene_escapes_all_special_characters() {
        assert_eq!(
            escape_lucene("Sonata: Op.27 (Live) + A/B - [C] & {D} | !^\"~*?\\"),
            r#"Sonata\: Op.27 \(Live\) \+ A\/B \- \[C\] \& \{D\} \| \!\^\"\~\*\?\\"#
        );
    }

    #[test]
    fn write_tags_to_file_roundtrips_wav_losslessly_via_lofty() {
        let dir = std::env::temp_dir().join(format!(
            "txplayer_lofty_wav_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let wav_path = dir.join("nocturne.wav");
        let num_frames: u32 = 441; // 10 ms of 44.1 kHz 16-bit stereo PCM
        let data_bytes = num_frames * 4;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // Stereo
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes()); // Block align
        wav.extend_from_slice(&16u16.to_le_bytes()); // 16-bit
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        wav.resize(wav.len() + data_bytes as usize, 0);
        std::fs::write(&wav_path, &wav).unwrap();

        let mut track = Track {
            id: 42,
            path: wav_path.clone(),
            title: "Nocturne in E-flat major, Op. 9 No. 2".into(),
            artist: "Arthur Rubinstein".into(),
            album: "Chopin: The Nocturnes".into(),
            album_artist: Some("Arthur Rubinstein".into()),
            track_number: Some(2),
            disc_number: Some(1),
            year: Some("1965".into()),
            genre: Some("Classical".into()),
            duration: Some(0.01),
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            channels: Some(2),
            codec: "PCM".into(),
            nominal_bitrate: Some(1411),
            cover_path: None,
            cue_start: None,
            cue_end: None,
            rg_track_gain_db: None,
            rg_track_peak: None,
            rg_album_gain_db: None,
            rg_album_peak: None,
            lyrics: None,
            composer: Some("Frédéric Chopin".into()),
            conductor: Some("N/A".into()),
            orchestra: None,
            work: Some("Op. 9".into()),
            label: Some("RCA Victor Red Seal".into()),
            catalog_number: Some("LSC-7050".into()),
            comment: Some("Pure-Rust lofty round-trip".into()),
            custom_tags: Vec::new(),
            dr_score: None,
            integrated_lufs: None,
            true_peak_dbtp: None,
            effective_bandwidth_hz: None,
            authenticity: None,
            play_count: 0,
            last_played_at: None,
            rating: 0,
            added_at: 0,
        };

        write_tags_to_file(&track, true).expect("native lofty WAV tag write should succeed");

        let reread = Probe::open(&wav_path).unwrap().read().unwrap();
        let tag = reread
            .primary_tag()
            .expect("WAV file should contain a primary tag after lofty write");
        assert_eq!(
            tag.title().as_deref(),
            Some("Nocturne in E-flat major, Op. 9 No. 2")
        );
        assert_eq!(tag.artist().as_deref(), Some("Arthur Rubinstein"));
        assert_eq!(tag.album().as_deref(), Some("Chopin: The Nocturnes"));
        assert_eq!(tag.track(), Some(2));
        assert_eq!(tag.disk(), Some(1));
        assert_eq!(tag.year(), Some(1965));
        assert_eq!(tag.genre().as_deref(), Some("Classical"));
        assert_eq!(tag.comment().as_deref(), Some("Pure-Rust lofty round-trip"));
        assert_eq!(
            tag.get_string(&ItemKey::AlbumArtist),
            Some("Arthur Rubinstein")
        );
        assert_eq!(tag.get_string(&ItemKey::Composer), Some("Frédéric Chopin"));
        assert_eq!(tag.get_string(&ItemKey::ContentGroup), Some("Op. 9"));
        assert_eq!(
            tag.get_string(&ItemKey::Label)
                .or_else(|| tag.get_string(&ItemKey::Publisher)),
            Some("RCA Victor Red Seal")
        );
        assert_eq!(tag.get_string(&ItemKey::CatalogNumber), Some("LSC-7050"));

        // Verify clearing emptied optional fields removes them cleanly on a subsequent write
        track.genre = None;
        track.comment = None;
        write_tags_to_file(&track, true).expect("second lofty write should clear optional tags");
        let reread2 = Probe::open(&wav_path).unwrap().read().unwrap();
        let tag2 = reread2.primary_tag().expect("primary tag after clear");
        assert!(tag2.genre().is_none());
        assert!(tag2.comment().is_none());
        assert_eq!(tag2.year(), Some(1965));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
