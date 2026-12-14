//! Recover a complete claude.ai cookie jar from a local Chromium-family profile.
//!
//! A bare `sessionKey` validates and answers exactly one completion, then
//! claude.ai returns a generic 429 because the request lacks the browser's
//! Cloudflare state (`cf_clearance`) and session variants (`sessionKeyV3`).
//! Those values cannot be derived from the session key, but they are already on
//! disk in the browser that owns that same session.
//!
//! This module finds the profile whose `sessionKey` exactly matches the stored
//! one, decrypts Chromium's cookie database, and returns the full cookie header.
//! Only the matching profile is used, so a second Claude account in another
//! browser can never be imported by accident.
//!
//! The browser's 28-day `Expires` on `sessionKey` is a local storage limit, not
//! a server lifetime, so an expired row is still a valid token. Session cookies
//! are therefore read even after their browser timestamp; only the genuinely
//! short-lived Cloudflare cookies are age-filtered.

use aes::Aes128;
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

type Aes128CbcDec = cbc::Decryptor<Aes128>;

/// Keyring entry names used by the browsers we support. Wrong entries simply
/// fail decryption, so trying the whole list is safe.
const KEYRING_APPS: &[&str] = &[
    "brave",
    "chromium",
    "chrome",
    "google-chrome",
    "Brave-Browser",
    "Claude",
];

struct StoredCookie {
    host: String,
    name: String,
    encrypted: Vec<u8>,
    plain: String,
    expires: i64,
}

/// Find the full cookie header for `session_key`, if a local browser profile
/// owns that exact session.
pub fn find_full_cookie(session_key: &str) -> Option<String> {
    if session_key.is_empty() {
        return None;
    }
    for database in cookie_databases() {
        if let Some(cookie) = read_profile(&database, session_key) {
            tracing::info!(
                profile = %database.display(),
                "completed bare session with the browser's Cloudflare cookies"
            );
            return Some(cookie);
        }
    }
    None
}

/// Read the full claude.ai cookie header from a specific Chromium profile
/// directory (the one we opened for an interactive login).
///
/// `session_key` is `None` for the login profile: the user is signing in right
/// now, so there is no previously stored key to match. The jar is only returned
/// once it contains a `sessionKey` and Cloudflare's `cf_clearance`; with
/// `require_web_state`, `sessionKeyV3` must be present too.
pub fn read_profile_cookie(
    profile_dir: &Path,
    session_key: Option<&str>,
    require_web_state: bool,
) -> Option<String> {
    for directory in ["Default/Network/Cookies", "Default/Cookies", "Cookies"] {
        let database = profile_dir.join(directory);
        if !database.is_file() {
            continue;
        }
        let Some(rows) = load_rows(&database) else {
            continue;
        };
        for password in keyring_passwords() {
            if let Some(cookie) = matching_jar(&rows, password, session_key, require_web_state) {
                return Some(cookie);
            }
        }
    }
    None
}

/// Every distinct claude.ai cookie jar found in a local Chromium-family
/// profile. Used by the session guardian to adopt a fresh login for an account
/// the user already added, without touching a different account's cookies.
pub fn all_profile_cookies() -> Vec<(PathBuf, String)> {
    let mut jars = Vec::new();
    let mut seen = HashSet::new();
    for database in cookie_databases() {
        let Some(rows) = load_rows(&database) else {
            continue;
        };
        for password in keyring_passwords() {
            // Only adopt a jar that has the web app's session variant, not just
            // the desktop app's cookies: `sessionKeyV3` is part of what keeps a
            // session usable for repeated completions.
            if let Some(cookie) = matching_jar(&rows, password, None, true) {
                if seen.insert(cookie.clone()) {
                    jars.push((database.clone(), cookie));
                }
                break;
            }
        }
    }
    jars
}

fn read_profile(database: &Path, session_key: &str) -> Option<String> {
    let rows = load_rows(database)?;
    for password in keyring_passwords() {
        if let Some(cookie) = matching_jar(&rows, password, Some(session_key), true) {
            return Some(cookie);
        }
    }
    None
}

