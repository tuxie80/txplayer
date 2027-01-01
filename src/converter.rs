//! Batch Audio Converter & CUE / Album Splitter.
//!
//! - **Pure-Rust WAV export** (`16-bit` & `24-bit` PCM): works directly on FLAC, ALAC, WAV, AIFF,
//!   DSD (`.dsf`/`.dff`), SACD `.iso`, raw CD `.bin`, CUE slices, WavPack, Monkey's Audio & Opus
//!   with zero external tools.
//! - **Lossless & Portable `ffmpeg` export** (`FLAC 16/24-bit`, `ALAC`, `Opus 192k`, `AAC 256k`,
//!   `MP3 320k`): preserves full classical metadata tags, embeds cover artwork, and splits
//!   single-file CUE / CD-image albums cleanly into individual tagged tracks.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, unbounded};
use serde::{Deserialize, Serialize};

use crate::audio::stream_decode_pcm_f32;
use crate::dsd::{is_dsd_path, is_raw_cd_bin};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ConvertFormat {
    #[default]
    Flac16,
    Flac24,
    Wav16,
    Wav24,
    Alac,
    Opus192,
    Aac256,
    Mp3320,
}

impl ConvertFormat {
    pub const ALL: &'static [ConvertFormat] = &[
        ConvertFormat::Flac16,
        ConvertFormat::Flac24,
        ConvertFormat::Wav16,
        ConvertFormat::Wav24,
        ConvertFormat::Alac,
        ConvertFormat::Opus192,
        ConvertFormat::Aac256,
        ConvertFormat::Mp3320,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Flac16 => "FLAC 16-bit (Lossless)",
            Self::Flac24 => "FLAC 24-bit (Hi-Res Lossless)",
            Self::Wav16 => "WAV 16-bit PCM (Pure Rust)",
            Self::Wav24 => "WAV 24-bit PCM (Pure Rust)",
            Self::Alac => "ALAC .m4a (Apple Lossless)",
            Self::Opus192 => "Opus 192 kbps (Portable)",
            Self::Aac256 => "AAC 256 kbps (.m4a)",
            Self::Mp3320 => "MP3 320 kbps (CBR)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Flac16 | Self::Flac24 => "flac",
            Self::Wav16 | Self::Wav24 => "wav",
            Self::Alac | Self::Aac256 => "m4a",
            Self::Opus192 => "opus",
            Self::Mp3320 => "mp3",
        }
    }

    pub fn is_pure_rust_wav(self) -> bool {
        matches!(self, Self::Wav16 | Self::Wav24)
    }
}

#[derive(Debug, Clone)]
pub struct ConvertJobItem {
    pub source_path: PathBuf,
    pub cue_start: f64,
    pub cue_end: Option<f64>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub composer: String,
    pub genre: String,
    pub year: String,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub cover_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ConvertConfig {
    pub format: ConvertFormat,
    pub output_dir: PathBuf,
    pub filename_template: String,
    pub embed_cover: bool,
}

#[derive(Debug, Clone)]
pub enum ConvertEvent {
    Progress {
        done: usize,
        total: usize,
        current: String,
    },
    Finished {
        succeeded: usize,
        failed: usize,
        output_dir: PathBuf,
        errors: Vec<String>,
    },
}

const MAX_FILENAME_BYTES: usize = 200;

fn is_windows_reserved_device_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim();
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn sanitize_filename_part(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => ' ',
            other => other,
        })
        .collect();
    let capped = truncate_utf8_bytes(cleaned.trim().trim_matches('.'), MAX_FILENAME_BYTES);
    let trimmed = capped.trim().trim_matches('.');
    if trimmed.is_empty() {
        "Track".into()
    } else if is_windows_reserved_device_name(trimmed) {
        format!("{trimmed}_")
    } else {
        trimmed.to_string()
    }
}

