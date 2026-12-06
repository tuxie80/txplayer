//! Batch Audio Converter & CUE / Album Splitter.
//!
//! - **Pure-Rust WAV export** (`16-bit` & `24-bit` PCM): works directly on FLAC, ALAC, WAV, AIFF,
//!   DSD (`.dsf`/`.dff`), SACD `.iso`, raw CD `.bin`, CUE slices, WavPack, Monkey's Audio & Opus
//!   with zero external tools.
//! - **Lossless & Portable `ffmpeg` export** (`FLAC 16/24-bit`, `ALAC`, `Opus 192k`, `AAC 256k`,
//!   `MP3 320k`): preserves full classical metadata tags, embeds cover artwork, and splits
//!   single-file CUE / CD-image albums cleanly into individual tagged tracks.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, unbounded};
use serde::{Deserialize, Serialize};

use crate::audio::decode_range_pcm_f32;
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

fn sanitize_filename_part(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => ' ',
            other => other,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "Track".into()
    } else {
        trimmed.to_string()
    }
}

/// Formats an output filename from a template (`{track}`, `{disc}`, `{title}`, `{artist}`, `{album}`).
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
    let stem = tpl
        .replace("{track}", &track_s)
        .replace("{disc}", &disc_s)
        .replace("{title}", &sanitize_filename_part(&item.title))
        .replace("{artist}", &sanitize_filename_part(&item.artist))
        .replace("{album}", &sanitize_filename_part(&item.album));
    format!("{}.{ext}", sanitize_filename_part(&stem))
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
                let out_path = unique_output_path(&cfg.output_dir, &fname);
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

fn unique_output_path(dir: &Path, filename: &str) -> PathBuf {
    let first = dir.join(filename);
    if !first.exists() {
        return first;
    }
    let stem = first
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("track");
    let ext = first.extension().and_then(|e| e.to_str()).unwrap_or("wav");
    for n in 2..=999 {
        let cand = dir.join(format!("{stem} ({n}).{ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    first
}

fn convert_single_item(item: &ConvertJobItem, out_path: &Path, cfg: &ConvertConfig) -> Result<()> {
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
        let tmp_wav = std::env::temp_dir().join(format!(
            "txplayer_conv_{}_{}.wav",
            std::process::id(),
            rand::random::<u32>()
        ));
        write_pure_rust_wav(item, &tmp_wav, 24)?;
        let res = run_ffmpeg_convert(&tmp_wav, 0.0, None, item, out_path, cfg);
        let _ = std::fs::remove_file(&tmp_wav);
        return res;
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

/// Pure-Rust RIFF/WAVE PCM writer (16-bit or 24-bit) using TxPlayer's internal decoder.
fn write_pure_rust_wav(item: &ConvertJobItem, out_path: &Path, bits_per_sample: u16) -> Result<()> {
    let (pcm, sample_rate, channels) =
        decode_range_pcm_f32(&item.source_path, item.cue_start, item.cue_end)?;
    let bytes_per_sample = (bits_per_sample / 8) as u32;
    let data_bytes = (pcm.len() as u64) * bytes_per_sample as u64;
    if data_bytes > u32::MAX as u64 - 44 {
        return Err(anyhow!("Output WAV exceeds 4 GB RIFF limit"));
    }
    let data_size = data_bytes as u32;
    let riff_size = data_size.saturating_add(36);
    let block_align = (channels as u16) * (bits_per_sample / 8);
    let byte_rate = sample_rate * block_align as u32;

    let file = File::create(out_path)
        .with_context(|| format!("Creating output WAV {}", out_path.display()))?;
    let mut w = BufWriter::with_capacity(64 * 1024, file);

    w.write_all(b"RIFF")?;
    w.write_all(&riff_size.to_le_bytes())?;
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
    w.write_all(&data_size.to_le_bytes())?;

    if bits_per_sample == 24 {
        for &s in &pcm {
            let v = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
            let b = v.to_le_bytes();
            w.write_all(&b[0..3])?;
        }
    } else {
        for &s in &pcm {
            let v = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
            w.write_all(&v.to_le_bytes())?;
        }
    }
    w.flush()?;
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
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if cue_start > 0.001 {
        cmd.args(["-ss", &format!("{cue_start:.3}")]);
    }
    cmd.arg("-i").arg(input_path);
    if let Some(end) = cue_end
        && end > cue_start + 0.05
    {
        cmd.args(["-t", &format!("{:.3}", end - cue_start)]);
    }

    let has_cover = cfg.embed_cover
        && !matches!(cfg.format, ConvertFormat::Opus192)
        && item.cover_path.as_ref().is_some_and(|p| p.exists());
    if has_cover && let Some(ref cov) = item.cover_path {
        cmd.arg("-i").arg(cov);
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

    cmd.arg(out_path)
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
}