fn load_rows(database: &Path) -> Option<Vec<StoredCookie>> {
    let copy = CookieCopy::new(database)?;
    let conn = rusqlite::Connection::open(&copy.path).ok()?;
    let mut stmt = conn
        .prepare(
            "SELECT host_key,name,encrypted_value,value,expires_utc
             FROM cookies WHERE host_key LIKE '%claude.ai%'",
        )
        .ok()?;
    let rows = stmt
        .query_map([], |row| {
            Ok(StoredCookie {
                host: row.get(0)?,
                name: row.get(1)?,
                encrypted: row.get(2)?,
                plain: row.get(3).unwrap_or_default(),
                expires: row.get(4).unwrap_or(0),
            })
        })
        .ok()?
        .filter_map(Result::ok)
        .collect();
    Some(rows)
}

fn matching_jar(
    rows: &[StoredCookie],
    password: &[u8],
    session_key: Option<&str>,
    require_web_state: bool,
) -> Option<String> {
    let now = chrome_now_micros();
    let mut jar: HashMap<String, String> = HashMap::new();
    let mut saw_session = false;

    for row in rows {
        if row.name.is_empty() {
            continue;
        }
        // A browser deletes a cookie once its `Expires` date passes, but that
        // date is local storage policy, not a server lifetime: claude.ai keeps
        // accepting the same `sessionKey` after it, and does not rotate the
        // value on ordinary traffic. Keep session cookies regardless of the
        // browser timestamp so a profile older than 28 days can still repair a
        // stored account. Other expired cookies (`cf_clearance`, `__cf_bm`) are
        // genuinely short-lived, so they stay filtered out.
        let is_session_cookie = row.name.starts_with("sessionKey");
        if !is_session_cookie && row.expires > 0 && row.expires < now {
            continue;
        }
        let value = if row.encrypted.is_empty() {
            row.plain.clone()
        } else {
            String::from_utf8_lossy(&decrypt(&row.encrypted, password, &row.host)?).to_string()
        };
        if value.is_empty() {
            continue;
        }
        if row.name == "sessionKey" {
            // Duplicate rows can exist for the host and dot-host variants;
            // skip a different account rather than rejecting the whole profile.
            if session_key.is_some_and(|expected| value != expected) {
                continue;
            }
            saw_session = true;
        }
        jar.insert(row.name.clone(), value);
    }

    // These are exactly the pieces a bare key lacks and the web client sends.
    if !saw_session || !jar.contains_key("cf_clearance") {
        return None;
    }
    if require_web_state && !jar.contains_key("sessionKeyV3") {
        return None;
    }

    let mut pairs: Vec<(String, String)> = jar.into_iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    Some(
        pairs
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn decrypt(blob: &[u8], password: &[u8], host: &str) -> Option<Vec<u8>> {
    if !(blob.starts_with(b"v10") || blob.starts_with(b"v11")) {
        return Some(blob.to_vec());
    }
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password, b"saltysalt", 1, &mut key);

    let mut buffer = blob[3..].to_vec();
    let plain = Aes128CbcDec::new_from_slices(&key, b"                ")
        .ok()?
        .decrypt_padded_mut::<Pkcs7>(&mut buffer)
        .ok()?;
    let mut value = plain.to_vec();

    // Recent Chromium releases prefix the plaintext with SHA-256(host_key) so
    // a copied cookie database cannot be replayed on another domain.
    let host_hash = sha2::Sha256::digest(host.as_bytes());
    if value.len() >= host_hash.len() && value.starts_with(&host_hash) {
        value.drain(..host_hash.len());
    }
    Some(value)
}

fn keyring_passwords() -> &'static [Vec<u8>] {
    static PASSWORDS: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    PASSWORDS.get_or_init(|| {
        let mut passwords = Vec::new();
        for app in KEYRING_APPS {
            if let Some(secret) = secret_tool(app) {
                passwords.push(secret);
            }
        }
        // Chromium falls back to this when no keyring is available.
        passwords.push(b"peanuts".to_vec());
        passwords
    })
}

fn secret_tool(app: &str) -> Option<Vec<u8>> {
    let output = Command::new("secret-tool")
        .args(["lookup", "application", app])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    // Pass the raw bytes, including any trailing newline: that is exactly what
    // Chromium fed into PBKDF2 when it wrote the database.
    Some(output.stdout)
}