/// Formats an output filename from a template (`{track}`, `{disc}`, `{title}`, `{artist}`, `{album}`),
/// guarding Windows reserved device names and enforcing a 200-byte UTF-8 filename cap.
pub fn format_output_filename(template: &str, item: &ConvertJobItem, ext: &str) -> String {
    let tpl = if template.trim().is_empty() {
        "{track} - {title}"
    } else {
        template.trim()
    };
    let track_s = item
        .track_number
        .map(|n| format!("{n:02}"))
        .unwrap_or_else(|| "00".into());
    let disc_s = item
        .disc_number
        .map(|n| format!("{n}"))
        .unwrap_or_else(|| "1".into());
    let raw_stem = tpl
        .replace("{track}", &track_s)
        .replace("{disc}", &disc_s)
        .replace("{title}", &sanitize_filename_part(&item.title))
        .replace("{artist}", &sanitize_filename_part(&item.artist))
        .replace("{album}", &sanitize_filename_part(&item.album));
    let sanitized = sanitize_filename_part(&raw_stem);
    let max_stem_bytes = MAX_FILENAME_BYTES.saturating_sub(ext.len() + 1).max(1);
    let truncated = truncate_utf8_bytes(&sanitized, max_stem_bytes)
        .trim()
        .trim_matches('.');
    let final_stem = if truncated.is_empty() {
        "Track".to_string()
    } else if is_windows_reserved_device_name(truncated) {
        // Ensure adding '_' still fits within max_stem_bytes
        let mut s = truncated.to_string();
        if s.len() < max_stem_bytes {
            s.push('_');
        } else {
            s = "Track".to_string();
        }
        s
    } else {
        truncated.to_string()
    };
    format!("{final_stem}.{ext}")
}

/// Spawns an asynchronous batch conversion / CUE split worker thread.
pub fn spawn_batch_convert(
    items: Vec<ConvertJobItem>,
    cfg: ConvertConfig,
) -> Receiver<ConvertEvent> {
    let (tx, rx) = unbounded();
    let _ = thread::Builder::new()
        .name("txplayer-converter".into())
        .spawn(move || {
            let total = items.len();
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            let mut errors = Vec::new();

            if let Err(e) = std::fs::create_dir_all(&cfg.output_dir) {
                let _ = tx.send(ConvertEvent::Finished {
                    succeeded: 0,
                    failed: total,
                    output_dir: cfg.output_dir,
                    errors: vec![format!("Could not create output folder: {e}")],
                });
                return;
            }

            for (idx, item) in items.iter().enumerate() {
                let _ = tx.send(ConvertEvent::Progress {
                    done: idx,
                    total,
                    current: item.title.clone(),
                });
                let fname = format_output_filename(
                    &cfg.filename_template,
                    item,
                    cfg.format.extension(),
                );
                let out_path = match unique_output_path(&cfg.output_dir, &fname) {
                    Ok(p) => p,
                    Err(e) => {
                        failed += 1;
                        errors.push(format!("{}: {e}", item.title));
                        continue;
                    }
                };
                match convert_single_item(item, &out_path, &cfg) {
                    Ok(()) => succeeded += 1,
                    Err(e) => {
                        failed += 1;
                        errors.push(format!("{}: {e}", item.title));
                    }
                }
            }

            let _ = tx.send(ConvertEvent::Finished {
                succeeded,
                failed,
                output_dir: cfg.output_dir,
                errors,
            });
        });
    rx
}

fn unique_output_path(dir: &Path, filename: &str) -> Result<PathBuf> {
    unique_output_path_with_limit(dir, filename, 999)
}

fn unique_output_path_with_limit(
    dir: &Path,
    filename: &str,
    max_suffix: u32,
) -> Result<PathBuf> {
    let first = dir.join(filename);
    if !first.exists() {
        return Ok(first);
    }
    let stem = first
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("track");
    let ext = first.extension().and_then(|e| e.to_str()).unwrap_or("wav");
    for n in 2..=max_suffix {
        let cand = dir.join(format!("{stem} ({n}).{ext}"));
        if !cand.exists() {
            return Ok(cand);
        }
    }
    Err(anyhow!(
        "Too many existing output files matching '{filename}' ({max_suffix} collisions)"
    ))
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b))
        && ca == cb
    {
        return true;
    }
    if let (Some(pa), Some(na), Some(pb), Some(nb)) =
        (a.parent(), a.file_name(), b.parent(), b.file_name())
        && na == nb
        && let (Ok(cpa), Ok(cpb)) = (std::fs::canonicalize(pa), std::fs::canonicalize(pb))
    {
        return cpa == cpb;
    }
    false
}

