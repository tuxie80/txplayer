//! Opt-in ListenBrainz & Last.fm Scrobbling Worker (100% off by default).
//!
//! Runs on a dedicated non-blocking background thread using TxPlayer's pure-Rust HTTPS client
//! (`native-tls` + `md5_hex`), submitting `playing_now` and completed listens (>=50% or 4 min).

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Sender, bounded};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::stream_source::{http_post_body, md5_hex};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScrobbleConfig {
    #[serde(default)]
    pub listenbrainz_enabled: bool,
    /// Stored in OS Keyring (`src/secrets.rs`); `skip_serializing` prevents plaintext disk writes
    /// while `default` transparently migrates legacy `preferences.json` values on first load.
    #[serde(default, skip_serializing)]
    pub listenbrainz_token: String,
    #[serde(default)]
    pub lastfm_enabled: bool,
    #[serde(default)]
    pub lastfm_api_key: String,
    #[serde(default, skip_serializing)]
    pub lastfm_api_secret: String,
    #[serde(default, skip_serializing)]
    pub lastfm_session_key: String,
}

impl ScrobbleConfig {
    pub fn any_enabled(&self) -> bool {
        (self.listenbrainz_enabled && !self.listenbrainz_token.trim().is_empty())
            || (self.lastfm_enabled
                && !self.lastfm_api_key.trim().is_empty()
                && !self.lastfm_api_secret.trim().is_empty()
                && !self.lastfm_session_key.trim().is_empty())
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScrobbleStatus {
    pub scrobbled_count: u64,
    pub last_event: Option<String>,
    pub last_error: Option<String>,
}

enum ScrobbleMsg {
    UpdateConfig(ScrobbleConfig),
    NowPlaying {
        title: String,
        artist: String,
        album: String,
        duration_secs: Option<f64>,
    },
    Scrobble {
        title: String,
        artist: String,
        album: String,
        duration_secs: Option<f64>,
        started_unix: u64,
    },
}

pub struct ScrobbleWorker {
    tx: Sender<ScrobbleMsg>,
    status: Arc<Mutex<ScrobbleStatus>>,
}

impl ScrobbleWorker {
    pub fn spawn(initial: ScrobbleConfig) -> Self {
        let (tx, rx) = bounded::<ScrobbleMsg>(64);
        let status = Arc::new(Mutex::new(ScrobbleStatus::default()));
        let t_status = Arc::clone(&status);

        let _ = thread::Builder::new()
            .name("txplayer-scrobbler".into())
            .spawn(move || {
                let mut cfg = initial;
                while let Ok(msg) = rx.recv() {
                    match msg {
                        ScrobbleMsg::UpdateConfig(new_cfg) => {
                            cfg = new_cfg;
                        }
                        ScrobbleMsg::NowPlaying {
                            title,
                            artist,
                            album,
                            duration_secs,
                        } => {
                            if !cfg.any_enabled() || title.trim().is_empty() || artist.trim().is_empty() {
                                continue;
                            }
                            let lb_token = sanitize_header_token(&cfg.listenbrainz_token);
                            if cfg.listenbrainz_enabled && !lb_token.is_empty() {
                                let payload = build_listenbrainz_payload(
                                    true,
                                    &title,
                                    &artist,
                                    &album,
                                    duration_secs,
                                    None,
                                );
                                let auth = format!("Token {lb_token}");
                                if let Err(e) = http_post_body(
                                    "https://api.listenbrainz.org/1/submit-listens",
                                    "application/json",
                                    &[("Authorization", &auth)],
                                    payload.as_bytes(),
                                    Duration::from_secs(6),
                                )
                                .and_then(|(code, body)| {
                                    if (200..300).contains(&code) {
                                        Ok(())
                                    } else {
                                        Err(anyhow::anyhow!("ListenBrainz HTTP {code}: {body}"))
                                    }
                                }) {
                                    record_err(&t_status, e.to_string());
                                }
                            }
                            if cfg.lastfm_enabled
                                && !cfg.lastfm_api_key.trim().is_empty()
                                && !cfg.lastfm_api_secret.trim().is_empty()
                                && !cfg.lastfm_session_key.trim().is_empty()
                            {
                                let dur_s = duration_secs.map(|d| (d.round() as u64).to_string());
                                let mut params: Vec<(&str, &str)> = vec![
                                    ("api_key", cfg.lastfm_api_key.trim()),
                                    ("artist", artist.trim()),
                                    ("method", "track.updateNowPlaying"),
                                    ("sk", cfg.lastfm_session_key.trim()),
                                    ("track", title.trim()),
                                ];
                                if !album.trim().is_empty() {
                                    params.push(("album", album.trim()));
                                }
                                if let Some(ref ds) = dur_s {
                                    params.push(("duration", ds.as_str()));
                                }
                                let body = build_lastfm_form_body(&params, cfg.lastfm_api_secret.trim());
                                match http_post_body(
                                    "https://ws.audioscrobbler.com/2.0/",
                                    "application/x-www-form-urlencoded",
                                    &[],
                                    body.as_bytes(),
                                    Duration::from_secs(6),
                                ) {
                                    Ok((code, b)) => {
                                        if let Err(err) = check_lastfm_response(code, &b) {
                                            record_err(&t_status, err);
                                        }
                                    }
                                    Err(e) => record_err(&t_status, e.to_string()),
                                }
                            }
                        }
                        ScrobbleMsg::Scrobble {
                            title,
                            artist,
                            album,
                            duration_secs,
                            started_unix,
                        } => {
                            if !cfg.any_enabled() || title.trim().is_empty() || artist.trim().is_empty() {
                                continue;
                            }
                            let mut any_ok = false;
                            let lb_token = sanitize_header_token(&cfg.listenbrainz_token);
                            if cfg.listenbrainz_enabled && !lb_token.is_empty() {
                                let payload = build_listenbrainz_payload(
                                    false,
                                    &title,
                                    &artist,
                                    &album,
                                    duration_secs,
                                    Some(started_unix),
                                );
                                let auth = format!("Token {lb_token}");
                                match http_post_body(
                                    "https://api.listenbrainz.org/1/submit-listens",
                                    "application/json",
                                    &[("Authorization", &auth)],
                                    payload.as_bytes(),
                                    Duration::from_secs(6),
                                ) {
                                    Ok((code, _)) if (200..300).contains(&code) => any_ok = true,
                                    Ok((code, b)) => {
                                        record_err(&t_status, format!("ListenBrainz HTTP {code}: {b}"));
                                    }
                                    Err(e) => record_err(&t_status, e.to_string()),
                                }
                            }
                            if cfg.lastfm_enabled
                                && !cfg.lastfm_api_key.trim().is_empty()
                                && !cfg.lastfm_api_secret.trim().is_empty()
                                && !cfg.lastfm_session_key.trim().is_empty()
                            {
                                let ts_s = started_unix.to_string();
                                let mut params: Vec<(&str, &str)> = vec![
                                    ("api_key", cfg.lastfm_api_key.trim()),
                                    ("artist", artist.trim()),
                                    ("method", "track.scrobble"),
                                    ("sk", cfg.lastfm_session_key.trim()),
                                    ("timestamp", ts_s.as_str()),
                                    ("track", title.trim()),
                                ];
                                if !album.trim().is_empty() {
                                    params.push(("album", album.trim()));
                                }
                                let body = build_lastfm_form_body(&params, cfg.lastfm_api_secret.trim());
                                match http_post_body(
                                    "https://ws.audioscrobbler.com/2.0/",
                                    "application/x-www-form-urlencoded",
                                    &[],
                                    body.as_bytes(),
                                    Duration::from_secs(6),
                                ) {
                                    Ok((code, b)) => match check_lastfm_response(code, &b) {
                                        Ok(()) => any_ok = true,
                                        Err(err) => record_err(&t_status, err),
                                    },
                                    Err(e) => record_err(&t_status, e.to_string()),
                                }
                            }
                            if any_ok && let Ok(mut st) = t_status.lock() {
                                st.scrobbled_count += 1;
                                st.last_event = Some(format!("{artist} — {title}"));
                                st.last_error = None;
                            }
                        }
                    }
                }
            });

        Self { tx, status }
    }

    pub fn update_config(&self, cfg: ScrobbleConfig) {
        let _ = self.tx.try_send(ScrobbleMsg::UpdateConfig(cfg));
    }

    pub fn notify_now_playing(
        &self,
        title: String,
        artist: String,
        album: String,
        duration_secs: Option<f64>,
    ) {
        let _ = self.tx.try_send(ScrobbleMsg::NowPlaying {
            title,
            artist,
            album,
            duration_secs,
        });
    }

    pub fn notify_scrobble(
        &self,
        title: String,
        artist: String,
        album: String,
        duration_secs: Option<f64>,
    ) {
        let started_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = self.tx.try_send(ScrobbleMsg::Scrobble {
            title,
            artist,
            album,
            duration_secs,
            started_unix,
        });
    }

    pub fn status(&self) -> ScrobbleStatus {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

fn record_err(status: &Arc<Mutex<ScrobbleStatus>>, err: String) {
    if let Ok(mut st) = status.lock() {
        st.last_error = Some(err);
    }
}

fn sanitize_header_token(token: &str) -> String {
    token
        .trim()
        .chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect()
}

/// Validates a Last.fm API 2.0 response, catching both non-2xx HTTP statuses and
/// HTTP 200 JSON error envelopes (`{"error": 9, "message": "Invalid session key"}`).
fn check_lastfm_response(code: u16, body: &str) -> Result<(), String> {
    if !(200..300).contains(&code) {
        return Err(format!("Last.fm HTTP {code}: {body}"));
    }
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(body)
        && let Some(err_code) = json.get("error")
    {
        let msg = json
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("API error");
        return Err(format!("Last.fm API error {err_code}: {msg}"));
    }
    Ok(())
}

/// Builds a ListenBrainz API v1 JSON payload (`playing_now` or `single`).
pub fn build_listenbrainz_payload(
    playing_now: bool,
    title: &str,
    artist: &str,
    album: &str,
    duration_secs: Option<f64>,
    listened_at: Option<u64>,
) -> String {
    let mut additional = json!({
        "media_player": "TxPlayer",
        "submission_client": "TxPlayer",
    });
    if let Some(d) = duration_secs.filter(|d| *d > 0.0) {
        additional["duration_ms"] = json!((d * 1000.0).round() as u64);
    }
    let mut track_meta = json!({
        "artist_name": artist,
        "track_name": title,
        "additional_info": additional,
    });
    if !album.trim().is_empty() {
        track_meta["release_name"] = json!(album);
    }
    let item = if playing_now {
        json!({ "track_metadata": track_meta })
    } else {
        json!({
            "listened_at": listened_at.unwrap_or(0),
            "track_metadata": track_meta,
        })
    };
    json!({
        "listen_type": if playing_now { "playing_now" } else { "single" },
        "payload": [item],
    })
    .to_string()
}

/// Computes the official Last.fm `api_sig` (`md5(sorted_kv_pairs + secret)`).
pub fn build_lastfm_api_sig(params: &[(&str, &str)], secret: &str) -> String {
    let mut sorted: Vec<(&str, &str)> = params.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut concat = String::new();
    for (k, v) in sorted {
        concat.push_str(k);
        concat.push_str(v);
    }
    concat.push_str(secret);
    md5_hex(concat.as_bytes())
}

fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn build_lastfm_form_body(params: &[(&str, &str)], secret: &str) -> String {
    let sig = build_lastfm_api_sig(params, secret);
    let mut parts: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
        .collect();
    parts.push(format!("api_sig={sig}"));
    parts.push("format=json".into());
    parts.join("&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listenbrainz_payload_contains_expected_fields() {
        let json_s = build_listenbrainz_payload(
            false,
            "Kind of Blue",
            "Miles Davis",
            "Kind of Blue",
            Some(562.0),
            Some(1_700_000_000),
        );
        let v: serde_json::Value = serde_json::from_str(&json_s).unwrap();
        assert_eq!(v["listen_type"], "single");
        assert_eq!(v["payload"][0]["listened_at"], 1_700_000_000);
        assert_eq!(v["payload"][0]["track_metadata"]["artist_name"], "Miles Davis");
        assert_eq!(v["payload"][0]["track_metadata"]["release_name"], "Kind of Blue");
    }

    #[test]
    fn lastfm_api_sig_sorts_parameters_deterministically() {
        let s1 = build_lastfm_api_sig(
            &[("track", "So What"), ("artist", "Miles Davis"), ("method", "track.scrobble")],
            "mysecret",
        );
        let s2 = build_lastfm_api_sig(
            &[("method", "track.scrobble"), ("track", "So What"), ("artist", "Miles Davis")],
            "mysecret",
        );
        assert_eq!(s1, s2);
        assert_eq!(s1.len(), 32);
    }

    #[test]
    fn lastfm_http_200_json_error_is_detected_as_failure() {
        let err = check_lastfm_response(
            200,
            r#"{"error": 9, "message": "Invalid session key - Please re-authenticate"}"#,
        )
        .expect_err("HTTP 200 JSON error must be rejected");
        assert!(err.contains("9"));
        assert!(err.contains("Invalid session key"));

        assert!(check_lastfm_response(200, r#"{"scrobbles":{"@attr":{"accepted":1}}}"#).is_ok());
        assert!(check_lastfm_response(503, "Service Unavailable").is_err());
    }

    #[test]
    fn listenbrainz_token_strips_crlf_characters() {
        assert_eq!(
            sanitize_header_token("  abc123\r\nX-Injected: evil\n"),
            "abc123X-Injected: evil"
        );
    }
}
