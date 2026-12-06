use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::metadata::Track;

/// Exports a list of tracks to an extended `.m3u8` (UTF-8) or `.pls` playlist file.
pub fn export_playlist(dest: &Path, tracks: &[&Track]) -> Result<()> {
    let ext = dest
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("m3u8")
        .to_ascii_lowercase();

    let content = if ext == "pls" {
        format_pls(tracks)
    } else {
        format_m3u8(tracks)
    };
    std::fs::write(dest, content)
        .with_context(|| format!("Writing playlist to {}", dest.display()))
}

/// Parses an `.m3u`, `.m3u8`, or `.pls` file into resolved audio file paths.
pub fn import_playlist_paths(src: &Path) -> Result<Vec<PathBuf>> {
    let raw = std::fs::read(src).with_context(|| format!("Reading playlist {}", src.display()))?;
    let text = String::from_utf8_lossy(&raw);
    let base_dir = src.parent().unwrap_or_else(|| Path::new("."));
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let raw_entries = if ext == "pls" || text.trim_start().starts_with("[playlist]") {
        parse_pls_entries(&text)
    } else {
        parse_m3u_entries(&text)
    };

    let mut out = Vec::with_capacity(raw_entries.len());
    for entry in raw_entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() || trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            continue;
        }
        let cleaned = decode_playlist_entry_path(trimmed);
        let candidate = PathBuf::from(&cleaned);
        let resolved = if candidate.is_absolute() {
            candidate
        } else {
            base_dir.join(candidate)
        };
        if resolved.exists() {
            out.push(resolved);
            continue;
        }
        // Fallback for Windows-authored playlists with backslash separators on Unix/Linux
        #[cfg(unix)]
        if cleaned.contains('\\') {
            let unix_rel = cleaned.replace('\\', "/");
            let alt = PathBuf::from(&unix_rel);
            let alt_resolved = if alt.is_absolute() {
                alt
            } else {
                base_dir.join(alt)
            };
            if alt_resolved.exists() {
                out.push(alt_resolved);
            }
        }
    }
    Ok(out)
}

fn decode_playlist_entry_path(entry: &str) -> String {
    if let Some(rest) = entry.strip_prefix("file://") {
        let stripped = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode_uri(stripped);
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3 && bytes[0] == b'/' && bytes[2] == b':' {
            decoded[1..].to_string()
        } else {
            decoded
        }
    } else {
        entry.to_string()
    }
}

fn percent_decode_uri(input: &str) -> String {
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

/// Extracts `http://` and `https://` Internet Radio stream URLs from an `.m3u`, `.m3u8`, or `.pls` file.
pub fn import_playlist_urls(src: &Path) -> Result<Vec<String>> {
    let raw = std::fs::read(src).with_context(|| format!("Reading playlist {}", src.display()))?;
    let text = String::from_utf8_lossy(&raw);
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw_entries = if ext == "pls" || text.trim_start().starts_with("[playlist]") {
        parse_pls_entries(&text)
    } else {
        parse_m3u_entries(&text)
    };
    Ok(raw_entries
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .collect())
}

pub fn format_m3u8(tracks: &[&Track]) -> String {
    let mut out = String::from("#EXTM3U\n");
    for t in tracks {
        let secs = t.duration.map(|d| d.round() as i64).unwrap_or(-1);
        out.push_str(&format!("#EXTINF:{secs},{} - {}\n", t.artist, t.title));
        out.push_str(&format!("{}\n", t.path.display()));
    }
    out
}

pub fn format_pls(tracks: &[&Track]) -> String {
    let mut out = String::from("[playlist]\n");
    for (idx, t) in tracks.iter().enumerate() {
        let n = idx + 1;
        let secs = t.duration.map(|d| d.round() as i64).unwrap_or(-1);
        out.push_str(&format!("File{n}={}\n", t.path.display()));
        out.push_str(&format!("Title{n}={} - {}\n", t.artist, t.title));
        out.push_str(&format!("Length{n}={secs}\n"));
    }
    out.push_str(&format!("NumberOfEntries={}\nVersion=2\n", tracks.len()));
    out
}

pub fn parse_m3u_entries(text: &str) -> Vec<String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

pub fn parse_pls_entries(text: &str) -> Vec<String> {
    let mut numbered: Vec<(usize, String)> = Vec::new();
    for raw in text.trim_start_matches('\u{feff}').lines() {
        let line = raw.trim();
        if let Some((k, v)) = line.split_once('=') {
            let kl = k.trim().to_ascii_lowercase();
            if let Some(num_str) = kl.strip_prefix("file")
                && let Ok(idx) = num_str.parse::<usize>()
            {
                numbered.push((idx, v.trim().to_string()));
            }
        }
    }
    numbered.sort_by_key(|(idx, _)| *idx);
    numbered.into_iter().map(|(_, path)| path).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_m3u_and_pls_formats() {
        let m3u = "#EXTM3U\n#EXTINF:240,Chopin - Nocturne\n/music/nocturne.flac\n\nrelative/prelude.mp3\n";
        assert_eq!(
            parse_m3u_entries(m3u),
            vec!["/music/nocturne.flac", "relative/prelude.mp3"]
        );

        let pls = "[playlist]\nFile2=/b.flac\nTitle2=B\nFile1=/a.flac\nTitle1=A\nNumberOfEntries=2\nVersion=2\n";
        assert_eq!(parse_pls_entries(pls), vec!["/a.flac", "/b.flac"]);
    }
}
