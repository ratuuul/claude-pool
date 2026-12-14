use crate::{db, handoff, logging, pool, settings, transport, vault};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

static STOP_FLAGS: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
static LEASES: OnceLock<Mutex<pool::Leases>> = OnceLock::new();

/// A 429 from the completion endpoint is often transient (a burst or a shared
/// IP), so it gets a short cooldown instead of the hour reserved for a genuinely
/// exhausted usage window.
const TRANSIENT_RATE_LIMIT_COOLDOWN_SECS: i64 = 90;

fn stop_flags() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    STOP_FLAGS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn leases() -> &'static Mutex<pool::Leases> {
    LEASES.get_or_init(|| Mutex::new(pool::Leases::default()))
}

/// Holds one account for the duration of an attempt. Dropping it (on success,
/// failure, cancellation or panic) immediately frees the account for other
/// turns, so concurrent conversations never share a session.
struct AccountLease {
    account_id: String,
}

impl AccountLease {
    fn acquire(account_id: &str) -> Option<Self> {
        let mut leases = leases().lock().ok()?;
        leases.try_acquire(account_id).then(|| Self {
            account_id: account_id.to_string(),
        })
    }
}

impl Drop for AccountLease {
    fn drop(&mut self) {
        if let Ok(mut leases) = leases().lock() {
            leases.release(&self.account_id);
        }
    }
}

/// Set by the stop button; read cooperatively by the streaming transport.
pub fn request_stop(conversation_id: &str) -> bool {
    let flags = match stop_flags().lock() {
        Ok(flags) => flags,
        Err(_) => return false,
    };
    match flags.get(conversation_id) {
        Some(flag) => {
            flag.store(true, Ordering::SeqCst);
            true
        }
        None => false,
    }
}

/// Removes the cancellation flag when a turn ends.
struct CancelGuard {
    conversation_id: String,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Ok(mut flags) = stop_flags().lock() {
            flags.remove(&self.conversation_id);
        }
    }
}

fn open_db() -> Result<rusqlite::Connection, String> {
    crate::open_db()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Append the supplied content as a new user turn.
    New,
    /// Drop the last assistant reply (if any) and answer the last user turn
    /// again without duplicating it.
    Regenerate,
}

/// Build conversation affinity hints for sticky selection. Without a
/// conversation (a brand-new chat) there is nothing to be sticky to.
fn affinity_for(conversation_id: Option<&str>) -> pool::Affinity {
    let Some(conv_id) = conversation_id else {
        return pool::Affinity::default();
    };
    let Ok(conn) = open_db() else {
        return pool::Affinity::default();
    };
    pool::Affinity {
        last_account_id: db::get_last_account(&conn, conv_id).ok().flatten(),
        link_cursors: db::list_link_cursors(&conn, conv_id)
            .unwrap_or_default()
            .into_iter()
            .collect(),
    }
}

/// A snapshot of the pool with enough detail to explain why a send could not
/// start: an empty list because everyone is busy, cooling down, or genuinely
/// signed out are very different situations.
struct CandidatePool {
    free: Vec<pool::AccountCandidate>,
    busy: usize,
    cooling: usize,
    needs_login: usize,
    disabled: usize,
    unavailable: usize,
}

fn select_candidates(
    affinity: Option<&pool::Affinity>,
    sticky: bool,
) -> Result<CandidatePool, String> {
    let conn = open_db()?;
    let accounts = db::list_accounts(&conn).map_err(|e| e.to_string())?;
    let now = db::now_secs();
    let leases_guard = leases().lock().ok();
    let mut pool = CandidatePool {
        free: Vec::new(),
        busy: 0,
        cooling: 0,
        needs_login: 0,
        disabled: 0,
        unavailable: 0,
    };

    let candidates: Vec<pool::AccountCandidate> = accounts
        .iter()
        .cloned()
        .map(pool::AccountCandidate::from)
        .collect();
    let usable = match (sticky, affinity) {
        (true, Some(affinity)) => pool::select_for_conversation(candidates, now, affinity),
        _ => pool::select_accounts(candidates, now),
    };
    for candidate in usable {
        let busy = leases_guard
            .as_ref()
            .map(|leases| leases.is_busy(&candidate.id))
            .unwrap_or(false);
        if busy {
            pool.busy += 1;
        } else {
            pool.free.push(candidate);
        }
    }

    for account in accounts {
        let candidate = pool::AccountCandidate::from(account);
        if !candidate.enabled {
            pool.disabled += 1;
        } else if !pool::is_usable(&candidate, now) {
            match candidate.status.as_str() {
                "cooldown" => pool.cooling += 1,
                "needs_login" => pool.needs_login += 1,
                _ => pool.unavailable += 1,
            }
        }
    }

    Ok(pool)
}

