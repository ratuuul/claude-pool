//! Keep stored accounts usable without asking the user to log in again.
//!
//! The 28-day `Expires` on Claude's `sessionKey` is a browser storage limit,
//! not a server-side session lifetime. The same value keeps authenticating
//! after that date as long as it is preserved, and claude.ai does not rotate it
//! on ordinary traffic (accounts have been observed working 9-11 days past the
//! browser date, 37-39 days from login). Claude Pool therefore stores the raw
//! cookie header in its own vault and never retires an account by age: only an
//! explicit auth rejection from the server marks it `needs_login`.
//!
//! As a bonus, the guardian reuses sessions the user already has in real
//! browsers. It periodically checks every account and, if its stored session
//! no longer works, looks for a local Chromium-family profile signed into the
//! **same account** (matched by email) and adopts that fresh cookie jar.
//!
//! A candidate is only used when `/api/account` reports the email stored for
//! the account inside the app, so one Claude account can never silently replace
//! another.

use crate::{browser_cookies, db, logging, open_db, transport, vault};
use std::path::PathBuf;
use std::time::Duration;
use tauri::{AppHandle, Emitter};

/// How often sessions are re-checked while the app runs.
const CHECK_INTERVAL: Duration = Duration::from_secs(3 * 60 * 60);
/// Let the UI and the database settle before the first check.
const STARTUP_DELAY: Duration = Duration::from_secs(12);

/// `ratul (user@example.com)` -> `user@example.com`.
pub(crate) fn email_from_label(label: &str) -> Option<String> {
    let at = label.find('@')?;
    let start = label[..at]
        .rfind(|c: char| c.is_whitespace() || c == '(' || c == '<')
        .map(|index| index + 1)
        .unwrap_or(0);
    let end = label[at..]
        .find(|c: char| c.is_whitespace() || c == ')' || c == '>')
        .map(|index| at + index)
        .unwrap_or(label.len());
    let email = label[start..end].trim();
    if email.contains('@') && email.contains('.') {
        Some(email.to_ascii_lowercase())
    } else {
        None
    }
}

fn stored_email(account_id: &str) -> Option<String> {
    let conn = open_db().ok()?;
    if let Ok(Some(email)) = db::get_account_email(&conn, account_id) {
        return Some(email.to_ascii_lowercase());
    }
    let label = db::get_account_label(&conn, account_id).ok().flatten()?;
    email_from_label(&label)
}

/// True when another app account already stores this exact cookie jar. Prevents
/// two entries from pointing at one browser session.
fn owned_by_other_account(account_id: &str, cookie: &str) -> bool {
    let Ok(conn) = open_db() else {
        return false;
    };
    let Ok(accounts) = db::list_accounts(&conn) else {
        return false;
    };
    accounts.iter().any(|account| {
        account.id != account_id && vault::load_secret(&account.id).as_deref() == Some(cookie)
    })
}

/// Try to recover `account_id` from a local browser profile signed into the same
/// account. Returns true when a fresh session was adopted and saved.
pub(crate) async fn resync_from_browsers(account_id: &str) -> bool {
    let candidates = browser_cookies::all_profile_cookies();
    if candidates.is_empty() {
        return false;
    }
    let client = transport::client();
    resync_with_candidates(account_id, &candidates, &client).await
}

async fn resync_with_candidates(
    account_id: &str,
    candidates: &[(PathBuf, String)],
    client: &reqwest::Client,
) -> bool {
    let target_email = stored_email(account_id);
    let stored_org = open_db()
        .ok()
        .and_then(|conn| db::get_org_id(&conn, account_id).ok().flatten());
    let current = vault::load_secret(account_id);

    for (profile, cookie) in candidates {
        if current.as_deref() == Some(cookie.as_str()) || owned_by_other_account(account_id, cookie)
        {
            continue;
        }

        let mut session = transport::SessionHeaders::default();
        if let Some(device) = transport::cookie_value(cookie, "anthropic-device-id") {
            session.device_id = Some(device);
        }
        let identity = {
            let auth = transport::Auth::new(cookie, Some(&session));
            transport::fetch_account_identity(client, auth).await
        };

        let matches = match (
            target_email.as_deref(),
            identity.as_ref().and_then(|i| i.email.as_deref()),
        ) {
            (Some(target), Some(found)) => target.eq_ignore_ascii_case(found),
            // Older rows may not have an email yet. An organization id is still
            // account-specific, so use that as a safe fallback.
            (None, _) => {
                let auth = transport::Auth::new(cookie, Some(&session));
                match (
                    &stored_org,
                    transport::fetch_org_id(client, auth).await.ok(),
                ) {
                    (Some(expected), Some(found)) => &found == expected,
                    _ => false,
                }
            }
            (Some(_), None) => false,
        };
        if !matches {
            continue;
        }

        if session.needs_identity() {
            let auth = transport::Auth::new(cookie, Some(&session));
            if let Ok(identity) = transport::fetch_client_identity_cached(client, auth).await {
                session.apply_identity(&identity);
            }
        }
        let auth = transport::Auth::new(cookie, Some(&session));
        let org = transport::fetch_org_id(client, auth).await.ok();

        if let Ok(conn) = open_db() {
            if let Some(org) = org.as_deref() {
                let _ = db::set_org_id(&conn, account_id, org);
            }
            if let Some(email) = identity.as_ref().and_then(|i| i.email.as_deref()) {
                let _ = db::set_account_email(&conn, account_id, email);
            }
            let _ = db::mark_success(&conn, account_id, db::now_secs());
        }
        vault::save_secret(account_id, cookie);
        vault::save_headers(account_id, &session.to_json());
        tracing::info!(
            account_id = %account_id,
            profile = %profile.display(),
            "adopted a live browser session for this account"
        );
        return true;
    }
    false
}

