use rusqlite::{Connection, OptionalExtension};
use std::path::PathBuf;

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map([], |r| r.get::<_, String>(1))?;
    let found = names.filter_map(|r| r.ok()).any(|name| name == column);
    Ok(found)
}

/// Give every pre-cursor message a stable, per-conversation sequence number.
/// Ordering matches the old `created_at, rowid` display order.
fn backfill_message_seq(conn: &Connection) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT id, conversation_id FROM messages
         ORDER BY conversation_id ASC, created_at ASC, rowid ASC",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .filter_map(|r| r.ok())
        .collect();
    drop(stmt);

    let mut current = String::new();
    let mut seq = 0i64;
    for (id, conversation_id) in rows {
        if conversation_id != current {
            current = conversation_id;
            seq = 0;
        }
        seq += 1;
        conn.execute(
            "UPDATE messages SET seq=?1 WHERE id=?2",
            rusqlite::params![seq, id],
        )?;
    }
    Ok(())
}

/// Existing links have never tracked a cursor. Anchor each one at the account's
/// latest own reply (or 0 if it never answered) so the first send after the
/// migration only briefs what the account actually missed, instead of replaying
/// its own history.
fn backfill_link_cursors(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "UPDATE conversation_links
         SET synced_seq = COALESCE((
             SELECT MAX(m.seq) FROM messages m
             WHERE m.conversation_id = conversation_links.conversation_id
               AND m.account_id = conversation_links.account_id
               AND m.role = 'assistant'
         ), 0);",
    )?;
    Ok(())
}

