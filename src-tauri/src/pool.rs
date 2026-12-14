/// Account selection / rotation policy (M4).
///
/// Kept pure and database-free so the ordering rules are directly unit testable.
use crate::db::AccountRow;
use std::collections::{HashMap, HashSet};

pub const MAX_FAILURES: i64 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountCandidate {
    pub id: String,
    pub status: String,
    pub cooldown_until: Option<i64>,
    pub failure_count: i64,
    pub last_used: Option<i64>,
    pub created_at: i64,
    pub enabled: bool,
}

impl From<AccountRow> for AccountCandidate {
    fn from(a: AccountRow) -> Self {
        Self {
            id: a.id,
            status: a.status,
            cooldown_until: a.cooldown_until,
            failure_count: a.failure_count,
            last_used: a.last_used,
            created_at: a.created_at,
            enabled: a.enabled,
        }
    }
}

/// An account is usable when the user has left it on, its status allows
/// requests and it has not hit the failure ceiling. A `cooldown` row without a
/// timestamp is treated as ready: older builds could persist that state and
/// leave the pool stuck forever.
pub fn is_usable(account: &AccountCandidate, now: i64) -> bool {
    if !account.enabled {
        return false;
    }
    let status_ok = match account.status.as_str() {
        "active" => true,
        "cooldown" => account.cooldown_until.map(|c| c <= now).unwrap_or(true),
        _ => false,
    };
    status_ok && account.failure_count < MAX_FAILURES
}

/// Conversation affinity hints. Only usable in `sticky` mode; `balanced` mode
/// ignores them and keeps the global LRU order.
#[derive(Debug, Clone, Default)]
pub struct Affinity {
    /// Account that answered this conversation's last successful turn.
    pub last_account_id: Option<String>,
    /// Accounts that already own a remote thread here, with their sync cursor.
    pub link_cursors: HashMap<String, i64>,
}

/// Return the usable accounts in the order they should be tried.
///
/// Rules (plan section 19):
///   1. status must be active, or cooldown whose cooldown window has elapsed
///   2. failure_count must stay below MAX_FAILURES
///   3. least recently used first
///   4. then lowest failure count
///   5. then oldest account
pub fn select_accounts(accounts: Vec<AccountCandidate>, now: i64) -> Vec<AccountCandidate> {
    let mut usable: Vec<AccountCandidate> =
        accounts.into_iter().filter(|a| is_usable(a, now)).collect();

    usable.sort_by_key(|a| (a.last_used.unwrap_or(0), a.failure_count, a.created_at));
    usable
}

/// Sticky ordering: keep answering with the same account, then prefer accounts
/// that already hold a thread (least missing context first), then global LRU.
/// The cursor makes either mode correct; this only decides how often a handoff
/// is paid for.
pub fn select_for_conversation(
    accounts: Vec<AccountCandidate>,
    now: i64,
    affinity: &Affinity,
) -> Vec<AccountCandidate> {
    let mut usable: Vec<AccountCandidate> =
        accounts.into_iter().filter(|a| is_usable(a, now)).collect();

    usable.sort_by_key(|a| {
        let last = affinity.last_account_id.as_deref() == Some(a.id.as_str());
        let cursor = affinity.link_cursors.get(&a.id).copied();
        let rank = if last {
            0u8
        } else if cursor.is_some() {
            1
        } else {
            2
        };
        (
            rank,
            // Higher synced_seq = less missing context, so sort descending.
            -cursor.unwrap_or(0),
            a.last_used.unwrap_or(0),
            a.failure_count,
            a.created_at,
        )
    });
    usable
}

/// In-memory record of accounts currently answering a turn.
///
/// A turn holds a lease from selection until its attempt finishes, so two
/// concurrent conversations can never stream from the same Claude session at
/// once (which would interleave replies server-side). Leases live only in
/// process memory, so a crash can never leave an account stuck as busy.
#[derive(Debug, Default)]
pub struct Leases {
    busy: HashSet<String>,
}

impl Leases {
    /// Returns true when the account was free and is now leased.
    pub fn try_acquire(&mut self, account_id: &str) -> bool {
        self.busy.insert(account_id.to_string())
    }

    pub fn release(&mut self, account_id: &str) {
        self.busy.remove(account_id);
    }