/// RAII temporary file guard ensuring intermediate WAV files are always removed on exit or error.
struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn create_unique_wav() -> Result<(Self, File)> {
        let tmp_dir = std::env::temp_dir();
        for _ in 0..32 {
            let path = tmp_dir.join(format!(
                "txplayer_conv_{}_{:08x}.wav",
                std::process::id(),
                rand::random::<u32>()
            ));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((Self { path }, file)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("Creating temporary WAV {}", path.display()));
                }
            }
        }
        Err(anyhow!("Could not allocate unique temporary WAV file"))
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Prefixes/absolutizes a filesystem path before passing it to `ffmpeg` so filenames starting with
/// `-` or containing protocol prefixes (`http:`, `concat:`) can never be interpreted as flags or URLs.
fn ffmpeg_safe_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if let Ok(cwd) = std::env::current_dir() {
        return cwd.join(path);
    }
    Path::new(".").join(path)
}

fn convert_single_item(item: &ConvertJobItem, out_path: &Path, cfg: &ConvertConfig) -> Result<()> {
    if paths_refer_to_same_file(&item.source_path, out_path) {
        return Err(anyhow!(
            "Refusing to overwrite source file {}",
            item.source_path.display()
        ));
    }

    if cfg.format.is_pure_rust_wav() {
        let bits = if cfg.format == ConvertFormat::Wav24 {
            24
        } else {
            16
        };
        return write_pure_rust_wav(item, out_path, bits);
    }

    // For DSD / SACD .iso / raw CD .bin, decode via TxPlayer's pure-Rust decoder into a temp WAV then encode with ffmpeg
    let needs_rust_decode = is_dsd_path(&item.source_path)
        || is_raw_cd_bin(&item.source_path)
        || item
            .source_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("iso"));

    if needs_rust_decode {
        let (tmp_guard, tmp_file) = TempFileGuard::create_unique_wav()?;
        write_pure_rust_wav_to_file(item, tmp_file, 24)?;
        return run_ffmpeg_convert(&tmp_guard.path, 0.0, None, item, out_path, cfg);
    }

    run_ffmpeg_convert(
        &item.source_path,
        item.cue_start,
        item.cue_end,
        item,
        out_path,
        cfg,
    )
}

/// Pure-Rust streaming RIFF/WAVE PCM writer (16-bit or 24-bit) using TxPlayer's internal decoder.
/// Streams chunks directly into `BufWriter<File>` and backpatches RIFF/data sizes via `seek`
/// so huge hi-res tracks never buffer their entire PCM payload in RAM.
fn write_pure_rust_wav(item: &ConvertJobItem, out_path: &Path, bits_per_sample: u16) -> Result<()> {
    let file = File::create(out_path)
        .with_context(|| format!("Creating output WAV {}", out_path.display()))?;
    if let Err(err) = write_pure_rust_wav_to_file(item, file, bits_per_sample) {
        let _ = std::fs::remove_file(out_path);
        return Err(err);
    }
    Ok(())
}