/// Re-check every account once. Returns the number whose state changed.
pub(crate) async fn guard_once(app: &AppHandle) -> usize {
    let accounts =
        match open_db().and_then(|conn| db::list_accounts(&conn).map_err(|e| e.to_string())) {
            Ok(accounts) => accounts,
            Err(_) => return 0,
        };
    if accounts.is_empty() {
        return 0;
    }

    let candidates = browser_cookies::all_profile_cookies();
    let client = transport::client();
    let mut changed = 0;

    for account in accounts {
        // Turning an account off is a user choice: do not probe it in the
        // background or spend requests on refreshing its session.
        if !account.enabled {
            continue;
        }
        // A bounded rate-limit cooldown should run its course; it is not a
        // session problem and probing it early would defeat the backoff.
        if account.status == "cooldown"
            && account
                .cooldown_until
                .is_some_and(|until| until > db::now_secs())
        {
            continue;
        }
        let Some((cookie, mut session)) = crate::load_full_session(&account.id) else {
            continue;
        };
        if crate::session_is_incomplete(&cookie)
            && resync_with_candidates(&account.id, &candidates, &client).await
        {
            changed += 1;
            tracing::info!(
                account_id = %account.id,
                "incomplete session completed from a local browser"
            );
            continue;
        }
        if session.needs_identity() {
            let probe = transport::Auth::new(&cookie, Some(&session));
            if let Ok(identity) = transport::fetch_client_identity_cached(&client, probe).await {
                session.apply_identity(&identity);
                vault::save_headers(&account.id, &session.to_json());
            }
        }
        let auth = transport::Auth::new(&cookie, Some(&session));

        match transport::fetch_org_id(&client, auth).await {
            Ok(org) => {
                let identity = transport::fetch_account_identity(&client, auth).await;
                // Persist any cookie Claude reissued. Ordinary traffic only
                // refreshes `__cf_bm`; keeping the merge here means any future
                // rotation of `sessionKey` is captured instead of silently
                // diverging from the browser.
                let reissued = transport::fetch_reissued_cookies(&client, auth).await;
                if !reissued.is_empty() {
                    let merged = transport::merge_cookie_header(&cookie, &reissued);
                    if merged != cookie {
                        vault::save_secret(&account.id, &merged);
                    }
                }
                if let Ok(conn) = open_db() {
                    let _ = db::set_org_id(&conn, &account.id, &org);
                    if let Some(email) = identity
                        .as_ref()
                        .and_then(|identity| identity.email.as_deref())
                    {
                        let _ = db::set_account_email(&conn, &account.id, email);
                    }
                    if account.status != "active" {
                        let _ = db::mark_success(&conn, &account.id, db::now_secs());
                        changed += 1;
                        tracing::info!(account_id = %account.id, "account session still valid");
                    }
                }
            }
            Err(transport::TransportError::SessionExpired) => {
                if resync_with_candidates(&account.id, &candidates, &client).await {
                    changed += 1;
                } else if account.status != "needs_login" {
                    if let Ok(conn) = open_db() {
                        let _ = db::mark_needs_login(&conn, &account.id);
                    }
                    changed += 1;
                    tracing::warn!(
                        account_id = %account.id,
                        "session expired and no matching browser login was found"
                    );
                }
            }
            Err(e) => {
                // Cloudflare challenge, rate limit, offline: not a logout.
                tracing::debug!(
                    account_id = %account.id,
                    error = %logging::redact(&e.friendly()),
                    "session guardian check skipped"
                );
            }
        }
    }

    if changed > 0 {
        let _ = app.emit("accounts-updated", ());
    }
    changed
}

/// Start the background guardian. Safe to call once during app setup.
pub fn spawn(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(STARTUP_DELAY).await;
        loop {
            let changed = guard_once(&app).await;
            if changed > 0 {
                tracing::info!(changed, "session guardian updated accounts");
            }
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::email_from_label;

    #[test]
    fn extracts_email_from_account_labels() {
        assert_eq!(
            email_from_label("ratul (ratuldhk2005@gmail.com)").as_deref(),
            Some("ratuldhk2005@gmail.com")
        );
        assert_eq!(
            email_from_label("user@example.com").as_deref(),
            Some("user@example.com")
        );
        assert_eq!(
            email_from_label("Name <a.b@example.com>").as_deref(),
            Some("a.b@example.com")
        );
        assert!(email_from_label("Claude account").is_none());
    }
}