pub fn init_db(path: &PathBuf) -> Result<Connection, rusqlite::Error> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS accounts (
            id TEXT PRIMARY KEY,
            label TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'active',
            cooldown_until INTEGER,
            failure_count INTEGER NOT NULL DEFAULT 0,
            last_used INTEGER,
            created_at INTEGER NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS conversations (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            last_account_id TEXT
        );
        CREATE TABLE IF NOT EXISTS messages (
            id TEXT PRIMARY KEY,
            conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            seq INTEGER NOT NULL,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            account_id TEXT,
            remote_conv_id TEXT,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS account_meta (
            account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
            org_id TEXT,
            email TEXT,
            captured_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS conversation_links (
            conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
            remote_conversation_id TEXT NOT NULL,
            synced_seq INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (conversation_id, account_id)
        );
        CREATE INDEX IF NOT EXISTS idx_accounts_status
            ON accounts(status, cooldown_until);",
    )?;

    // Older databases predate several columns. SQLite cannot add a column
    // inside the CREATE IF NOT EXISTS path, so migrate once here.
    if !table_has_column(&conn, "accounts", "enabled")? {
        conn.execute(
            "ALTER TABLE accounts ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    if !table_has_column(&conn, "conversations", "last_account_id")? {
        conn.execute(
            "ALTER TABLE conversations ADD COLUMN last_account_id TEXT",
            [],
        )?;
    }

    let had_message_seq = table_has_column(&conn, "messages", "seq")?;
    if !had_message_seq {
        conn.execute("ALTER TABLE messages ADD COLUMN seq INTEGER", [])?;
    }
    if !table_has_column(&conn, "messages", "remote_conv_id")? {
        conn.execute("ALTER TABLE messages ADD COLUMN remote_conv_id TEXT", [])?;
    }

    let had_link_cursor = table_has_column(&conn, "conversation_links", "synced_seq")?;
    if !had_link_cursor {
        conn.execute(
            "ALTER TABLE conversation_links ADD COLUMN synced_seq INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }

    if !had_message_seq {
        backfill_message_seq(&conn)?;
    }
    if !had_link_cursor {
        backfill_link_cursors(&conn)?;
    }

    // Created after migration because the column does not exist in old files.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_messages_conversation_seq
             ON messages(conversation_id, seq);
         CREATE INDEX IF NOT EXISTS idx_messages_conversation_created
             ON messages(conversation_id, created_at);",
    )?;

    Ok(conn)
}

// ---------------------------------------------------------------- conversations

pub fn create_conversation(conn: &Connection, title: &str) -> Result<String, rusqlite::Error> {
    let id = uuid::Uuid::new_v4().to_string();
    let now = now_secs();
    conn.execute(
        "INSERT INTO conversations (id,title,created_at,updated_at) VALUES (?1,?2,?3,?4)",
        rusqlite::params![id, title, now, now],
    )?;
    Ok(id)
}

pub fn conversation_exists(conn: &Connection, id: &str) -> Result<bool, rusqlite::Error> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM conversations WHERE id=?1",
            rusqlite::params![id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

pub fn touch_conversation(conn: &Connection, id: &str) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE conversations SET updated_at=?1 WHERE id=?2",
        rusqlite::params![now_secs(), id],
    )?;
    Ok(())
}

/// Set a title from the first user message if the conversation has no title yet.
pub fn set_title_if_empty(
    conn: &Connection,
    id: &str,
    content: &str,
) -> Result<(), rusqlite::Error> {
    let title: String = content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(60)
        .collect();
    if title.is_empty() {
        return Ok(());
    }
    conn.execute(
        "UPDATE conversations SET title=?1 WHERE id=?2 AND (title IS NULL OR title='')",
        rusqlite::params![title, id],
    )?;
    Ok(())
}

pub fn rename_conversation(
    conn: &Connection,
    id: &str,
    title: &str,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE conversations SET title=?1, updated_at=?2 WHERE id=?3",
        rusqlite::params![title, now_secs(), id],
    )?;
    Ok(())
}

pub fn delete_conversation(conn: &Connection, id: &str) -> Result<(), rusqlite::Error> {
    conn.execute(
        "DELETE FROM conversations WHERE id=?1",
        rusqlite::params![id],
    )?;
    Ok(())
}

pub fn list_conversations(
    conn: &Connection,
) -> Result<Vec<(String, String, i64)>, rusqlite::Error> {
    let mut stmt =
        conn.prepare("SELECT id,title,created_at FROM conversations ORDER BY updated_at DESC")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// The account that answered this conversation's most recent successful turn.
/// Used as the first affinity hint so a healthy account keeps the conversation.
pub fn get_last_account(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<String>, rusqlite::Error> {
    conn.query_row(
        "SELECT last_account_id FROM conversations WHERE id=?1",
        rusqlite::params![conversation_id],
        |r| r.get::<_, Option<String>>(0),
    )
    .optional()
    .map(|v| v.flatten())
}

pub fn set_last_account(
    conn: &Connection,
    conversation_id: &str,
    account_id: &str,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE conversations SET last_account_id=?1 WHERE id=?2",
        rusqlite::params![account_id, conversation_id],
    )?;
    Ok(())
}

// -------------------------------------------------------------------- messages

#[derive(Debug, Clone, serde::Serialize)]
pub struct MessageRow {
    pub id: String,
    /// Monotonic per conversation. Never renumbered, even after a delete.
    pub seq: i64,
    pub role: String,
    pub content: String,
    pub account_id: Option<String>,
    /// Remote thread that produced this reply, so a handoff never replays the
    /// account's own answers even if its cursor was lost.
    pub remote_conv_id: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct AppendedMessage {
    pub id: String,
    pub seq: i64,
}

/// Append a message and return its assigned sequence number. `seq` is taken
/// from the highest sequence ever seen for the conversation, including link
/// cursors, so deleting the newest row (regenerate) cannot reuse a number that
/// an account has already marked as synced.
pub fn append_message_full(
    conn: &Connection,
    conversation_id: &str,
    role: &str,
    content: &str,
    account_id: Option<&str>,
    remote_conv_id: Option<&str>,
) -> Result<AppendedMessage, rusqlite::Error> {
    let id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO messages
             (id,conversation_id,seq,role,content,account_id,remote_conv_id,created_at)
         VALUES (?1,?2,
             (SELECT COALESCE(MAX(v),0)+1 FROM (
                 SELECT MAX(seq) AS v FROM messages WHERE conversation_id=?2
                 UNION ALL
                 SELECT MAX(synced_seq) AS v FROM conversation_links WHERE conversation_id=?2
             )),
             ?3,?4,?5,?6,?7)",
        rusqlite::params![
            id,
            conversation_id,
            role,
            content,
            account_id,
            remote_conv_id,
            now_secs()
        ],
    )?;
    let seq: i64 = conn.query_row(
        "SELECT seq FROM messages WHERE id=?1",
        rusqlite::params![id],
        |r| r.get(0),
    )?;
    Ok(AppendedMessage { id, seq })
}

#[cfg(test)]
pub fn append_message(
    conn: &Connection,
    conversation_id: &str,
    role: &str,
    content: &str,
    account_id: Option<&str>,
) -> Result<String, rusqlite::Error> {
    Ok(append_message_full(conn, conversation_id, role, content, account_id, None)?.id)
}

fn message_from_row(r: &rusqlite::Row<'_>) -> Result<MessageRow, rusqlite::Error> {
    Ok(MessageRow {
        id: r.get(0)?,
        seq: r.get(1)?,
        role: r.get(2)?,
        content: r.get(3)?,
        account_id: r.get(4)?,
        remote_conv_id: r.get(5)?,
        created_at: r.get(6)?,
    })
}

const MESSAGE_COLUMNS: &str =
    "id,COALESCE(seq,0),role,content,account_id,remote_conv_id,created_at";

pub fn list_messages(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Vec<MessageRow>, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages
         WHERE conversation_id=?1 ORDER BY COALESCE(seq,0) ASC, rowid ASC"
    ))?;
    let rows = stmt.query_map(rusqlite::params![conversation_id], message_from_row)?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// Most recent message with the given role (used by regenerate).
pub fn last_message_by_role(
    conn: &Connection,
    conversation_id: &str,
    role: &str,
) -> Result<Option<MessageRow>, rusqlite::Error> {
    conn.query_row(
        &format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages
             WHERE conversation_id=?1 AND role=?2
             ORDER BY COALESCE(seq,0) DESC, rowid DESC LIMIT 1"
        ),
        rusqlite::params![conversation_id, role],
        message_from_row,
    )
    .optional()
}