fn no_account_message(pool: &CandidatePool) -> String {
    if !pool.free.is_empty() {
        return String::new();
    }
    if pool.busy > 0 {
        "All accounts are busy with another reply. Try again in a moment.".into()
    } else if pool.cooling > 0 {
        "All accounts are cooling down after a rate limit. Try again shortly.".into()
    } else if pool.needs_login > 0 {
        "The saved Claude session was rejected. Open Accounts and click Validate, or add the account again.".into()
    } else if pool.disabled > 0 {
        "Every usable account is turned off. Open Accounts and turn one on.".into()
    } else if pool.unavailable > 0 {
        "No usable accounts. Open Accounts and check the account status.".into()
    } else {
        "No available accounts. Add an account first.".into()
    }
}

/// Accounts can be left `needs_login` by an old bug, a transient 403, or a
/// stale remote check. Re-check them with the lightweight organizations
/// endpoint before telling the user to log in again; if the session still
/// works, put it straight back in the pool.
async fn recover_stale_sessions(client: &reqwest::Client) -> usize {
    let accounts =
        match open_db().and_then(|conn| db::list_accounts(&conn).map_err(|e| e.to_string())) {
            Ok(accounts) => accounts,
            Err(_) => return 0,
        };

    let mut recovered = 0;
    for account in accounts
        .into_iter()
        .filter(|a| a.enabled && a.status == "needs_login")
    {
        let Some((cookie, mut session)) = crate::load_verified_session(&account.id).await else {
            continue;
        };
        if session.needs_identity() {
            let identity = {
                let probe = transport::Auth::new(&cookie, Some(&session));
                transport::fetch_client_identity_cached(client, probe)
                    .await
                    .ok()
            };
            if let Some(identity) = identity {
                session.apply_identity(&identity);
                vault::save_headers(&account.id, &session.to_json());
            }
        }
        let auth = transport::Auth::new(&cookie, Some(&session));
        match transport::fetch_org_id(client, auth).await {
            Ok(org) => {
                if let Ok(conn) = open_db() {
                    let _ = db::set_org_id(&conn, &account.id, &org);
                    let _ = db::mark_success(&conn, &account.id, db::now_secs());
                }
                recovered += 1;
                tracing::info!(account_id = %account.id, "stale account session recovered");
            }
            Err(e) => {
                if matches!(&e, transport::TransportError::SessionExpired)
                    && crate::session_guard::resync_from_browsers(&account.id).await
                {
                    recovered += 1;
                    tracing::info!(
                        account_id = %account.id,
                        "needs-login account recovered from a local browser session"
                    );
                    continue;
                }
                tracing::debug!(
                    account_id = %account.id,
                    error = %logging::redact(&e.friendly()),
                    "session recovery check failed"
                );
            }
        }
    }
    recovered
}

fn apply_attempt_failure(
    conn: &rusqlite::Connection,
    account_id: &str,
    error: &transport::TransportError,
    default_cooldown_secs: i64,
) {
    match error {
        transport::TransportError::RateLimited { retry_after } => {
            let secs = retry_after
                .filter(|secs| *secs > 0)
                .map(|secs| secs as i64)
                .unwrap_or(default_cooldown_secs)
                .clamp(5, 3600);
            let _ = db::mark_rate_limited(conn, account_id, db::now_secs() + secs);
        }
        transport::TransportError::SessionExpired => {
            let _ = db::mark_needs_login(conn, account_id);
        }
        // A Cloudflare challenge is not an expired login and not an account
        // fault. Leave the status untouched so repeated challenges can never
        // push a healthy session toward the failure ceiling or force the user
        // to validate/log in again.
        transport::TransportError::Challenge => {}
        _ => {
            let _ = db::mark_failure(conn, account_id);
        }
    }
}