fn write_wav_header(
    w: &mut BufWriter<File>,
    sample_rate: u32,
    channels: usize,
    bits_per_sample: u16,
) -> Result<()> {
    let block_align = (channels as u16) * (bits_per_sample / 8);
    let byte_rate = sample_rate.saturating_mul(block_align as u32);
    w.write_all(b"RIFF")?;
    w.write_all(&0u32.to_le_bytes())?; // placeholder RIFF size (offset 4)
    w.write_all(b"WAVE")?;
    w.write_all(b"fmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?; // PCM
    w.write_all(&(channels as u16).to_le_bytes())?;
    w.write_all(&sample_rate.to_le_bytes())?;
    w.write_all(&byte_rate.to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&bits_per_sample.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&0u32.to_le_bytes())?; // placeholder data size (offset 40)
    Ok(())
}

fn write_pure_rust_wav_to_file(
    item: &ConvertJobItem,
    file: File,
    bits_per_sample: u16,
) -> Result<()> {
    let bytes_per_sample = (bits_per_sample / 8) as u64;
    let max_data_bytes = (u32::MAX - 44) as u64;
    let mut w = BufWriter::with_capacity(64 * 1024, file);
    let mut header_written = false;
    let mut data_bytes: u64 = 0;

    let (sr, ch) = stream_decode_pcm_f32(
        &item.source_path,
        item.cue_start,
        item.cue_end,
        |sample_rate, channels, chunk| {
            if !header_written {
                write_wav_header(&mut w, sample_rate, channels, bits_per_sample)?;
                header_written = true;
            }
            let chunk_bytes = (chunk.len() as u64).saturating_mul(bytes_per_sample);
            if data_bytes.saturating_add(chunk_bytes) > max_data_bytes {
                return Err(anyhow!("Output WAV exceeds 4 GB RIFF limit"));
            }
            if bits_per_sample == 24 {
                for &s in chunk {
                    let v = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                    let b = v.to_le_bytes();
                    w.write_all(&b[0..3])?;
                }
            } else {
                for &s in chunk {
                    let v = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                    w.write_all(&v.to_le_bytes())?;
                }
            }
            data_bytes += chunk_bytes;
            Ok(())
        },
    )?;

    if !header_written {
        write_wav_header(&mut w, sr, ch, bits_per_sample)?;
    }

    let data_size = data_bytes as u32;
    let riff_size = data_size.saturating_add(36);
    w.flush()?;
    let mut inner = w.into_inner().map_err(|e| e.into_error())?;
    inner.seek(SeekFrom::Start(4))?;
    inner.write_all(&riff_size.to_le_bytes())?;
    inner.seek(SeekFrom::Start(40))?;
    inner.write_all(&data_size.to_le_bytes())?;
    inner.flush()?;
    Ok(())
}

fn run_ffmpeg_convert(
    input_path: &Path,
    cue_start: f64,
    cue_end: Option<f64>,
    item: &ConvertJobItem,
    out_path: &Path,
    cfg: &ConvertConfig,
) -> Result<()> {
    let ffmpeg_bin = crate::tagger::find_ffmpeg().unwrap_or_else(|| PathBuf::from("ffmpeg"));
    let safe_in = ffmpeg_safe_path(input_path);
    let safe_out = ffmpeg_safe_path(out_path);
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if cue_start > 0.001 {
        cmd.args(["-ss", &format!("{cue_start:.3}")]);
    }
    cmd.arg("-i").arg(&safe_in);
    if let Some(end) = cue_end
        && end > cue_start + 0.05
    {
        cmd.args(["-t", &format!("{:.3}", end - cue_start)]);
    }

    let has_cover = cfg.embed_cover
        && !matches!(cfg.format, ConvertFormat::Opus192)
        && item.cover_path.as_ref().is_some_and(|p| p.exists());
    if has_cover && let Some(ref cov) = item.cover_path {
        let safe_cov = ffmpeg_safe_path(cov);
        cmd.arg("-i").arg(&safe_cov);
        cmd.args([
            "-map",
            "0:a:0",
            "-map",
            "1:v:0",
            "-c:v",
            "mjpeg",
            "-disposition:v:0",
            "attached_pic",
        ]);
    } else {
        cmd.args(["-map", "0:a:0"]);
    }

    match cfg.format {
        ConvertFormat::Flac16 => cmd.args(["-c:a", "flac", "-sample_fmt", "s16"]),
        ConvertFormat::Flac24 => cmd.args(["-c:a", "flac", "-sample_fmt", "s32"]),
        ConvertFormat::Alac => cmd.args(["-c:a", "alac"]),
        ConvertFormat::Opus192 => cmd.args(["-c:a", "libopus", "-b:a", "192k"]),
        ConvertFormat::Aac256 => cmd.args(["-c:a", "aac", "-b:a", "256k"]),
        ConvertFormat::Mp3320 => cmd.args(["-c:a", "libmp3lame", "-b:a", "320k"]),
        ConvertFormat::Wav16 | ConvertFormat::Wav24 => unreachable!(),
    };

    let mut add_meta = |k: &str, v: &str| {
        if !v.trim().is_empty() {
            cmd.args(["-metadata", &format!("{k}={}", v.trim())]);
        }
    };
    add_meta("title", &item.title);
    add_meta("artist", &item.artist);
    add_meta("album", &item.album);
    add_meta("composer", &item.composer);
    add_meta("genre", &item.genre);
    add_meta("date", &item.year);
    if let Some(t) = item.track_number {
        cmd.args(["-metadata", &format!("track={t}")]);
    }
    if let Some(d) = item.disc_number {
        cmd.args(["-metadata", &format!("disc={d}")]);
    }

    cmd.arg(&safe_out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let output = cmd
        .output()
        .context("Running ffmpeg (install ffmpeg for FLAC/ALAC/Opus/AAC/MP3 conversion, or use WAV for zero-dependency pure Rust)")?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("ffmpeg error: {}", err.trim()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_sanitizes_output_filenames() {
        let item = ConvertJobItem {
            source_path: PathBuf::from("album.flac"),
            cue_start: 0.0,
            cue_end: Some(180.0),
            title: "Nocturne: Op. 9 / No. 2?".into(),
            artist: "Frédéric Chopin".into(),
            album: "Complete Nocturnes".into(),
            composer: "Chopin".into(),
            genre: "Classical".into(),
            year: "1995".into(),
            track_number: Some(2),
            disc_number: Some(1),
            cover_path: None,
        };
        let name = format_output_filename("{disc}-{track} {artist} - {title}", &item, "flac");
        assert_eq!(name, "1-02 Frédéric Chopin - Nocturne_ Op. 9 _ No. 2_.flac");
        assert!(!name.contains('/'));
        assert!(!name.contains(':'));
        assert!(!name.contains('?'));
    }

    #[test]
    fn guards_windows_reserved_names_and_caps_utf8_filename_bytes() {
        for reserved in ["CON", "con", "NUL", "PRN", "AUX", "COM1", "LPT9"] {
            let safe = sanitize_filename_part(reserved);
            assert!(
                !is_windows_reserved_device_name(&safe),
                "reserved name {reserved} escaped as {safe}"
            );
        }

        let item = ConvertJobItem {
            source_path: PathBuf::from("in.flac"),
            cue_start: 0.0,
            cue_end: None,
            title: "交響曲第九番ニ短調作品百二十五".repeat(12),
            artist: "Beethoven".into(),
            album: "Symphonies".into(),
            composer: "Beethoven".into(),
            genre: "Classical".into(),
            year: "1824".into(),
            track_number: Some(1),
            disc_number: Some(1),
            cover_path: None,
        };
        let name = format_output_filename("{title}", &item, "flac");
        assert!(name.ends_with(".flac"));
        assert!(
            name.len() <= MAX_FILENAME_BYTES,
            "filename exceeded 200 UTF-8 bytes: {} bytes",
            name.len()
        );
    }

    #[test]
    fn unique_output_path_handles_collisions_and_errors_when_exhausted() {
        let dir = std::env::temp_dir().join(format!(
            "txplayer_conv_unique_test_{}_{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let p1 = unique_output_path(&dir, "song.wav").unwrap();
        assert_eq!(p1, dir.join("song.wav"));
        std::fs::write(&p1, b"x").unwrap();

        let p2 = unique_output_path(&dir, "song.wav").unwrap();
        assert_eq!(p2, dir.join("song (2).wav"));
        std::fs::write(&p2, b"x").unwrap();

        let p3 = unique_output_path(&dir, "song.wav").unwrap();
        assert_eq!(p3, dir.join("song (3).wav"));
        std::fs::write(&p3, b"x").unwrap();

        let err = unique_output_path_with_limit(&dir, "song.wav", 3).unwrap_err();
        assert!(err.to_string().contains("collisions"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_wav_writer_roundtrips_16bit_and_24bit_pcm() {
        let dir = std::env::temp_dir().join(format!(
            "txplayer_conv_wav_test_{}_{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // Create a valid 16-bit stereo 48 kHz source WAV with 1024 frames of 440 Hz tone
        let src_path = dir.join("source.wav");
        let frames = 1024usize;
        let data_sz = (frames * 4) as u32;
        let mut src_bytes = Vec::with_capacity(44 + data_sz as usize);
        src_bytes.extend_from_slice(b"RIFF");
        src_bytes.extend_from_slice(&(36 + data_sz).to_le_bytes());
        src_bytes.extend_from_slice(b"WAVE");
        src_bytes.extend_from_slice(b"fmt ");
        src_bytes.extend_from_slice(&16u32.to_le_bytes());
        src_bytes.extend_from_slice(&1u16.to_le_bytes());
        src_bytes.extend_from_slice(&2u16.to_le_bytes());
        src_bytes.extend_from_slice(&48_000u32.to_le_bytes());
        src_bytes.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        src_bytes.extend_from_slice(&4u16.to_le_bytes());
        src_bytes.extend_from_slice(&16u16.to_le_bytes());
        src_bytes.extend_from_slice(b"data");
        src_bytes.extend_from_slice(&data_sz.to_le_bytes());
        for i in 0..frames {
            let s = ((std::f64::consts::TAU * 440.0 * i as f64 / 48_000.0).sin() * 16_000.0)
                .round() as i16;
            src_bytes.extend_from_slice(&s.to_le_bytes());
            src_bytes.extend_from_slice(&(-s).to_le_bytes());
        }
        std::fs::write(&src_path, &src_bytes).unwrap();

        let item = ConvertJobItem {
            source_path: src_path.clone(),
            cue_start: 0.0,
            cue_end: None,
            title: "Test".into(),
            artist: String::new(),
            album: String::new(),
            composer: String::new(),
            genre: String::new(),
            year: String::new(),
            track_number: Some(1),
            disc_number: None,
            cover_path: None,
        };

        // Refuse overwriting source file
        let cfg = ConvertConfig {
            format: ConvertFormat::Wav16,
            output_dir: dir.clone(),
            filename_template: "{title}".into(),
            embed_cover: false,
        };
        assert!(convert_single_item(&item, &src_path, &cfg).is_err());

        // Stream 16-bit and 24-bit WAV outputs and verify backpatched RIFF/data headers
        for bits in [16u16, 24u16] {
            let out = dir.join(format!("out_{bits}.wav"));
            write_pure_rust_wav(&item, &out, bits).unwrap();
            let raw = std::fs::read(&out).unwrap();
            let expected_data = (frames * 2 * (bits as usize / 8)) as u32;
            assert_eq!(&raw[0..4], b"RIFF");
            assert_eq!(u32::from_le_bytes(raw[4..8].try_into().unwrap()), expected_data + 36);
            assert_eq!(&raw[8..12], b"WAVE");
            assert_eq!(&raw[36..40], b"data");
            assert_eq!(u32::from_le_bytes(raw[40..44].try_into().unwrap()), expected_data);
            assert_eq!(raw.len(), 44 + expected_data as usize);

            // Re-decode written WAV to verify audio integrity
            let (decoded, sr, ch) = crate::audio::decode_range_pcm_f32(&out, 0.0, None).unwrap();
            assert_eq!(sr, 48_000);
            assert_eq!(ch, 2);
            assert_eq!(decoded.len(), frames * 2);
            let peak = decoded.iter().copied().fold(0.0_f32, |a, b| a.max(b.abs()));
            assert!(peak > 0.45 && peak < 0.55, "unexpected peak {peak} for {bits}-bit WAV");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
