use std::path::{Path, PathBuf};

const MAX_LYRICS_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct LyricLine {
    /// Timestamp in seconds (None for plain unsynchronized lyrics).
    pub time_secs: Option<f64>,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct TrackLyrics {
    pub lines: Vec<LyricLine>,
    pub synced: bool,
    pub source_label: String,
}

impl TrackLyrics {
    /// Returns the index of the active lyric line for the current playback position.
    pub fn active_index(&self, position_secs: f64) -> Option<usize> {
        if !self.synced || self.lines.is_empty() || !position_secs.is_finite() {
            return None;
        }
        let mut active = None;
        for (i, line) in self.lines.iter().enumerate() {
            if let Some(t) = line.time_secs {
                if t <= position_secs + 0.08 {
                    active = Some(i);
                } else {
                    break;
                }
            }
        }
        active
    }
}

fn find_sidecar_lyrics_candidates(audio_path: &Path) -> Vec<(PathBuf, &'static str)> {
    let mut out = Vec::new();
    let mut push_unique = |p: PathBuf, label: &'static str| {
        if !out.iter().any(|(existing, _)| existing == &p) {
            out.push((p, label));
        }
    };

    for (ext, label) in [
        ("lrc", "Sidecar .lrc"),
        ("LRC", "Sidecar .lrc"),
        ("txt", "Sidecar .txt"),
        ("TXT", "Sidecar .txt"),
    ] {
        let candidate = audio_path.with_extension(ext);
        if candidate.is_file() {
            push_unique(candidate, label);
        }
    }

    // Case-insensitive sidecar lookup in the track's directory (handles mixed-case stems/extensions on Linux)
    if let (Some(dir), Some(stem)) = (
        audio_path.parent(),
        audio_path.file_stem().and_then(|s| s.to_str()),
    ) && let Ok(entries) = std::fs::read_dir(dir)
    {
        let mut lrc_matches = Vec::new();
        let mut txt_matches = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(p_stem) = p.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !p_stem.eq_ignore_ascii_case(stem) {
                continue;
            }
            let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if ext.eq_ignore_ascii_case("lrc") {
                lrc_matches.push(p);
            } else if ext.eq_ignore_ascii_case("txt") {
                txt_matches.push(p);
            }
        }
        lrc_matches.sort();
        txt_matches.sort();
        for p in lrc_matches {
            push_unique(p, "Sidecar .lrc");
        }
        for p in txt_matches {
            push_unique(p, "Sidecar .txt");
        }
    }

    out
}

/// Loads lyrics for a track: checks sidecar `.lrc` / `.txt` next to the audio file first,
/// then falls back to embedded lyrics tags if present.
pub fn load_lyrics_for_track(audio_path: &Path, embedded: Option<&str>) -> Option<TrackLyrics> {
    // 1) Sidecar `.lrc` / `.txt` (case-insensitive stem & extension match, capped at 2 MiB)
    for (sidecar_path, label) in find_sidecar_lyrics_candidates(audio_path) {
        let Ok(meta) = std::fs::metadata(&sidecar_path) else {
            continue;
        };
        if meta.len() > MAX_LYRICS_BYTES {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&sidecar_path) {
            let text = String::from_utf8_lossy(&bytes);
            let parsed = parse_lrc_or_plain(&text, label);
            if !parsed.lines.is_empty() {
                return Some(parsed);
            }
        }
    }

    // 2) Embedded audio metadata lyrics
    if let Some(raw) = embedded
        && !raw.trim().is_empty()
    {
        let parsed = parse_lrc_or_plain(raw, "Embedded Tag");
        if !parsed.lines.is_empty() {
            return Some(parsed);
        }
    }

    None
}

fn is_lrc_metadata_tag(inside: &str) -> bool {
    let Some((prefix, _)) = inside.split_once(':') else {
        return false;
    };
    let tag = prefix.trim();
    [
        "ar", "ti", "al", "by", "au", "re", "ve", "length", "offset",
    ]
    .iter()
    .any(|known| tag.eq_ignore_ascii_case(known))
}

