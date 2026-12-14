use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

fn vault_path() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_default()
        .join("claude-pool")
        .join("secrets.json")
}

fn read_map() -> HashMap<String, String> {
    fs::read_to_string(vault_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_map(map: &HashMap<String, String>) {
    let path = vault_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    // Write to a sibling temp file with restrictive permissions, then rename so
    // a crash can never leave a half-written vault behind.
    let tmp = path.with_extension("json.tmp");
    let result = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(serde_json::to_string(map).unwrap_or_default().as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

pub fn save_secret(account_id: &str, secret: &str) {
    let mut map = read_map();
    map.insert(account_id.to_string(), secret.to_string());
    write_map(&map);
}

pub fn load_secret(account_id: &str) -> Option<String> {
    read_map().get(account_id).cloned()
}

/// Captured request headers (user agent, client build/sha, device id, ...)
/// are stored alongside the cookie, keyed per account.
fn headers_key(account_id: &str) -> String {
    format!("{}::headers", account_id)
}

pub fn save_headers(account_id: &str, json: &str) {
    let mut map = read_map();
    map.insert(headers_key(account_id), json.to_string());
    write_map(&map);
}

pub fn load_headers(account_id: &str) -> Option<String> {
    read_map().get(&headers_key(account_id)).cloned()
}

pub fn delete_secret(account_id: &str) {
    let mut map = read_map();
    map.remove(account_id);
    map.remove(&headers_key(account_id));
    write_map(&map);
}