    pub fn is_busy(&self, account_id: &str) -> bool {
        self.busy.contains(account_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(
        id: &str,
        status: &str,
        last_used: Option<i64>,
        failures: i64,
        cooldown: Option<i64>,
    ) -> AccountCandidate {
        AccountCandidate {
            id: id.to_string(),
            status: status.to_string(),
            cooldown_until: cooldown,
            failure_count: failures,
            last_used,
            created_at: 1,
            enabled: true,
        }
    }

    #[test]
    fn lru_order_is_used() {
        let accounts = vec![
            acct("recent", "active", Some(300), 0, None),
            acct("never", "active", None, 0, None),
            acct("old", "active", Some(100), 0, None),
        ];
        let ids: Vec<_> = select_accounts(accounts, 1000)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec!["never", "old", "recent"]);
    }

    #[test]
    fn cooldown_and_dead_statuses_are_skipped() {
        let accounts = vec![
            acct("active", "active", None, 0, None),
            acct("cooling", "cooldown", None, 0, Some(5000)),
            acct("expired", "cooldown", None, 0, Some(10)),
            acct("login", "needs_login", None, 0, None),
            acct("dead", "dead", None, 0, None),
        ];
        let ids: Vec<_> = select_accounts(accounts, 1000)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec!["active", "expired"]);
    }

    #[test]
    fn cooldown_without_a_timestamp_is_treated_as_ready() {
        let accounts = vec![acct("stuck", "cooldown", None, 0, None)];
        let ids: Vec<_> = select_accounts(accounts, 1000)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec!["stuck"]);
    }

    #[test]
    fn disabled_accounts_are_skipped() {
        let mut off = acct("off", "active", None, 0, None);
        off.enabled = false;
        let accounts = vec![acct("on", "active", None, 0, None), off];
        let ids: Vec<_> = select_accounts(accounts, 1000)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec!["on"]);
    }

    #[test]
    fn lease_allows_one_owner_and_frees_on_release() {
        let mut leases = Leases::default();
        assert!(leases.try_acquire("a1"));
        assert!(leases.is_busy("a1"));
        // A second turn cannot take the same account.
        assert!(!leases.try_acquire("a1"));
        // Other accounts stay available.
        assert!(leases.try_acquire("a2"));

        leases.release("a1");
        assert!(!leases.is_busy("a1"));
        assert!(leases.try_acquire("a1"));
        // Releasing an idle account is a no-op.
        leases.release("missing");
    }

    #[test]
    fn failure_count_breaks_ties_and_limits() {
        let accounts = vec![
            acct("f2", "active", None, 2, None),
            acct("f1", "active", None, 1, None),
            acct("f5", "active", None, 5, None),
        ];
        let ids: Vec<_> = select_accounts(accounts, 1000)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec!["f1", "f2"]);
    }

    #[test]
    fn affinity_keeps_the_last_account_first() {
        let accounts = vec![
            acct("recent", "active", Some(300), 0, None),
            acct("sticky", "active", Some(100), 0, None),
            acct("never", "active", None, 0, None),
        ];
        let affinity = Affinity {
            last_account_id: Some("sticky".into()),
            link_cursors: HashMap::new(),
        };
        let ids: Vec<_> = select_for_conversation(accounts, 1000, &affinity)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec!["sticky", "never", "recent"]);
    }

    #[test]
    fn linked_accounts_are_ordered_by_how_much_they_missed() {
        let accounts = vec![
            acct("cold", "active", Some(1), 0, None),
            acct("behind", "active", Some(900), 0, None),
            acct("current", "active", Some(900), 0, None),
        ];
        let mut link_cursors = HashMap::new();
        link_cursors.insert("behind".to_string(), 3);
        link_cursors.insert("current".to_string(), 9);
        let affinity = Affinity {
            last_account_id: None,
            link_cursors,
        };
        let ids: Vec<_> = select_for_conversation(accounts, 1000, &affinity)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec!["current", "behind", "cold"]);
    }

    #[test]
    fn affinity_skips_an_unusable_last_account() {
        let accounts = vec![
            acct("cooling", "cooldown", Some(1), 0, Some(5000)),
            acct("next", "active", Some(500), 0, None),
        ];
        let affinity = Affinity {
            last_account_id: Some("cooling".into()),
            link_cursors: HashMap::new(),
        };
        let ids: Vec<_> = select_for_conversation(accounts, 1000, &affinity)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec!["next"]);
    }

    #[test]
    fn balanced_selection_ignores_affinity() {
        let accounts = vec![
            acct("recent", "active", Some(300), 0, None),
            acct("sticky", "active", Some(100), 0, None),
        ];
        let affinity = Affinity {
            last_account_id: Some("sticky".into()),
            link_cursors: HashMap::from([("sticky".to_string(), 9)]),
        };
        // select_accounts is the balanced path: plain LRU.
        let ids: Vec<_> = select_accounts(accounts, 1000)
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec!["sticky", "recent"]);
        // And the affinity truly does not leak into it.
        assert!(!affinity.link_cursors.is_empty());
    }
}
