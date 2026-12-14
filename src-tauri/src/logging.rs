use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use tracing_subscriber::filter::LevelFilter;

static GUARD: OnceLock<Mutex<Option<tracing_appender::non_blocking::WorkerGuard>>> =
    OnceLock::new();

fn guard_slot() -> &'static Mutex<Option<tracing_appender::non_blocking::WorkerGuard>> {
    GUARD.get_or_init(|| Mutex::new(None))
}

/// `$XDG_STATE_HOME/claude-pool/logs`.
pub fn log_dir() -> PathBuf {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("claude-pool")
        .join("logs")
}

fn log_path() -> PathBuf {
    log_dir().join("claude-pool.log")
}

/// Initialise file logging, panic logging and the startup banner.
///
/// Secrets never reach the log: call sites pass only ids, status codes and
/// redacted messages. `redact` is a final safety net for error strings.
pub fn init() {
    let dir = log_dir();
    let _ = fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }

    let appender = tracing_appender::rolling::never(&dir, "claude-pool.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    if let Ok(mut slot) = guard_slot().lock() {
        *slot = Some(guard);
    }

    let level = if crate::settings::load().debug_trace {
        LevelFilter::DEBUG
    } else {
        LevelFilter::INFO
    };

    let subscriber = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(writer)
        .with_ansi(false)
        .with_target(false)
        .compact();
    // Another subscriber may already be installed in a test harness; ignore
    // the error instead of aborting the app.
    let _ = subscriber.try_init();

    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        tracing::error!(location = %location, payload = %redact(&payload), "application panicked");
        eprintln!("Claude Pool panicked at {location}: {}", redact(&payload));
    }));

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        log = %log_path().display(),
        "Claude Pool starting"
    );
}

/// Flush and stop the background log writer (called on app exit).
pub fn shutdown() {
    tracing::info!("Claude Pool shutting down");
    if let Ok(mut slot) = guard_slot().lock() {
        // Dropping the guard flushes the non-blocking writer.
        drop(slot.take());
    }
}

/// Best-effort redaction for anything that might contain a credential.
///
/// Handles the common shapes (`sessionKey=...`, `Cookie: ...`,
/// `Authorization: Bearer ...`) without pulling in a regex dependency.
pub fn redact(input: &str) -> String {
    const SENSITIVE: [&str; 8] = [
        "sessionkey",
        "sessionkeyv3",
        "cf_clearance",
        "__cf_bm",
        "authorization",
        "cookie",
        "set-cookie",
        "anthropic-device-id",
    ];

    let mut out = String::with_capacity(input.len());
    // After `Authorization:` / `Cookie:` the value may span tokens
    // (`Bearer <token>`), so redact the next couple of tokens too.
    let mut redact_next: usize = 0;

    for raw in input.split_inclusive(|c: char| c.is_whitespace() || c == ';' || c == ',') {
        let trimmed = raw.trim_end_matches(|c: char| c.is_whitespace() || c == ';' || c == ',');
        let separator = &raw[trimmed.len()..];

        if redact_next > 0 {
            out.push_str("[redacted]");
            redact_next -= 1;
            out.push_str(separator);
            continue;
        }
        if trimmed.is_empty() {
            out.push_str(separator);
            continue;
        }

        let lower = trimmed.to_ascii_lowercase();
        if SENSITIVE.iter().any(|needle| lower.contains(needle)) {
            if let Some(pos) = trimmed.find(['=', ':']) {
                out.push_str(&trimmed[..=pos]);
                out.push_str("[redacted]");
                if trimmed[pos..].starts_with(':') {
                    redact_next = 2;
                }
            } else {
                out.push_str("[redacted]");
                redact_next = 2;
            }
        } else {
            out.push_str(trimmed);
        }
        out.push_str(separator);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_cookie_values() {
        let text = "headers: Cookie: sessionKey=abc123; cf_clearance=xyz; Other=keep";
        let out = redact(text);
        assert!(!out.contains("abc123"), "{out}");
        assert!(!out.contains("xyz"), "{out}");
        assert!(out.contains("Other=keep"));
    }

    #[test]
    fn redacts_authorization_and_device_id() {
        let out = redact("Authorization: Bearer topsecret anthropic-device-id=dev-1 ok=1");
        assert!(!out.contains("topsecret"), "{out}");
        assert!(!out.contains("dev-1"), "{out}");
        assert!(out.contains("ok=1"));
    }

    #[test]
    fn leaves_ordinary_messages_alone() {
        let out = redact("HTTP 429 rate limited for conversation abc");
        assert_eq!(out, "HTTP 429 rate limited for conversation abc");
    }
}
