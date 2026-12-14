#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod browser_cookies;
mod browser_login;
mod chat;
mod db;
mod handoff;
mod logging;
mod models;
mod pool;
mod session_guard;
mod settings;
mod transport;
mod vault;

use gtk::prelude::{BoxExt, ContainerExt, GtkWindowExt, WidgetExt, WidgetExtManual};
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use tauri::image::Image;
use webkit2gtk::glib::object::{Cast, ObjectExt};
use webkit2gtk::{
    CookieManagerExt, SettingsExt, URIRequestExt, WebContextExt, WebViewExt, WebsiteDataManagerExt,
};

/// Incremented on every "Add account" so a superseded login watcher exits
/// instead of racing a newer one (which would save the account twice).
static LOGIN_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Browser identity presented by the in-app login window. Kept in sync with
/// the transport's default UA. Note that Cloudflare fingerprinting ignores
/// this string; it cannot make WebKitGTK pass Turnstile.
const LOGIN_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";

/// Resolve an icon for the main window so the taskbar/dock shows the brand
/// logo instead of a generic icon.
///
/// Installed (deb / AppImage): the icon lives in the hicolor theme under
/// `/usr/share/icons/hicolor/<size>/apps/claude-pool.png`. Dev: fall back to
/// the source tree icon.
fn window_icon() -> Option<Image<'static>> {
    for size in ["32x32", "48x48", "64x64", "128x128", "256x256", "512x512"] {
        let path = format!("/usr/share/icons/hicolor/{size}/apps/claude-pool.png");
        if let Ok(icon) = Image::from_path(&path) {
            return Some(icon);
        }
    }
    Image::from_path(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("icons/32x32.png"),
    )
    .ok()
}

// ------------------------------------------------------------------ utilities

pub(crate) fn data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("claude-pool")
}

fn db_path() -> PathBuf {
    data_dir().join("claude-pool.db")
}

pub(crate) fn open_db() -> Result<rusqlite::Connection, String> {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    db::init_db(&db_path()).map_err(|e| format!("Database error: {e}"))
}

pub(crate) fn load_session_headers(account_id: &str) -> Option<transport::SessionHeaders> {
    vault::load_headers(account_id).and_then(|json| transport::SessionHeaders::from_json(&json))
}

/// A session imported as a bare `sessionKey` lacks the Cloudflare state the
/// browser sends and is rate-limited after one completion. If that exact
/// session is present in a local Chromium-family profile, replace the stored
/// cookie with the browser's full jar (same session key, same account).
pub(crate) fn repair_bare_session(account_id: &str, cookie: &str) -> Option<String> {
    if transport::cookie_value(cookie, "cf_clearance").is_some() {
        return None;
    }
    let session_key = transport::cookie_value(cookie, "sessionKey")?;
    let full = browser_cookies::find_full_cookie(&session_key)?;
    vault::save_secret(account_id, &full);
    tracing::info!(
        account_id = %account_id,
        "replaced bare session with the browser's full cookie jar"
    );
    Some(full)
}

/// True when a saved jar is missing the Cloudflare clearance that the web client
/// needs for more than one completion. Such a session can still pass
/// `/organizations`, which is why it looks healthy until the second message.
pub(crate) fn session_is_incomplete(cookie: &str) -> bool {
    transport::cookie_value(cookie, "cf_clearance").is_none()
}

/// Load a session and, if it is incomplete, try to complete it from a local
/// browser profile signed into the same account. This runs on every send so a
/// bare or partially captured jar never gets a chance to hit the one-reply 429.
pub(crate) async fn load_verified_session(
    account_id: &str,
) -> Option<(String, transport::SessionHeaders)> {
    let (mut cookie, mut session) = load_full_session(account_id)?;
    if session_is_incomplete(&cookie) && session_guard::resync_from_browsers(account_id).await {
        if let Some((fresh_cookie, fresh_session)) = load_full_session(account_id) {
            cookie = fresh_cookie;
            session = fresh_session;
            tracing::info!(
                account_id = %account_id,
                "incomplete session completed from a local browser"
            );
        }
    }
    Some((cookie, session))
}

/// Load the cookie and captured headers, repairing a bare session from the
/// browser if possible. The device id from the browser jar is preferred over a
/// freshly generated one so the request matches the web client.
pub(crate) fn load_full_session(account_id: &str) -> Option<(String, transport::SessionHeaders)> {
    let mut cookie = vault::load_secret(account_id)?;
    if let Some(full) = repair_bare_session(account_id, &cookie) {
        cookie = full;
    }
    let mut session = load_session_headers(account_id).unwrap_or_default();
    if session.device_id.is_none() {
        if let Some(device) = transport::cookie_value(&cookie, "anthropic-device-id") {
            session.device_id = Some(device);
            vault::save_headers(account_id, &session.to_json());
        }
    }
    Some((cookie, session))
}