pub fn delete_message(conn: &Connection, message_id: &str) -> Result<usize, rusqlite::Error> {
    conn.execute(
        "DELETE FROM messages WHERE id=?1",
        rusqlite::params![message_id],
    )
}

// -------------------------------------------------------------------- accounts

#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountRow {
    pub id: String,
    pub label: String,
    pub status: String,
    pub cooldown_until: Option<i64>,
    pub failure_count: i64,
    pub last_used: Option<i64>,
    pub created_at: i64,
    pub enabled: bool,
}

pub fn list_accounts(conn: &Connection) -> Result<Vec<AccountRow>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT id,label,status,cooldown_until,failure_count,last_used,created_at,enabled
         FROM accounts ORDER BY created_at ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(AccountRow {
            id: r.get(0)?,
            label: r.get(1)?,
            status: r.get(2)?,
            cooldown_until: r.get(3)?,
            failure_count: r.get(4)?,
            last_used: r.get(5)?,
            created_at: r.get(6)?,
            enabled: r.get(7)?,
        })
    })?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// Turn one account on or off without touching its saved session or status.
/// Disabled accounts keep their status so turning them back on restores the
/// previous cooldown/login state.
pub fn set_account_enabled(
    conn: &Connection,
    id: &str,
    enabled: bool,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE accounts SET enabled=?1 WHERE id=?2",
        rusqlite::params![enabled, id],
    )?;
    Ok(())
}

pub fn mark_success(conn: &Connection, id: &str, now: i64) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE accounts SET status='active', cooldown_until=NULL, last_used=?1, failure_count=0 WHERE id=?2",
        rusqlite::params![now, id],
    )?;
    Ok(())
}