/// Run one chat turn, persisting the assistant reply and streaming deltas.
pub async fn run(
    app: AppHandle,
    conversation_id: String,
    content: String,
    mode: Mode,
) -> Result<String, String> {
    let settings = settings::load();
    if settings.transport_mode == "webkit" {
        tracing::warn!("WebKit transport requested but unavailable; using HTTP streaming");
    }
    tracing::info!(transport = %settings.transport_mode, "chat transport selected");
    let client = transport::client();

    // A brand-new chat has no links or last account yet, so affinity only
    // applies to an existing conversation. The account check still happens
    // before anything is written.
    let affinity_conv = match mode {
        Mode::Regenerate => Some(conversation_id.clone()),
        Mode::New => {
            if conversation_id.is_empty() || conversation_id == "new" {
                None
            } else {
                open_db()
                    .ok()
                    .and_then(|conn| db::conversation_exists(&conn, &conversation_id).ok())
                    .filter(|exists| *exists)
                    .map(|_| conversation_id.clone())
            }
        }
    };
    let sticky = settings.account_selection == "sticky";
    let mut affinity = affinity_for(affinity_conv.as_deref());
    let mut pool_state = select_candidates(Some(&affinity), sticky)?;
    if pool_state.free.is_empty()
        && pool_state.needs_login > 0
        && recover_stale_sessions(&client).await > 0
    {
        affinity = affinity_for(affinity_conv.as_deref());
        pool_state = select_candidates(Some(&affinity), sticky)?;
    }
    let no_accounts = no_account_message(&pool_state);
    if pool_state.free.is_empty() {
        return Err(no_accounts.clone());
    }
    let candidates = pool_state.free;

    let (conv_id, user_msg_id, user_seq, content) = match mode {
        Mode::New => {
            let content = content.trim().to_string();
            if content.is_empty() {
                return Err("Message is empty.".into());
            }
            let conn = open_db()?;
            let conv_id = if conversation_id.is_empty() || conversation_id == "new" {
                db::create_conversation(&conn, "").map_err(|e| e.to_string())?
            } else if db::conversation_exists(&conn, &conversation_id).map_err(|e| e.to_string())? {
                conversation_id.clone()
            } else {
                return Err("Conversation not found.".into());
            };

            let appended = db::append_message_full(&conn, &conv_id, "user", &content, None, None)
                .map_err(|e| e.to_string())?;
            let _ = db::set_title_if_empty(&conn, &conv_id, &content);
            let _ = db::touch_conversation(&conn, &conv_id);
            (conv_id, appended.id, appended.seq, content)
        }
        Mode::Regenerate => {
            let conn = open_db()?;
            if !db::conversation_exists(&conn, &conversation_id).map_err(|e| e.to_string())? {
                return Err("Conversation not found.".into());
            }
            let mut history =
                db::list_messages(&conn, &conversation_id).map_err(|e| e.to_string())?;
            // Only drop an assistant reply that is actually the latest message.
            // If the previous turn was stopped before producing text, the last
            // message is the user turn and nothing should be deleted.
            if history.last().map(|m| m.role.as_str()) == Some("assistant") {
                if let Some(last) = history.pop() {
                    db::delete_message(&conn, &last.id).map_err(|e| e.to_string())?;
                }
            }
            let last_user = db::last_message_by_role(&conn, &conversation_id, "user")
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "There is nothing to regenerate.".to_string())?;
            let _ = db::touch_conversation(&conn, &conversation_id);
            (
                conversation_id,
                last_user.id,
                last_user.seq,
                last_user.content,
            )
        }
    };

    // Load once for the whole turn: the brief for each account is derived from
    // this snapshot plus its own cursor.
    let history = {
        let conn = open_db()?;
        db::list_messages(&conn, &conv_id).map_err(|e| e.to_string())?
    };

    let _ = app.emit(
        "chat-event",
        serde_json::json!({
            "type": "start",
            "conversationId": conv_id,
            "messageId": user_msg_id
        }),
    );
    tracing::info!(
        conversation_id = %conv_id,
        accounts = candidates.len(),
        chars = content.chars().count(),
        mode = ?mode,
        "chat turn started"
    );

    let cancel = Arc::new(AtomicBool::new(false));
    if let Ok(mut flags) = stop_flags().lock() {
        // If a previous turn on this conversation is still alive, stop it.
        if let Some(previous) = flags.insert(conv_id.clone(), cancel.clone()) {
            previous.store(true, Ordering::SeqCst);
        }
    }
    let _cancel_guard = CancelGuard {
        conversation_id: conv_id.clone(),
    };

    let mut last_error: Option<String> = None;
    let mut busy_skips = 0usize;
    let cooldown_secs = settings.cooldown_secs();
    let attempts = candidates
        .len()
        .min(settings.max_rotations_per_message as usize);

    for (idx, account) in candidates.iter().take(attempts).enumerate() {
        // Another conversation may already be streaming from this account.
        // Skip it rather than interleaving two turns on one session.
        let Some(_lease) = AccountLease::acquire(&account.id) else {
            busy_skips += 1;
            tracing::debug!(account_id = %account.id, "account busy, skipping");
            continue;
        };
        let Some((cookie, mut session)) = crate::load_verified_session(&account.id).await else {
            last_error = Some("Stored session missing for an account. Re-add it.".into());
            continue;
        };
        // A bare imported session has no web-client build identity and gets
        // rate-limited after one completion. Repair it from the public shell
        // and persist the result so every later turn sends the full identity.
        if session.needs_identity() {
            let identity = {
                let probe = transport::Auth::new(&cookie, Some(&session));
                transport::fetch_client_identity_cached(&client, probe)
                    .await
                    .ok()
            };
            if let Some(identity) = identity {
                session.apply_identity(&identity);
                vault::save_headers(&account.id, &session.to_json());
                tracing::info!(account_id = %account.id, "client identity refreshed");
            }
        }
        let auth = transport::Auth::new(&cookie, Some(&session));

        tracing::info!(account_id = %account.id, "account selected");

        // Resolve org id (cached per account, refreshed when absent).
        let org_id = match open_db()
            .ok()
            .and_then(|conn| db::get_org_id(&conn, &account.id).ok().flatten())
        {
            Some(org) => org,
            None => match transport::fetch_org_id(&client, auth).await {
                Ok(org) => {
                    if let Ok(conn) = open_db() {
                        let _ = db::set_org_id(&conn, &account.id, &org);
                    }
                    org
                }
                Err(e) => {
                    if let Ok(conn) = open_db() {
                        apply_attempt_failure(
                            &conn,
                            &account.id,
                            &e,
                            TRANSIENT_RATE_LIMIT_COOLDOWN_SECS,
                        );
                    }
                    if matches!(&e, transport::TransportError::SessionExpired)
                        && crate::session_guard::resync_from_browsers(&account.id).await
                    {
                        tracing::info!(
                            account_id = %account.id,
                            "expired session recovered from a local browser"
                        );
                    }
                    tracing::warn!(
                        account_id = %account.id,
                        error = %logging::redact(&e.friendly()),
                        "org lookup failed"
                    );
                    last_error = Some(e.friendly());
                    continue;
                }
            },
        };

        // Reuse this account's remote thread and sync cursor, or start a fresh
        // thread. A fresh thread has cursor 0, so the handoff briefs the whole
        // visible history (budgeted).
        let existing = open_db().ok().and_then(|conn| {
            db::get_link_info(&conn, &conv_id, &account.id)
                .ok()
                .flatten()
        });

        // New local conversations are created by the completion endpoint from
        // a client UUID, exactly like the web client's "new chat" request. This
        // avoids the separate create endpoint, which can return 403 for reasons
        // unrelated to the session (and used to log healthy accounts out). The
        // link is stored only after a successful turn, so a failed attempt can
        // never leave a dangling remote id.
        let (mut remote_id, mut synced_seq, mut link_is_new, mut needs_server_create) =
            match existing {
                Some(link) => (link.remote_conversation_id, link.synced_seq, false, false),
                None => (uuid::Uuid::new_v4().to_string(), 0, true, true),
            };

        let assistant_id = uuid::Uuid::new_v4().to_string();
        let mut conversation_retry = false;
        let mut rate_retries = 0u32;

        let result = loop {
            // Build the brief for this attempt, after the link is known. An
            // account that already has the user turn gets zero handoff text.
            let prompt = match handoff::build_prompt(
                &history,
                if link_is_new { None } else { Some(&remote_id) },
                synced_seq,
                user_seq,
                settings.context_messages_after_rotation,
            ) {
                Some(context) => format!("{context}\n\n{content}"),
                None => content.clone(),
            };

            let mut emitted = false;
            let emit_app = app.clone();
            let emit_conv = conv_id.clone();
            let emit_msg = assistant_id.clone();
            let think_app = app.clone();
            let think_conv = conv_id.clone();

            let result = transport::stream_completion(
                &client,
                transport::CompletionRequest {
                    org_id: &org_id,
                    conv_id: &remote_id,
                    prompt: &prompt,
                    model: &settings.model,
                    effort: &settings.effort,
                    auth,
                    create_params: needs_server_create,
                    cancel: Some(cancel.as_ref()),
                },
                |delta: &str| {
                    emitted = true;
                    let _ = emit_app.emit(
                        "chat-event",
                        serde_json::json!({
                            "type": "delta",
                            "conversationId": emit_conv,
                            "messageId": emit_msg,
                            "text": delta
                        }),
                    );
                },
                |thought: &str| {
                    let _ = think_app.emit(
                        "chat-event",
                        serde_json::json!({
                            "type": "thinking",
                            "conversationId": think_conv,
                            "text": thought
                        }),
                    );
                },
            )
            .await;

            match result {
                Err(transport::TransportError::RateLimited { retry_after })
                    if !emitted && rate_retries < 2 =>
                {
                    let delay = retry_after
                        .filter(|secs| *secs > 0)
                        .unwrap_or(1 + u64::from(rate_retries) * 2);
                    if delay > 10 {
                        break Err(transport::TransportError::RateLimited { retry_after });
                    }
                    rate_retries += 1;
                    tracing::warn!(
                        account_id = %account.id,
                        delay,
                        "transient rate limit; retrying the same account"
                    );
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                    continue;
                }
                Err(transport::TransportError::ConversationNotFound)
                    if !emitted && !conversation_retry =>
                {
                    conversation_retry = true;
                    if let Ok(conn) = open_db() {
                        let _ = db::delete_link(&conn, &conv_id, &account.id);
                    }
                    remote_id = uuid::Uuid::new_v4().to_string();
                    synced_seq = 0;
                    link_is_new = true;
                    needs_server_create = true;
                    tracing::warn!(
                        account_id = %account.id,
                        "remote conversation missing; retrying with a fresh thread"
                    );
                    continue;
                }
                other => break other,
            }
        };

        match result {
            Ok(outcome) => {
                let confirmed_id = outcome
                    .remote_conversation_id
                    .clone()
                    .unwrap_or_else(|| remote_id.clone());
                let assistant = if !outcome.text.is_empty() {
                    open_db().ok().and_then(|conn| {
                        let appended = db::append_message_full(
                            &conn,
                            &conv_id,
                            "assistant",
                            &outcome.text,
                            Some(&account.id),
                            Some(&confirmed_id),
                        )
                        .ok()?;
                        let _ = db::touch_conversation(&conn, &conv_id);
                        Some(appended)
                    })
                } else {
                    None
                };

                if let Ok(conn) = open_db() {
                    if !confirmed_id.is_empty() {
                        let _ = db::set_link(&conn, &conv_id, &account.id, &confirmed_id);
                        // Advance only after the remote thread accepted the
                        // turn, so a failed attempt leaves the cursor intact.
                        if let Some(assistant) = &assistant {
                            let _ = db::set_link_synced_seq(
                                &conn,
                                &conv_id,
                                &account.id,
                                assistant.seq,
                            );
                        }
                    }
                    let _ = db::set_last_account(&conn, &conv_id, &account.id);
                    if outcome.limit_exhausted {
                        let _ = db::mark_rate_limited(
                            &conn,
                            &account.id,
                            db::now_secs() + cooldown_secs,
                        );
                    } else {
                        let _ = db::mark_success(&conn, &account.id, db::now_secs());
                    }
                }

                let _ = app.emit(
                    "chat-event",
                    serde_json::json!({
                        "type": "done",
                        "conversationId": conv_id,
                        "messageId": assistant_id,
                        "accountId": account.id,
                        "limitExhausted": outcome.limit_exhausted,
                        "stopped": outcome.stopped,
                        "text": outcome.text
                    }),
                );
                tracing::info!(
                    conversation_id = %conv_id,
                    account_id = %account.id,
                    chars = outcome.text.len(),
                    stopped = outcome.stopped,
                    limit_exhausted = outcome.limit_exhausted,
                    "chat turn finished"
                );
                return Ok(outcome.text);
            }
            Err(e) => {
                // A completion-level 401/403 is not enough to declare the
                // session dead. Confirm with the lightweight organizations
                // endpoint first; a stale request or a Cloudflare challenge
                // must never flip a healthy account to needs_login.
                let mut error = e;
                let previous_friendly = error.friendly();
                if error == transport::TransportError::SessionExpired {
                    match transport::fetch_org_id(&client, auth).await {
                        Ok(org) => {
                            if let Ok(conn) = open_db() {
                                let _ = db::set_org_id(&conn, &account.id, &org);
                            }
                            tracing::warn!(
                                account_id = %account.id,
                                "completion reported an expired session, but /organizations still accepts it"
                            );
                            error = transport::TransportError::Other(
                                "Claude rejected this request, but the saved session is still valid. Try again."
                                    .into(),
                            );
                        }
                        Err(verify) => {
                            error = match verify {
                                transport::TransportError::SessionExpired => {
                                    transport::TransportError::SessionExpired
                                }
                                transport::TransportError::Challenge => {
                                    transport::TransportError::Challenge
                                }
                                other => transport::TransportError::Other(format!(
                                    "{} (session check: {})",
                                    previous_friendly,
                                    other.friendly()
                                )),
                            };
                        }
                    }
                }

                if let Ok(conn) = open_db() {
                    if error == transport::TransportError::ConversationNotFound {
                        let _ = db::delete_link(&conn, &conv_id, &account.id);
                    }
                    apply_attempt_failure(
                        &conn,
                        &account.id,
                        &error,
                        TRANSIENT_RATE_LIMIT_COOLDOWN_SECS,
                    );
                }
                if matches!(&error, transport::TransportError::SessionExpired)
                    && crate::session_guard::resync_from_browsers(&account.id).await
                {
                    tracing::info!(
                        account_id = %account.id,
                        "expired session recovered from a local browser"
                    );
                }
                last_error = Some(error.friendly());
                tracing::warn!(
                    conversation_id = %conv_id,
                    account_id = %account.id,
                    error = %logging::redact(&error.friendly()),
                    "chat attempt failed"
                );

                if idx + 1 < attempts {
                    if let Some(next) = candidates.get(idx + 1) {
                        let _ = app.emit(
                            "chat-event",
                            serde_json::json!({
                                "type": "rotated",
                                "conversationId": conv_id,
                                "fromAccountId": account.id,
                                "toAccountId": next.id,
                                "reason": error.friendly()
                            }),
                        );
                    }
                }
            }
        }
    }

    let message = last_error.unwrap_or_else(|| {
        if busy_skips > 0 {
            "All accounts are busy with another reply. Try again in a moment.".to_string()
        } else if !no_accounts.is_empty() {
            no_accounts.clone()
        } else {
            "No available accounts. Add an account first.".to_string()
        }
    });
    let _ = app.emit(
        "chat-event",
        serde_json::json!({
            "type": "error",
            "conversationId": conv_id,
            "code": "SEND_FAILED",
            "message": message,
            "retryable": true
        }),
    );
    tracing::error!(
        conversation_id = %conv_id,
        error = %logging::redact(&message),
        "chat turn failed"
    );
    Err(message)
}