pub(crate) fn save_account(
    label: &str,
    cookie: &str,
    org_id: Option<&str>,
    session: &transport::SessionHeaders,
) -> Result<String, String> {
    let conn = open_db()?;
    // Re-importing the same account refreshes its session in place. Creating a
    // duplicate would give the pool two ids for one Claude session, which would
    // defeat the one-turn-per-account lease.
    let existing: Option<String> = conn
        .query_row(
            "SELECT id FROM accounts WHERE label=?1 LIMIT 1",
            rusqlite::params![label],
            |row| row.get(0),
        )
        .ok();
    let id = match &existing {
        Some(id) => {
            conn.execute(
                "UPDATE accounts SET status='active', cooldown_until=NULL, failure_count=0 WHERE id=?1",
                rusqlite::params![id],
            )
            .map_err(|e| e.to_string())?;
            tracing::info!(account_id = %id, "refreshing existing account session");
            id.clone()
        }
        None => {
            let id = uuid::Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO accounts (id,label,status,created_at) VALUES (?1,?2,'active',?3)",
                rusqlite::params![id, label, db::now_secs()],
            )
            .map_err(|e| e.to_string())?;
            id
        }
    };
    if let Some(org) = org_id {
        db::set_org_id(&conn, &id, org).map_err(|e| e.to_string())?;
    }
    if let Some(email) = session_guard::email_from_label(label) {
        let _ = db::set_account_email(&conn, &id, &email);
    }
    vault::save_secret(&id, cookie);
    vault::save_headers(&id, &session.to_json());
    Ok(id)
}

// ------------------------------------------------------------------- commands

#[tauri::command]
fn test_emit(app: AppHandle) {
    let _ = app.emit(
        "chat-event",
        serde_json::json!({"type":"delta","text":"PING FROM RUST "}),
    );
}

#[tauri::command]
fn create_conversation(title: String) -> Result<String, String> {
    let conn = open_db()?;
    db::create_conversation(&conn, &title).map_err(|e| e.to_string())
}