pub fn mark_rate_limited(
    conn: &Connection,
    id: &str,
    cooldown_until: i64,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE accounts SET status='cooldown', cooldown_until=?1 WHERE id=?2",
        rusqlite::params![cooldown_until, id],
    )?;
    Ok(())
}

pub fn mark_needs_login(conn: &Connection, id: &str) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE accounts SET status='needs_login', failure_count=failure_count+1 WHERE id=?1",
        rusqlite::params![id],
    )?;
    Ok(())
}

pub fn mark_failure(conn: &Connection, id: &str) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE accounts SET failure_count=failure_count+1 WHERE id=?1",
        rusqlite::params![id],
    )?;
    Ok(())
}

// ----------------------------------------------------------- account metadata

pub fn get_account_email(
    conn: &Connection,
    account_id: &str,
) -> Result<Option<String>, rusqlite::Error> {
    conn.query_row(
        "SELECT email FROM account_meta WHERE account_id=?1 AND email IS NOT NULL",
        rusqlite::params![account_id],
        |r| r.get::<_, String>(0),
    )
    .optional()
}

pub fn set_account_email(
    conn: &Connection,
    account_id: &str,
    email: &str,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO account_meta (account_id,email,captured_at) VALUES (?1,?2,?3)
         ON CONFLICT(account_id) DO UPDATE SET email=excluded.email, captured_at=excluded.captured_at",
        rusqlite::params![account_id, email, now_secs()],
    )?;
    Ok(())
}

pub fn get_account_label(
    conn: &Connection,
    account_id: &str,
) -> Result<Option<String>, rusqlite::Error> {
    conn.query_row(
        "SELECT label FROM accounts WHERE id=?1",
        rusqlite::params![account_id],
        |r| r.get::<_, String>(0),
    )
    .optional()
}

pub fn get_org_id(conn: &Connection, account_id: &str) -> Result<Option<String>, rusqlite::Error> {
    conn.query_row(
        "SELECT org_id FROM account_meta WHERE account_id=?1 AND org_id IS NOT NULL",
        rusqlite::params![account_id],
        |r| r.get::<_, String>(0),
    )
    .optional()
}

pub fn set_org_id(
    conn: &Connection,
    account_id: &str,
    org_id: &str,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO account_meta (account_id,org_id,captured_at) VALUES (?1,?2,?3)
         ON CONFLICT(account_id) DO UPDATE SET org_id=excluded.org_id, captured_at=excluded.captured_at",
        rusqlite::params![account_id, org_id, now_secs()],
    )?;
    Ok(())
}

// ------------------------------------------------------- remote conversation map

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationLink {
    pub remote_conversation_id: String,
    /// Every local message at or below this sequence is represented in that
    /// remote thread (verbatim or in a handoff brief).
    pub synced_seq: i64,
}

pub fn get_link_info(
    conn: &Connection,
    conversation_id: &str,
    account_id: &str,
) -> Result<Option<ConversationLink>, rusqlite::Error> {
    conn.query_row(
        "SELECT remote_conversation_id, synced_seq FROM conversation_links
         WHERE conversation_id=?1 AND account_id=?2",
        rusqlite::params![conversation_id, account_id],
        |r| {
            Ok(ConversationLink {
                remote_conversation_id: r.get(0)?,
                synced_seq: r.get(1)?,
            })
        },
    )
    .optional()
}

#[cfg(test)]
pub fn get_link(
    conn: &Connection,
    conversation_id: &str,
    account_id: &str,
) -> Result<Option<String>, rusqlite::Error> {
    Ok(get_link_info(conn, conversation_id, account_id)?.map(|link| link.remote_conversation_id))
}

