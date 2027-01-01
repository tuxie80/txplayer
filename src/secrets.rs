//! OS-native credential storage for TxPlayer secrets using the battle-tested `keyring` crate
//! (Windows Credential Manager, macOS Keychain, Linux Secret Service).
//!
//! Secrets are marked `#[serde(default, skip_serializing)]` in config structs so:
//! 1. New saves NEVER write passwords, API secrets, or tokens in plaintext to `preferences.json`.
//! 2. Existing users upgrading from earlier versions have any legacy plaintext values in
//!    `preferences.json` transparently migrated into the OS keyring on first load, and scrubbed
//!    from `preferences.json` on the very next save.

const SERVICE_NAME: &str = "com.txplayer.player";

pub const KEY_SUBSONIC_PASSWORD: &str = "subsonic_password";
pub const KEY_LISTENBRAINZ_TOKEN: &str = "listenbrainz_token";
pub const KEY_LASTFM_API_SECRET: &str = "lastfm_api_secret";
pub const KEY_LASTFM_SESSION_KEY: &str = "lastfm_session_key";
pub const KEY_ACOUSTID_API_KEY: &str = "acoustid_api_key";

/// Reads a secret from the OS keyring. Returns `None` if absent or if the keyring backend
/// is unavailable (e.g., headless CI / minimal Linux without a Secret Service daemon).
pub fn load_secret(account: &str) -> Option<String> {
    let entry = keyring::Entry::new(SERVICE_NAME, account).ok()?;
    match entry.get_password() {
        Ok(val) if !val.is_empty() => Some(val),
        Ok(_) => None,
        Err(keyring::Error::NoEntry) => None,
        Err(e) => {
            crate::debug_log::warn(format!("Keyring read skipped for '{account}': {e}"));
            None
        }
    }
}

/// Persists (or deletes when empty) a secret in the OS keyring.
pub fn save_secret(account: &str, value: &str) {
    let Ok(entry) = keyring::Entry::new(SERVICE_NAME, account) else {
        return;
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => {
                crate::debug_log::warn(format!("Keyring delete skipped for '{account}': {e}"));
            }
        }
    } else if let Err(e) = entry.set_password(trimmed) {
        crate::debug_log::warn(format!("Keyring write failed for '{account}': {e}"));
    }
}

/// Hydrates a secret field from the OS keyring, or migrates a legacy plaintext value into the
/// keyring if present. Returns `true` if a legacy plaintext secret was migrated (so the caller
/// can immediately rewrite `preferences.json` to scrub plaintext credentials from disk).
pub fn hydrate_or_migrate(account: &str, field: &mut String) -> bool {
    if !field.trim().is_empty() {
        save_secret(account, field);
        return true;
    }
    if let Some(stored) = load_secret(account) {
        *field = stored;
    }
    false
}