#[tauri::command]
fn list_conversations() -> Result<Vec<(String, String, i64)>, String> {
    let conn = open_db()?;
    db::list_conversations(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
fn rename_conversation(conversation_id: String, title: String) -> Result<(), String> {
    let conn = open_db()?;
    db::rename_conversation(&conn, &conversation_id, &title).map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_conversation(conversation_id: String) -> Result<(), String> {
    let conn = open_db()?;
    db::delete_conversation(&conn, &conversation_id).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_messages(conversation_id: String) -> Result<Vec<db::MessageRow>, String> {
    let conn = open_db()?;
    db::list_messages(&conn, &conversation_id).map_err(|e| e.to_string())
}

#[tauri::command]
fn list_accounts() -> Result<Vec<db::AccountRow>, String> {
    let conn = open_db()?;
    db::list_accounts(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
fn set_account_enabled(account_id: String, enabled: bool) -> Result<(), String> {
    let conn = open_db()?;
    db::set_account_enabled(&conn, &account_id, enabled).map_err(|e| e.to_string())?;
    tracing::info!(account_id = %account_id, enabled, "account availability changed");
    Ok(())
}

#[tauri::command]
fn remove_account(account_id: String) -> Result<(), String> {
    let conn = open_db()?;
    conn.execute(
        "DELETE FROM accounts WHERE id=?1",
        rusqlite::params![account_id],
    )
    .map_err(|e| e.to_string())?;
    vault::delete_secret(&account_id);
    tracing::info!(account_id = %account_id, "account removed");
    Ok(())
}

#[derive(Debug, Serialize)]
struct AccountValidation {
    valid: bool,
    org_id: Option<String>,
    error: Option<String>,
}

#[tauri::command]
async fn validate_account(app: AppHandle, account_id: String) -> Result<AccountValidation, String> {
    let (cookie, mut session) = load_verified_session(&account_id)
        .await
        .ok_or_else(|| "No stored session for this account.".to_string())?;
    let client = transport::client();
    // Validation is also a repair path: refresh the web-client identity so a
    // bare imported session stops hitting Claude's reduced-client rate limit.
    if session.needs_identity() {
        let identity = {
            let probe = transport::Auth::new(&cookie, Some(&session));
            transport::fetch_client_identity_cached(&client, probe)
                .await
                .ok()
        };
        if let Some(identity) = identity {
            session.apply_identity(&identity);
            vault::save_headers(&account_id, &session.to_json());
            tracing::info!(account_id = %account_id, "client identity refreshed during validation");
        }
    }
    let auth = transport::Auth::new(&cookie, Some(&session));
    match transport::fetch_org_id(&client, auth).await {
        Ok(org) => {
            if let Ok(conn) = open_db() {
                let _ = db::set_org_id(&conn, &account_id, &org);
                let _ = db::mark_success(&conn, &account_id, db::now_secs());
            }
            if let Some(identity) = transport::fetch_account_identity(&client, auth).await {
                if let Some(email) = identity.email.as_deref() {
                    if let Ok(conn) = open_db() {
                        let _ = db::set_account_email(&conn, &account_id, email);
                    }
                }
            }
            let reissued = transport::fetch_reissued_cookies(&client, auth).await;
            if !reissued.is_empty() {
                let merged = transport::merge_cookie_header(&cookie, &reissued);
                if merged != cookie {
                    vault::save_secret(&account_id, &merged);
                }
            }
            tracing::info!(account_id = %account_id, "account validated");
            Ok(AccountValidation {
                valid: true,
                org_id: Some(org),
                error: None,
            })
        }
        Err(e) => {
            // Only an explicit auth failure changes the account state here.
            // A challenge or transient 429 must not look like a logout.
            if matches!(e, transport::TransportError::SessionExpired) {
                // Before asking for a login, check whether the same account is
                // still signed in inside one of the user's real browsers.
                if session_guard::resync_from_browsers(&account_id).await {
                    let _ = app.emit("accounts-updated", ());
                    tracing::info!(
                        account_id = %account_id,
                        "expired account recovered from a local browser session"
                    );
                    return Ok(AccountValidation {
                        valid: true,
                        org_id: None,
                        error: None,
                    });
                }
                if let Ok(conn) = open_db() {
                    let _ = db::mark_needs_login(&conn, &account_id);
                }
                let _ = app.emit("accounts-updated", ());
            }
            tracing::warn!(
                account_id = %account_id,
                error = %logging::redact(&e.friendly()),
                "account validation failed"
            );
            Ok(AccountValidation {
                valid: false,
                org_id: None,
                error: Some(e.friendly()),
            })
        }
    }
}

#[derive(Debug, Serialize)]
struct ImportedAccount {
    id: String,
    label: String,
}

/// Add an account from a session cookie obtained in a real browser.
///
/// claude.ai uses Cloudflare Turnstile, which rejects embedded WebKitGTK
/// browsers (and WebKitGTK in general). The system browser can sign in; this
/// validates the pasted session with the ordinary HTTP transport and stores it
/// in the vault. Nothing but claude.ai ever sees the cookie.
#[tauri::command]
async fn import_from_browser(app: AppHandle) -> Result<ImportedAccount, String> {
    let (id, label) = browser_login::import_from_chrome().await?;
    let _ = app.emit("accounts-updated", ());
    Ok(ImportedAccount { id, label })
}

#[tauri::command]
async fn import_session(app: AppHandle, cookie: String) -> Result<ImportedAccount, String> {
    let mut normalized = transport::normalize_session_cookie(&cookie).ok_or_else(|| {
        "Paste the sessionKey value, a sessionKey=... pair, or a cookie header containing sessionKey."
            .to_string()
    })?;
    // A pasted bare key can be completed from the browser profile that owns the
    // same session. This is the difference between one reply and unlimited use.
    if transport::cookie_value(&normalized, "cf_clearance").is_none() {
        if let Some(session_key) = transport::cookie_value(&normalized, "sessionKey") {
            if let Some(full) = browser_cookies::find_full_cookie(&session_key) {
                normalized = full;
                tracing::info!("imported the browser's full cookie jar for this session");
            }
        }
    }
    let mut session = transport::SessionHeaders::default();
    if let Some(device) = transport::cookie_value(&normalized, "anthropic-device-id") {
        session.device_id = Some(device);
    }
    let client = transport::client();
    // A pasted bare sessionKey is valid, but Claude rate-limits a client that
    // omits the web app's build identity after one message. Read that identity
    // from the public shell document up front so the saved session behaves
    // like the browser instead of cooling down after every turn.
    let identity = {
        let probe = transport::Auth::new(&normalized, Some(&session));
        transport::fetch_client_identity(&client, probe).await.ok()
    };
    if let Some(identity) = identity {
        session.apply_identity(&identity);
        tracing::info!(
            build = ?identity.build,
            sha = ?identity.sha,
            "imported session enriched with browser client identity"
        );
    }
    let auth = transport::Auth::new(&normalized, Some(&session));

    let org = transport::fetch_org_id(&client, auth).await.map_err(|e| {
        tracing::warn!(
            error = %logging::redact(&e.friendly()),
            "imported session validation failed"
        );
        format!(
            "That session was not accepted ({}). Log in again in your browser and copy a fresh sessionKey.",
            e.friendly()
        )
    })?;
    let label = transport::fetch_account_profile(&client, auth)
        .await
        .unwrap_or_else(|| "Claude account".to_string());

    let id = save_account(&label, &normalized, Some(&org), &session)?;
    tracing::info!(account_id = %id, "account imported from browser session");
    let _ = app.emit("accounts-updated", ());
    Ok(ImportedAccount { id, label })
}

fn open_with_system(url: &str) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open").arg(url).status()
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).status()
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .status()
    }
}

#[tauri::command]
fn open_login_browser() -> Result<(), String> {
    match open_with_system("https://claude.ai/login") {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err("The browser did not open. Open https://claude.ai/login manually.".into()),
        Err(e) => Err(format!("Could not open a browser: {e}")),
    }
}

#[tauri::command]
fn add_account(app: AppHandle) -> Result<(), String> {
    // A previous login attempt may still be open; replace it so the label is
    // free and the new session always starts clean.
    let generation = LOGIN_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if let Some(existing) = app.get_webview_window("login") {
        let _ = existing.close();
    }

    // Each "Add account" gets its own incognito web context: a guaranteed
    // clean login (no previous account's cookies, storage or cache) without
    // mutating the app's shared context. Cookies are read from this context
    // and stored in the vault, then the window is discarded.
    let login_win = WebviewWindowBuilder::new(
        &app,
        "login",
        WebviewUrl::External("about:blank".parse().unwrap()),
    )
    .title("Add Claude Account")
    .inner_size(900.0, 700.0)
    .incognito(true)
    .build()
    .map_err(|e| e.to_string())?;

    // Capture the real request headers the Claude web app uses while the user
    // logs in (UA, device id, anthropic-client-build/sha, client hints). These
    // are stored per account and replayed by the HTTP transport; nothing is
    // copied from an old manual capture.
    let captured: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let header_sink = captured.clone();
    let captured_for_popup = captured.clone();
    // A finished Google sign-in lands in a raw WebKitGTK popup webview that the
    // Tauri window watcher below cannot see. The popup reports its cookie jar
    // here so the watcher can save the account instead of waiting forever for
    // the main window URL to leave /login.
    let (login_hint_tx, mut login_hint_rx) =
        tokio::sync::mpsc::unbounded_channel::<Vec<(String, String)>>();
    let login_hint_for_popup = login_hint_tx.clone();
    // Set once the account is saved (or the attempt is abandoned) so any OAuth
    // popup still on screen closes instead of hanging on a blank page.
    let login_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let login_done_for_watcher = login_done.clone();
    let login_done_for_popup = login_done.clone();
    let generation_for_popup = generation;
    let _ = login_win.with_webview(move |webview| {
        let webview = webview.inner();
        // Log every top-level navigation so a stalled Cloudflare challenge or
        // a blank post-OAuth page is visible in the log file.
        webview.connect_load_changed(|view, event| {
            if event == webkit2gtk::LoadEvent::Finished {
                if let Some(uri) = view.uri() {
                    tracing::info!(url = %uri, "login page loaded");
                }
            }
        });
        webview.connect_resource_load_started(move |_webview, _resource, request| {
            let Some(uri) = request.uri() else { return };
            if !uri.as_str().contains("://claude.ai/api/") {
                return;
            }
            let Some(headers) = request.http_headers() else {
                return;
            };
            let Ok(mut map) = header_sink.lock() else {
                return;
            };
            headers.foreach(|name, value| {
                let key = name.to_ascii_lowercase();
                if transport::is_capturable_header(&key) {
                    map.insert(key, value.to_string());
                }
            });
        });

        if let Some(ctx) = webview.context() {
            if let Some(manager) = ctx.cookie_manager() {
                // WebKitGTK defaults to NoThirdParty. Cloudflare's Turnstile
                // and Google both use cross-origin iframes; blocking those
                // cookies makes "verify you are human" loop forever.
                manager.set_accept_policy(webkit2gtk::CookieAcceptPolicy::Always);
            }
            // ITP also blocks storage for the challenge iframe.
            if let Some(data_manager) = ctx.website_data_manager() {
                data_manager.set_itp_enabled(false);
            }
        }
        // Use a realistic, current Chrome user agent so Cloudflare treats the
        // in-app webview like a normal browser instead of blocking the default
        // WebKitGTK UA. Also allow JavaScript to open windows (Google login
        // popup) by enabling the setting and connecting the `create` signal.
        if let Some(settings) = WebViewExt::settings(&webview) {
            settings.set_user_agent(Some(LOGIN_USER_AGENT));
            settings.set_javascript_can_open_windows_automatically(true);
        }
        // Allow `window.open` / Google login popup by handling the `create` signal
        // and creating a new related webview inside a proper GTK window container.
        // This mirrors wry's implementation to avoid WebKit internal crashes.
        webview.connect_create(move |webview, action| {
            let url = action
                .request()
                .and_then(|request| request.uri())
                .map(|uri| uri.as_str().to_string())?;
            // Only allow popups on the same origin (accounts.google.com etc.)
            // to avoid leaking the login window's context to arbitrary sites.
            if !url.starts_with("https://accounts.google.com/")
                && !url.starts_with("https://claude.ai/")
            {
                return None;
            }
            // Get the toplevel window and application
            let toplevel = webview.toplevel()?;
            let window = toplevel.downcast::<gtk::ApplicationWindow>().ok()?;
            let app = window.application()?;

            // Create a new GTK window to host the popup webview
            let popup_window = gtk::ApplicationWindow::builder()
                .application(&app)
                .title(&url)
                .default_width(600)
                .default_height(700)
                .build();

            let box_ = gtk::Box::new(gtk::Orientation::Vertical, 0);
            popup_window.add(&box_);

            // Create webview with related_view so it shares cookies/session with opener
            let new_webview = webkit2gtk::WebView::builder().related_view(webview).build();

            // Apply settings (mirror wry's set_webview_settings)
            if let Some(settings) = WebViewExt::settings(&new_webview) {
                settings.set_enable_webgl(true);
                settings.set_enable_webaudio(true);
                settings.set_enable_page_cache(true);
                settings.set_user_agent(Some(LOGIN_USER_AGENT));
                settings.set_javascript_can_open_windows_automatically(true);
            }

            // Even though related_view normally shares the opener's context,
            // apply the same cookie policy explicitly in case WebKit gives the
            // popup its own context. Google's OAuth iframes need these.
            if let Some(ctx) = new_webview.context() {
                if let Some(manager) = ctx.cookie_manager() {
                    manager.set_accept_policy(webkit2gtk::CookieAcceptPolicy::Always);
                }
                if let Some(data_manager) = ctx.website_data_manager() {
                    data_manager.set_itp_enabled(false);
                }
            }

            // The popup is a raw GTK window with no Tauri label. Once it lands
            // back on claude.ai after OAuth, read the shared cookie jar, hand
            // the cookies to the watcher, and close the now-blank popup.
            let login_hint = login_hint_for_popup.clone();
            let popup_to_close = popup_window.clone();
            let reported = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let reported_in_popup = reported.clone();
            new_webview.connect_load_changed(move |view, event| {
                if event != webkit2gtk::LoadEvent::Finished {
                    return;
                }
                let Some(uri) = view.uri() else { return };
                let uri = uri.as_str();
                if !uri.starts_with("https://claude.ai/")
                    || uri.starts_with("https://claude.ai/login")
                {
                    return;
                }
                if reported_in_popup.swap(true, Ordering::SeqCst) {
                    return;
                }
                let Some(manager) = view.context().and_then(|ctx| ctx.cookie_manager()) else {
                    reported_in_popup.store(false, Ordering::SeqCst);
                    return;
                };
                let tx = login_hint.clone();
                let close_target = popup_to_close.clone();
                let retry = reported_in_popup.clone();
                manager.cookies(
                    "https://claude.ai/",
                    None::<&webkit2gtk::gio::Cancellable>,
                    move |result| {
                        let owned: Vec<(String, String)> = result
                            .unwrap_or_default()
                            .into_iter()
                            .filter_map(|mut cookie| match (cookie.name(), cookie.value()) {
                                (Some(name), Some(value)) if !value.is_empty() => {
                                    Some((name.to_string(), value.to_string()))
                                }
                                _ => None,
                            })
                            .collect();
                        // Intermediate OAuth pages on claude.ai have no session
                        // yet: keep the popup open and let a later navigation
                        // report the finished login.
                        if !owned.iter().any(|(name, _)| name == "sessionKey") {
                            retry.store(false, Ordering::SeqCst);
                            return;
                        }
                        let _ = tx.send(owned);
                        close_target.close();
                    },
                );
            });

            // Also capture headers from the popup webview (for Google OAuth flow)
            let captured_popup = captured_for_popup.clone();
            new_webview.connect_resource_load_started(move |_webview, _resource, request| {
                let Some(uri) = request.uri() else { return };
                if !uri.as_str().contains("://claude.ai/api/") {
                    return;
                }
                let Some(headers) = request.http_headers() else {
                    return;
                };
                let Ok(mut map) = captured_popup.lock() else {
                    return;
                };
                headers.foreach(|name, value| {
                    let key = name.to_ascii_lowercase();
                    if transport::is_capturable_header(&key) {
                        map.insert(key, value.to_string());
                    }
                });
            });

            // The popup is a raw GTK window with no Tauri label and its page
            // can go blank before a final load event fires. Poll its cookie
            // jar independently: as soon as a session exists, report it to the
            // watcher. The watcher saves the account and sets `login_done`,
            // which closes this window on a later tick.
            let timer_hint = login_hint_for_popup.clone();
            let timer_window = popup_window.clone();
            let timer_done = login_done_for_popup.clone();
            let timer_generation = generation_for_popup;
            let weak_view = new_webview.downgrade();
            let reported_in_timer = Arc::new(std::sync::atomic::AtomicBool::new(false));
            gtk::glib::timeout_add_seconds_local(1, move || {
                if timer_done.load(Ordering::SeqCst)
                    || LOGIN_GENERATION.load(Ordering::SeqCst) != timer_generation
                {
                    timer_window.close();
                    return gtk::glib::ControlFlow::Break;
                }
                if reported_in_timer.load(Ordering::SeqCst) {
                    return gtk::glib::ControlFlow::Continue;
                }
                let Some(view) = weak_view.upgrade() else {
                    return gtk::glib::ControlFlow::Break;
                };
                let Some(manager) = view.context().and_then(|ctx| ctx.cookie_manager()) else {
                    return gtk::glib::ControlFlow::Continue;
                };
                let tx = timer_hint.clone();
                let reported = reported_in_timer.clone();
                manager.cookies(
                    "https://claude.ai/",
                    None::<&webkit2gtk::gio::Cancellable>,
                    move |result| {
                        let owned: Vec<(String, String)> = result
                            .unwrap_or_default()
                            .into_iter()
                            .filter_map(|mut cookie| match (cookie.name(), cookie.value()) {
                                (Some(name), Some(value)) if !value.is_empty() => {
                                    Some((name.to_string(), value.to_string()))
                                }
                                _ => None,
                            })
                            .collect();
                        if owned.iter().any(|(name, _)| name == "sessionKey") {
                            reported.store(true, Ordering::SeqCst);
                            let _ = tx.send(owned);
                        }
                    },
                );
                gtk::glib::ControlFlow::Continue
            });

            // Attach handlers (mirror wry's attach_handlers)
            // window.close() - destroy webview when popup closes
            new_webview.connect_close(move |w| unsafe { w.destroy() });

            // Add webview to the container
            box_.pack_start(&new_webview, true, true, 0);
            new_webview.show();
            popup_window.show_all();

            // Return the webview as a widget
            new_webview.upcast_ref::<gtk::Widget>().clone().into()
        });
        webview.load_uri("https://claude.ai/login");
    });

    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut logged_wait = false;
        let mut last_url = String::new();
        let mut challenge_ticks = 0u32;
        let mut pending_popup_cookies: Option<Vec<(String, String)>> = None;
        loop {
            if LOGIN_GENERATION.load(Ordering::SeqCst) != generation {
                login_done_for_watcher.store(true, Ordering::SeqCst);
                break;
            }
            // Wake on a popup report or just poll. Detection is cookie-first:
            // after OAuth the window often stays blank on /login while the
            // session cookie has already been set.
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                Some(cookies) = login_hint_rx.recv() => {
                    pending_popup_cookies = Some(cookies);
                }
            }
            if LOGIN_GENERATION.load(Ordering::SeqCst) != generation {
                login_done_for_watcher.store(true, Ordering::SeqCst);
                break;
            }
            let Some(win) = app2.get_webview_window("login") else {
                // The user closed the login window; close orphan popups too.
                login_done_for_watcher.store(true, Ordering::SeqCst);
                break;
            };
            let win2 = win.clone();
            if let Ok(current) = win.url() {
                let url = current.to_string();
                if url != last_url {
                    tracing::info!(url = %url, "login window url");
                    last_url = url;
                }
            }

            // WebKitGTK cannot solve claude.ai's Cloudflare Turnstile. If the
            // window stays on the challenge, stop it instead of looping
            // forever and point the user at the browser-import flow.
            let on_challenge = last_url.contains("challenge_redirect")
                || last_url.contains("/cdn-cgi/challenge-platform")
                || last_url.contains("__cf_chl_");
            if on_challenge {
                challenge_ticks += 1;
                if challenge_ticks >= 10 {
                    tracing::warn!(url = %last_url, "in-app login blocked by Cloudflare");
                    login_done_for_watcher.store(true, Ordering::SeqCst);
                    let _ = app2.emit(
                        "login-blocked",
                        "Cloudflare blocked the in-app login. Add the account by importing a session from your browser.",
                    );
                    let _ = win.close();
                    break;
                }
            } else {
                challenge_ticks = 0;
            }

            // Popup cookies first, then the login window's own jar. Both are
            // read from the same incognito context. A oneshot keeps the GTK
            // main thread free; blocking_send here can stall the UI until the
            // async receiver is polled.
            let mut cookies = pending_popup_cookies.take().unwrap_or_default();
            if !cookies.iter().any(|(name, _)| name == "sessionKey") {
                let (tx, rx) = tokio::sync::oneshot::channel::<Vec<(String, String)>>();
                let scheduled = win.with_webview(move |webview| {
                    let webview = webview.inner();
                    if let Some(manager) = webview.context().and_then(|ctx| ctx.cookie_manager()) {
                        manager.cookies(
                            "https://claude.ai/",
                            None::<&webkit2gtk::gio::Cancellable>,
                            move |result| {
                                let owned: Vec<(String, String)> = result
                                    .unwrap_or_default()
                                    .into_iter()
                                    .filter_map(|mut cookie| {
                                        match (cookie.name(), cookie.value()) {
                                            (Some(name), Some(value)) if !value.is_empty() => {
                                                Some((name.to_string(), value.to_string()))
                                            }
                                            _ => None,
                                        }
                                    })
                                    .collect();
                                let _ = tx.send(owned);
                            },
                        );
                    }
                });
                if scheduled.is_ok() {
                    if let Ok(Ok(from_window)) =
                        tokio::time::timeout(Duration::from_secs(4), rx).await
                    {
                        cookies = from_window;
                    }
                }
            }

            let has_session = cookies.iter().any(|(name, _)| name == "sessionKey");
            let mut parts = Vec::new();
            for (name, value) in cookies {
                parts.push(format!("{}={}", name, value));
            }
            let cookie_str = parts.join("; ");
            if !has_session {
                if !logged_wait {
                    logged_wait = true;
                    tracing::info!(url = %last_url, "waiting for a sessionKey cookie");
                }
                continue;
            }

            // Give the web app a moment to issue its first authenticated API
            // calls so we can capture the exact client headers it sends.
            for _ in 0..6 {
                let have_client_headers = captured
                    .lock()
                    .map(|map| {
                        map.contains_key("anthropic-client-build")
                            || map.contains_key("anthropic-client-sha")
                    })
                    .unwrap_or(false);
                if have_client_headers {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let captured_map = captured.lock().map(|map| map.clone()).unwrap_or_default();
            let session = transport::SessionHeaders::from_captured(&captured_map, &cookie_str);

            let client = transport::client();
            let auth = transport::Auth::new(&cookie_str, Some(&session));
            let (org_result, profile) = tokio::join!(
                transport::fetch_org_id(&client, auth),
                transport::fetch_account_profile(&client, auth)
            );
            if let Err(e) = &org_result {
                tracing::warn!(
                    error = %logging::redact(&e.friendly()),
                    "org lookup during login failed"
                );
            }
            let org = org_result.ok();
            let label = profile.unwrap_or_else(|| "Claude account".to_string());

            tracing::info!(
                url = %last_url,
                cookies = parts.len(),
                headers = captured_map.len(),
                org_resolved = org.is_some(),
                "login detected"
            );

            match save_account(&label, &cookie_str, org.as_deref(), &session) {
                Ok(id) => {
                    tracing::info!(account_id = %id, "account saved");
                    let _ = app2.emit("accounts-updated", ());
                    login_done_for_watcher.store(true, Ordering::SeqCst);
                    let _ = win2.close();
                    break;
                }
                Err(e) => tracing::error!(error = %logging::redact(&e), "failed to save account"),
            }
        }
    });
    Ok(())
}

// ---------------------------------------------------------------- chat commands

#[tauri::command]
async fn send_message(
    app: AppHandle,
    conversation_id: String,
    content: String,
) -> Result<String, String> {
    chat::run(app, conversation_id, content, chat::Mode::New).await
}

#[tauri::command]
async fn regenerate(app: AppHandle, conversation_id: String) -> Result<String, String> {
    chat::run(app, conversation_id, String::new(), chat::Mode::Regenerate).await
}

#[tauri::command]
fn stop_generation(conversation_id: String) -> Result<bool, String> {
    Ok(chat::request_stop(&conversation_id))
}

// ------------------------------------------------------------------ settings

#[tauri::command]
fn get_settings() -> settings::Settings {
    settings::load()
}

#[tauri::command]
fn get_models() -> Vec<models::ModelSpec> {
    models::catalog().to_vec()
}

/// Persist the model picker choice. Kept separate from `set_settings` so
/// changing the model cannot clobber other fields (or vice versa).
#[tauri::command]
fn set_model(app: AppHandle, model: String, effort: String) -> Result<settings::Settings, String> {
    if models::find(&model).is_none() {
        return Err(format!("Unknown model: {model}"));
    }
    if !models::is_selectable(&model) {
        return Err(format!("{model} needs a Pro, Max, or Ultra plan"));
    }
    let mut current = settings::load();
    current.model = model;
    current.effort = effort;
    let saved = settings::save(current)?;
    let _ = app.emit("settings-updated", &saved);
    tracing::info!(model = %saved.model, effort = %saved.effort, "model preference saved");
    Ok(saved)
}

#[tauri::command]
fn set_settings(
    app: AppHandle,
    settings: settings::Settings,
) -> Result<settings::Settings, String> {
    let saved = settings::save(settings)?;
    let _ = app.emit("settings-updated", &saved);
    tracing::info!(
        theme = %saved.theme,
        transport = %saved.transport_mode,
        account_selection = %saved.account_selection,
        model = %saved.model,
        effort = %saved.effort,
        cooldown_minutes = saved.default_cooldown_minutes,
        rotations = saved.max_rotations_per_message,
        context_messages = saved.context_messages_after_rotation,
        debug_trace = saved.debug_trace,
        "settings saved"
    );
    Ok(saved)
}

#[tauri::command]
fn set_theme(app: AppHandle, theme: String) -> Result<settings::Settings, String> {
    let mut current = settings::load();
    current.theme = theme;
    let saved = settings::save(current)?;
    let _ = app.emit("settings-updated", &saved);
    Ok(saved)
}

#[tauri::command]
fn set_transport_mode(app: AppHandle, mode: String) -> Result<settings::Settings, String> {
    let mut current = settings::load();
    current.transport_mode = mode;
    let saved = settings::save(current)?;
    let _ = app.emit("settings-updated", &saved);
    Ok(saved)
}

#[tauri::command]
fn open_log_folder() -> Result<String, String> {
    let dir = logging::log_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not create log folder: {e}"))?;
    let opened = std::process::Command::new("xdg-open")
        .arg(&dir)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
        || std::process::Command::new("gio")
            .arg("open")
            .arg(&dir)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
    if !opened {
        tracing::warn!(path = %dir.display(), "no file manager opener available");
    }
    Ok(dir.display().to_string())
}

fn main() {
    logging::init();

    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    match db::init_db(&db_path()) {
        Ok(_) => tracing::info!(path = %db_path().display(), "database initialized"),
        Err(e) => tracing::error!(error = %e, "database initialization failed"),
    }

    let app = tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            add_account,
            import_from_browser,
            import_session,
            open_login_browser,
            send_message,
            regenerate,
            stop_generation,
            test_emit,
            create_conversation,
            list_conversations,
            delete_conversation,
            rename_conversation,
            get_messages,
            list_accounts,
            set_account_enabled,
            remove_account,
            validate_account,
            get_settings,
            get_models,
            set_model,
            set_settings,
            set_theme,
            set_transport_mode,
            open_log_folder
        ])
        .setup(|app| {
            let builder = WebviewWindowBuilder::new(app.handle(), "main", WebviewUrl::default())
                .title("Claude Pool")
                .inner_size(1080.0, 760.0)
                .min_inner_size(780.0, 520.0)
                .decorations(false);
            let builder = if let Some(icon) = window_icon() {
                builder.icon(icon).expect("window icon is a valid PNG")
            } else {
                builder
            };
            builder.build()?;
            session_guard::spawn(app.handle().clone());
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|_app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            logging::shutdown();
        }
    });
}