/// `(account_id, synced_seq)` for every account that already owns a remote
/// thread in this conversation. Selection uses the highest cursor first.
pub fn list_link_cursors(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Vec<(String, i64)>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT account_id, synced_seq FROM conversation_links
         WHERE conversation_id=?1",
    )?;
    let rows = stmt.query_map(rusqlite::params![conversation_id], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

pub fn set_link(
    conn: &Connection,
    conversation_id: &str,
    account_id: &str,
    remote_id: &str,
) -> Result<(), rusqlite::Error> {
    // The server can report a different id for the same freshly-created thread
    // (client UUID replaced by the real id). Keep the cursor in that case.
    conn.execute(
        "INSERT INTO conversation_links
             (conversation_id,account_id,remote_conversation_id,synced_seq,created_at)
         VALUES (?1,?2,?3,0,?4)
         ON CONFLICT(conversation_id,account_id)
         DO UPDATE SET remote_conversation_id=excluded.remote_conversation_id",
        rusqlite::params![conversation_id, account_id, remote_id, now_secs()],
    )?;
    Ok(())
}

pub fn set_link_synced_seq(
    conn: &Connection,
    conversation_id: &str,
    account_id: &str,
    synced_seq: i64,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "UPDATE conversation_links SET synced_seq=?1
         WHERE conversation_id=?2 AND account_id=?3",
        rusqlite::params![synced_seq, conversation_id, account_id],
    )?;
    Ok(())
}