/// Parses either timestamped LRC (`[mm:ss.xx]`, supports multiple timestamps per line and `[offset:ms]`)
/// or plain unsynchronized lyrics.
pub fn parse_lrc_or_plain(input: &str, source_label: &str) -> TrackLyrics {
    let text = input.trim_start_matches('\u{feff}');
    let mut offset_secs = 0.0_f64;
    let mut timed: Vec<LyricLine> = Vec::new();
    let mut plain: Vec<LyricLine> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Check [offset:...] metadata tag (case-insensitive, finite only)
        if line.len() > 8
            && line.as_bytes()[0] == b'['
            && line.get(1..8).is_some_and(|p| p.eq_ignore_ascii_case("offset:"))
            && let Some(end) = line[8..].find(']')
        {
            if let Ok(ms) = line[8..8 + end].trim().parse::<f64>()
                && ms.is_finite()
            {
                offset_secs = ms / 1000.0;
            }
            continue;
        }

        // Parse leading [mm:ss.xx] timestamps
        let mut cursor = line;
        let mut times: Vec<f64> = Vec::new();
        while cursor.starts_with('[') {
            let Some(close) = cursor.find(']') else {
                break;
            };
            let inside = &cursor[1..close];
            if let Some(t) = parse_lrc_timestamp(inside) {
                times.push(t);
                cursor = &cursor[close + 1..];
            } else {
                // Skip whitelisted LRC metadata tags like [ar:...], [ti:...], [al:...],
                // while preserving legitimate lyric markers such as [Chorus: All].
                if is_lrc_metadata_tag(inside) {
                    cursor = &cursor[close + 1..];
                    continue;
                }
                break;
            }
        }

        let lyric_text = cursor.trim().to_string();
        if !times.is_empty() {
            for t in times {
                timed.push(LyricLine {
                    time_secs: Some((t + offset_secs).max(0.0)),
                    text: if lyric_text.is_empty() {
                        "♪".to_string()
                    } else {
                        lyric_text.clone()
                    },
                });
            }
        } else if !lyric_text.is_empty() {
            plain.push(LyricLine {
                time_secs: None,
                text: lyric_text,
            });
        }
    }

    if !timed.is_empty() {
        timed.sort_by(|a, b| {
            a.time_secs
                .unwrap_or(0.0)
                .total_cmp(&b.time_secs.unwrap_or(0.0))
        });
        TrackLyrics {
            lines: timed,
            synced: true,
            source_label: source_label.to_string(),
        }
    } else {
        TrackLyrics {
            lines: plain,
            synced: false,
            source_label: source_label.to_string(),
        }
    }
}

fn parse_lrc_timestamp(s: &str) -> Option<f64> {
    let (m_str, rest) = s.trim().split_once(':')?;
    let mins: f64 = m_str.trim().parse().ok()?;
    let secs: f64 = rest.trim().parse().ok()?;
    if !mins.is_finite() || !secs.is_finite() || mins < 0.0 || secs < 0.0 {
        return None;
    }
    let total = mins * 60.0 + secs;
    total.is_finite().then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_synced_lrc_and_tracks_active_line() {
        let lrc = "[ar:Artist]\n[00:05.50]First line\n[00:12.00][00:30.25]Chorus line\n";
        let parsed = parse_lrc_or_plain(lrc, "test");
        assert!(parsed.synced);
        assert_eq!(parsed.lines.len(), 3);
        assert_eq!(parsed.active_index(4.0), None);
        assert_eq!(parsed.active_index(6.0), Some(0));
        assert_eq!(parsed.active_index(12.5), Some(1));
        assert_eq!(parsed.active_index(31.0), Some(2));
        assert_eq!(parsed.lines[2].text, "Chorus line");
    }

    #[test]
    fn preserves_chorus_markers_and_ignores_non_finite_offset() {
        let lrc = "[ti:Test]\n[offset:NaN]\n[00:05.00][Chorus: All]\n[OFFSET:500]\n[00:10.00]Second line\n";
        let parsed = parse_lrc_or_plain(lrc, "test");
        assert!(parsed.synced);
        assert_eq!(parsed.lines.len(), 2);
        assert_eq!(parsed.lines[0].text, "[Chorus: All]");
        assert!((parsed.lines[0].time_secs.unwrap() - 5.0).abs() < 1e-6);
        assert_eq!(parsed.lines[1].text, "Second line");
        assert!((parsed.lines[1].time_secs.unwrap() - 10.5).abs() < 1e-6);

        let plain = parse_lrc_or_plain("[ar:Artist]\n[Chorus: All]\nSing along\n", "plain");
        assert!(!plain.synced);
        assert_eq!(plain.lines.len(), 2);
        assert_eq!(plain.lines[0].text, "[Chorus: All]");
        assert!(parse_lrc_timestamp("inf:00").is_none());
        assert!(parse_lrc_timestamp("00:NaN").is_none());
    }
}