fn cookie_databases() -> Vec<PathBuf> {
    let Some(config) = dirs::config_dir() else {
        return Vec::new();
    };
    let mut databases = Vec::new();
    for root in [
        config.join("BraveSoftware/Brave-Browser"),
        config.join("chromium"),
        config.join("google-chrome"),
        config.join("microsoft-edge"),
    ] {
        // Older profiles keep the database at the profile root; recent ones use
        // a Network subdirectory. Both layouts are common in the wild.
        databases.push(root.join("Default/Cookies"));
        databases.push(root.join("Default/Network/Cookies"));
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with("Profile ") {
                    databases.push(entry.path().join("Cookies"));
                    databases.push(entry.path().join("Network/Cookies"));
                }
            }
        }
    }
    // The Claude desktop app is an Electron/Chromium app with its own store.
    databases.push(config.join("Claude/Cookies"));
    databases.push(config.join("Claude-3p/Cookies"));
    databases.retain(|path| path.is_file());
    databases
}

fn chrome_now_micros() -> i64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    (unix + 11_644_473_600) * 1_000_000
}

/// Copy the cookie database (plus WAL/SHM) before reading so a running browser
/// is never disturbed or locked out.
struct CookieCopy {
    dir: PathBuf,
    path: PathBuf,
}

impl CookieCopy {
    fn new(source: &Path) -> Option<Self> {
        let dir =
            std::env::temp_dir().join(format!("claude-pool-cookies-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = dir.join("Cookies");
        std::fs::copy(source, &path).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        for suffix in ["-wal", "-shm"] {
            let from = PathBuf::from(format!("{}{suffix}", source.display()));
            if from.is_file() {
                let _ = std::fs::copy(&from, dir.join(format!("Cookies{suffix}")));
            }
        }
        Some(Self { dir, path })
    }
}

impl Drop for CookieCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::{chrome_now_micros, decrypt, matching_jar, StoredCookie};

    #[test]
    fn keeps_session_key_past_browser_expiry() {
        let expired = chrome_now_micros() - 1;
        let live = chrome_now_micros() + 60_000_000;
        let rows = vec![
            StoredCookie {
                host: ".claude.ai".into(),
                name: "sessionKey".into(),
                encrypted: Vec::new(),
                plain: "sk-ant-old".into(),
                expires: expired,
            },
            StoredCookie {
                host: ".claude.ai".into(),
                name: "sessionKeyV3".into(),
                encrypted: Vec::new(),
                plain: "sk-ant-old".into(),
                expires: expired,
            },
            StoredCookie {
                host: ".claude.ai".into(),
                name: "cf_clearance".into(),
                encrypted: Vec::new(),
                plain: "live-cf".into(),
                expires: live,
            },
            StoredCookie {
                host: ".claude.ai".into(),
                name: "__cf_bm".into(),
                encrypted: Vec::new(),
                plain: "stale-cf".into(),
                expires: expired,
            },
        ];

        let jar = matching_jar(&rows, b"unused", Some("sk-ant-old"), true).expect("session kept");
        assert!(jar.contains("sessionKey=sk-ant-old"));
        assert!(jar.contains("cf_clearance=live-cf"));
        assert!(!jar.contains("__cf_bm=stale-cf"));
    }

    #[test]
    fn decrypts_chromium_v10_with_domain_hash() {
        // AES-128-CBC, key = PBKDF2-HMAC-SHA1("test-password", "saltysalt", 1),
        // plaintext = SHA-256(".claude.ai") || "sk-ant-value".
        let blob = hex(
            "763130f7511f1f19bd379f6c74c0dc151b0f212dd71356f1f377e1d99856c7c90b9935b07e7d871c5bfe8c216442bed26db337",
        );
        assert_eq!(
            decrypt(&blob, b"test-password", ".claude.ai").as_deref(),
            Some(b"sk-ant-value".as_slice())
        );
        assert!(decrypt(&blob, b"wrong-password", ".claude.ai").is_none());
    }

    fn hex(value: &str) -> Vec<u8> {
        value
            .as_bytes()
            .chunks(2)
            .map(|pair| {
                let text = std::str::from_utf8(pair).expect("ascii hex");
                u8::from_str_radix(text, 16).expect("valid hex")
            })
            .collect()
    }
}