pub fn delete_link(
    conn: &Connection,
    conversation_id: &str,
    account_id: &str,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "DELETE FROM conversation_links WHERE conversation_id=?1 AND account_id=?2",
        rusqlite::params![conversation_id, account_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_db(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("claude-pool-{}-{}.db", name, uuid::Uuid::new_v4()))
    }

    fn seeded(name: &str) -> (PathBuf, Connection) {
        let path = temp_db(name);
        let conn = init_db(&path).unwrap();
        conn.execute(
            "INSERT INTO accounts (id,label,status,created_at) VALUES ('a1','test','active',1)",
            [],
        )
        .unwrap();
        (path, conn)
    }

    #[test]
    fn conversation_and_messages_roundtrip() {
        let (path, conn) = seeded("roundtrip");
        let cid = create_conversation(&conn, "").unwrap();
        assert!(conversation_exists(&conn, &cid).unwrap());
        set_title_if_empty(&conn, &cid, "  hello   world  ").unwrap();
        let uid = append_message(&conn, &cid, "user", "hello", None).unwrap();
        append_message(&conn, &cid, "assistant", "hi", Some("a1")).unwrap();
        let msgs = list_messages(&conn, &cid).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].id, uid);
        assert_eq!(msgs[1].content, "hi");

        let title: String = conn
            .query_row("SELECT title FROM conversations WHERE id=?1", [&cid], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(title, "hello world");
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn deleting_conversation_cascades_messages_and_links() {
        let (path, conn) = seeded("cascade");
        let cid = create_conversation(&conn, "t").unwrap();
        append_message(&conn, &cid, "user", "hi", None).unwrap();
        set_link(&conn, &cid, "a1", "remote-1").unwrap();
        assert_eq!(
            get_link(&conn, &cid, "a1").unwrap().as_deref(),
            Some("remote-1")
        );
        delete_conversation(&conn, &cid).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        let links: i64 = conn
            .query_row("SELECT COUNT(*) FROM conversation_links", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        assert_eq!(links, 0);
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn account_enabled_flag_roundtrips() {
        let (path, conn) = seeded("enabled");
        let rows = list_accounts(&conn).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].enabled);
        set_account_enabled(&conn, "a1", false).unwrap();
        assert!(!list_accounts(&conn).unwrap()[0].enabled);
        set_account_enabled(&conn, "a1", true).unwrap();
        assert!(list_accounts(&conn).unwrap()[0].enabled);
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn old_database_gains_the_enabled_column() {
        let path = temp_db("migrate-enabled");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (
                    id TEXT PRIMARY KEY,
                    label TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT 'active',
                    cooldown_until INTEGER,
                    failure_count INTEGER NOT NULL DEFAULT 0,
                    last_used INTEGER,
                    created_at INTEGER NOT NULL
                );
                INSERT INTO accounts (id,label,status,created_at)
                VALUES ('old','legacy','active',1);",
            )
            .unwrap();
        }
        let conn = init_db(&path).unwrap();
        let rows = list_accounts(&conn).unwrap();
        assert_eq!(rows[0].id, "old");
        assert!(rows[0].enabled);
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn org_id_is_cached() {
        let (path, conn) = seeded("org");
        assert!(get_org_id(&conn, "a1").unwrap().is_none());
        set_org_id(&conn, "a1", "org-123").unwrap();
        assert_eq!(get_org_id(&conn, "a1").unwrap().as_deref(), Some("org-123"));
        set_org_id(&conn, "a1", "org-456").unwrap();
        assert_eq!(get_org_id(&conn, "a1").unwrap().as_deref(), Some("org-456"));
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn last_message_by_role_and_delete_support_regenerate() {
        let (path, conn) = seeded("regenerate");
        let cid = create_conversation(&conn, "").unwrap();
        append_message(&conn, &cid, "user", "first", None).unwrap();
        append_message(&conn, &cid, "assistant", "answer 1", Some("a1")).unwrap();
        let last_user = append_message(&conn, &cid, "user", "second", None).unwrap();
        let last_assistant =
            append_message(&conn, &cid, "assistant", "answer 2", Some("a1")).unwrap();

        assert_eq!(
            last_message_by_role(&conn, &cid, "user")
                .unwrap()
                .unwrap()
                .id,
            last_user
        );
        let found = last_message_by_role(&conn, &cid, "assistant")
            .unwrap()
            .unwrap();
        assert_eq!(found.id, last_assistant);
        assert_eq!(found.content, "answer 2");

        assert_eq!(delete_message(&conn, &last_assistant).unwrap(), 1);
        assert_eq!(list_messages(&conn, &cid).unwrap().len(), 3);
        assert_eq!(
            last_message_by_role(&conn, &cid, "assistant")
                .unwrap()
                .unwrap()
                .content,
            "answer 1"
        );
        assert!(last_message_by_role(&conn, &cid, "system")
            .unwrap()
            .is_none());
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn message_sequence_is_monotonic_and_never_reuses_cursor_numbers() {
        let (path, conn) = seeded("seq");
        let cid = create_conversation(&conn, "").unwrap();
        let first = append_message_full(&conn, &cid, "user", "one", None, None).unwrap();
        let reply =
            append_message_full(&conn, &cid, "assistant", "two", Some("a1"), Some("remote"))
                .unwrap();
        assert_eq!(first.seq, 1);
        assert_eq!(reply.seq, 2);

        set_link(&conn, &cid, "a1", "remote").unwrap();
        set_link_synced_seq(&conn, &cid, "a1", reply.seq).unwrap();
        assert_eq!(
            get_link_info(&conn, &cid, "a1")
                .unwrap()
                .unwrap()
                .synced_seq,
            2
        );

        // Regenerating deletes the newest assistant row. The next append must
        // not reuse seq 2, which the link cursor already marks as synced.
        delete_message(&conn, &reply.id).unwrap();
        let next = append_message_full(&conn, &cid, "user", "three", None, None).unwrap();
        assert_eq!(next.seq, 3);
        let next_reply =
            append_message_full(&conn, &cid, "assistant", "four", Some("a1"), Some("remote"))
                .unwrap();
        assert_eq!(next_reply.seq, 4);

        let seqs: Vec<i64> = list_messages(&conn, &cid)
            .unwrap()
            .into_iter()
            .map(|m| m.seq)
            .collect();
        assert_eq!(seqs, vec![1, 3, 4]);
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn link_cursor_and_last_account_roundtrip() {
        let (path, conn) = seeded("affinity");
        let cid = create_conversation(&conn, "").unwrap();
        assert!(get_last_account(&conn, &cid).unwrap().is_none());
        set_last_account(&conn, &cid, "a1").unwrap();
        assert_eq!(
            get_last_account(&conn, &cid).unwrap().as_deref(),
            Some("a1")
        );

        set_link(&conn, &cid, "a1", "remote-a").unwrap();
        assert_eq!(
            get_link_info(&conn, &cid, "a1").unwrap().unwrap(),
            ConversationLink {
                remote_conversation_id: "remote-a".into(),
                synced_seq: 0
            }
        );
        set_link_synced_seq(&conn, &cid, "a1", 7).unwrap();
        // Re-pointing at the server's id must keep the cursor.
        set_link(&conn, &cid, "a1", "server-a").unwrap();
        let link = get_link_info(&conn, &cid, "a1").unwrap().unwrap();
        assert_eq!(link.remote_conversation_id, "server-a");
        assert_eq!(link.synced_seq, 7);
        assert_eq!(
            list_link_cursors(&conn, &cid).unwrap(),
            vec![("a1".into(), 7)]
        );
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn migration_backfills_message_seq_and_link_cursors() {
        let path = temp_db("migrate-handoff");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE accounts (
                     id TEXT PRIMARY KEY,
                     label TEXT NOT NULL,
                     status TEXT NOT NULL DEFAULT 'active',
                     cooldown_until INTEGER,
                     failure_count INTEGER NOT NULL DEFAULT 0,
                     last_used INTEGER,
                     created_at INTEGER NOT NULL
                 );
                 CREATE TABLE conversations (
                     id TEXT PRIMARY KEY,
                     title TEXT NOT NULL,
                     created_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY,
                     conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                     role TEXT NOT NULL,
                     content TEXT NOT NULL,
                     account_id TEXT,
                     created_at INTEGER NOT NULL
                 );
                 CREATE TABLE conversation_links (
                     conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                     account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                     remote_conversation_id TEXT NOT NULL,
                     created_at INTEGER NOT NULL,
                     PRIMARY KEY (conversation_id, account_id)
                 );
                 INSERT INTO accounts (id,label,status,created_at) VALUES ('a1','one','active',1);
                 INSERT INTO accounts (id,label,status,created_at) VALUES ('a2','two','active',2);
                 INSERT INTO conversations (id,title,created_at,updated_at) VALUES ('c1','t',1,1);
                 INSERT INTO messages (id,conversation_id,role,content,account_id,created_at)
                     VALUES ('m1','c1','user','q1',NULL,10);
                 INSERT INTO messages (id,conversation_id,role,content,account_id,created_at)
                     VALUES ('m2','c1','assistant','a1 reply','a1',11);
                 INSERT INTO messages (id,conversation_id,role,content,account_id,created_at)
                     VALUES ('m3','c1','user','q2',NULL,12);
                 INSERT INTO messages (id,conversation_id,role,content,account_id,created_at)
                     VALUES ('m4','c1','assistant','a2 reply','a2',13);
                 INSERT INTO conversation_links
                     (conversation_id,account_id,remote_conversation_id,created_at)
                     VALUES ('c1','a1','r1',20);
                 INSERT INTO conversation_links
                     (conversation_id,account_id,remote_conversation_id,created_at)
                     VALUES ('c1','a2','r2',21);",
            )
            .unwrap();
        }

        let conn = init_db(&path).unwrap();
        let seqs: Vec<(String, i64)> = list_messages(&conn, "c1")
            .unwrap()
            .into_iter()
            .map(|m| (m.id, m.seq))
            .collect();
        assert_eq!(
            seqs,
            vec![
                ("m1".into(), 1),
                ("m2".into(), 2),
                ("m3".into(), 3),
                ("m4".into(), 4)
            ]
        );

        let mut cursors = list_link_cursors(&conn, "c1").unwrap();
        cursors.sort();
        assert_eq!(cursors, vec![("a1".into(), 2), ("a2".into(), 4)]);
        assert!(get_last_account(&conn, "c1").unwrap().is_none());
        drop(conn);
        let _ = fs::remove_file(path);
    }
}
