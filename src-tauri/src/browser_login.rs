//! Interactive account import through a real Chrome/Chromium window.
//!
//! claude.ai's Cloudflare Turnstile rejects WebKitGTK, and it also loops when a
//! browser is driven over the DevTools protocol. So this module does neither:
//! it opens a completely normal Chromium-family window (no automation switches,
//! no debugging port) with a dedicated profile and lets the user sign in by
//! hand, exactly as they would in their everyday browser.
//!
//! While that window is open we read the profile's cookie database from disk
//! and decrypt it with the OS keyring key. As soon as a claude.ai session
//! appears we validate it, save it, and close the window. Each attempt uses a
//! fresh, throwaway profile, so nothing from a previous account can leak in and
//! closing the window never sends a logout for the account just captured.

use crate::{browser_cookies, logging, transport};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const WEB_STATE_GRACE: Duration = Duration::from_secs(12);
const POLL_INTERVAL: Duration = Duration::from_millis(700);

/// Owns the browser process. Dropping it closes the window and removes the
/// throwaway profile (including any credentials written during the attempt).
struct Browser {
    child: Option<Child>,
    profile: PathBuf,
}

impl Browser {
    fn launch() -> Result<Self, String> {
        let program = chrome_binary().ok_or_else(|| {
            "Chrome, Chromium, Brave or Edge was not found. Install one, or paste the cookie header manually."
                .to_string()
        })?;
        // A fresh profile per attempt. This is a real, unmodified browser when it
        // runs, but nothing from a previous account can leak into the capture.
        let profile = crate::data_dir().join(format!(".browser-login-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&profile)
            .map_err(|e| format!("Could not create login profile: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700));
        }

        // Deliberately no `--remote-debugging-*`, no `--app`, and no automation
        // feature switches: those are what make Turnstile loop forever.
        let child = Command::new(&program)
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--new-window")
            .arg("https://claude.ai/login")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Could not launch {program}: {e}"))?;

        tracing::info!(browser = %program, "real browser login window opened");
        Ok(Self {
            child: Some(child),
            profile,
        })
    }

    fn exited(&mut self) -> bool {
        self.child
            .as_mut()
            .and_then(|child| child.try_wait().ok())
            .flatten()
            .is_some()
    }

    /// Read the current cookie jar from the profile, preferring the full web
    /// state (`sessionKeyV3`) once the login has settled.
    fn read_cookie(&self, require_web_state: bool) -> Option<String> {
        browser_cookies::read_profile_cookie(&self.profile, None, require_web_state)
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // The launched process is the browser process, so this also closes
            // any renderer it spawned.
            let _ = child.kill();
            let _ = child.wait();
        }
        // Chrome flushes profile files just after exit; retry briefly.
        for _ in 0..10 {
            if std::fs::remove_dir_all(&self.profile).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }
}

fn chrome_binary() -> Option<String> {
    const CANDIDATES: &[&str] = &[
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
        "brave-browser",
        "microsoft-edge",
    ];
    for program in CANDIDATES {
        let ok = Command::new(program)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if ok {
            return Some((*program).to_string());
        }
    }

    #[cfg(target_os = "macos")]
    {
        const MAC: &str = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        if std::path::Path::new(MAC).exists() {
            return Some(MAC.to_string());
        }
    }
    #[cfg(target_os = "windows")]
    {
        for base in [
            std::env::var("ProgramFiles").ok(),
            std::env::var("ProgramFiles(x86)").ok(),
            std::env::var("LocalAppData").ok(),
        ]
        .into_iter()
        .flatten()
        {
            let path = std::path::Path::new(&base).join("Google\\Chrome\\Application\\chrome.exe");
            if path.exists() {
                return Some(path.display().to_string());
            }
        }
    }
    None
}

/// Wait until the user has signed in, then return the browser's full cookie
/// header. The browser is left running until the caller drops it.
async fn wait_for_sign_in(browser: &mut Browser) -> Result<String, String> {
    let deadline = Instant::now() + LOGIN_TIMEOUT;
    let mut exited_at: Option<Instant> = None;

    while Instant::now() < deadline {
        if let Some(cookie) = browser.read_cookie(false) {
            tracing::info!("claude.ai session appeared in the browser profile");
            // The web app sets `sessionKeyV3` moments after the session cookie.
            // Give it a short grace period, then accept whatever is there.
            let settled = Instant::now() + WEB_STATE_GRACE;
            let mut cookie = cookie;
            while Instant::now() < settled {
                if let Some(full) = browser.read_cookie(true) {
                    cookie = full;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
                if browser.exited() {
                    break;
                }
            }
            return Ok(cookie);
        }

        if browser.exited() {
            // The window may simply have handed the URL to an already-running
            // instance of this profile. Keep looking briefly before failing.
            let since = *exited_at.get_or_insert_with(Instant::now);
            if since.elapsed() > Duration::from_secs(6) {
                return Err(
                    "The browser closed before claude.ai sign-in completed. Try again and finish the human check."
                        .into(),
                );
            }
        }

        tokio::time::sleep(POLL_INTERVAL).await;
    }

    Err("Timed out waiting for claude.ai sign-in. Finish the login (including the human check), then try again.".into())
}

/// Open a real browser, wait for a claude.ai login, and save the full session.
pub async fn import_from_chrome() -> Result<(String, String), String> {
    let mut browser = Browser::launch()?;
    tracing::info!("waiting for claude.ai sign-in in the real browser");
    let cookie = wait_for_sign_in(&mut browser).await?;
    drop(browser);

    let mut session = transport::SessionHeaders::default();
    if let Some(device) = transport::cookie_value(&cookie, "anthropic-device-id") {
        session.device_id = Some(device);
    }

    let client = transport::client();
    // Fill in the web client's build identity from the public shell so the
    // saved session is not treated as a reduced client after the first turn.
    if session.needs_identity() {
        let identity = {
            let probe = transport::Auth::new(&cookie, Some(&session));
            transport::fetch_client_identity_cached(&client, probe)
                .await
                .ok()
        };
        if let Some(identity) = identity {
            session.apply_identity(&identity);
        }
    }
    let auth = transport::Auth::new(&cookie, Some(&session));

    let org = transport::fetch_org_id(&client, auth).await.map_err(|e| {
        tracing::warn!(
            error = %logging::redact(&e.friendly()),
            "browser session validation failed"
        );
        format!(
            "The browser signed in, but claude.ai did not accept the captured session ({}). Try again.",
            e.friendly()
        )
    })?;
    let label = transport::fetch_account_profile(&client, auth)
        .await
        .unwrap_or_else(|| "Claude account".to_string());

    let id = crate::save_account(&label, &cookie, Some(&org), &session)?;
    tracing::info!(account_id = %id, "account imported from the real browser");
    Ok((id, label))
}
