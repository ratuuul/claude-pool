//! Per-account context handoff.
//!
//! Each account owns an isolated remote thread on claude.ai, so a conversation
//! that rotates between accounts needs an incremental brief: exactly the local
//! turns this account has not seen, plus a short framing note. This module is
//! pure and database-free so the rules can be unit tested offline.

use crate::db::MessageRow;

/// Character budgets (~4 chars per token). The current user message is never
/// part of these budgets and is never clipped.
const COLD_BUDGET: usize = 3_600;
const WARM_SMALL_BUDGET: usize = 1_400;
const WARM_LARGE_BUDGET: usize = 1_800;
/// At or above this many missed messages the gap counts as "large".
const LARGE_GAP: usize = 7;
/// Per-message clip so one enormous reply cannot crowd out everything else.
const MESSAGE_CLIP: usize = 700;

const COLD_HEADER: &str = "You are continuing an existing conversation from a new session.\n\
Earlier conversation (answered by another account):";
const WARM_HEADER: &str = "You are continuing a shared conversation. Another account answered the \
turns below.\nUse them as context, do not repeat this note, and answer the final user message.\n\
Recent turns you missed:";

/// The local messages this account has not yet seen.
///
/// `before_seq` is the current user turn: it is delivered separately as the
/// actual prompt, so it is excluded from the brief. Replies produced by this
/// same remote thread are skipped too, which keeps the brief correct even if a
/// cursor update was lost (for example after a crash mid-turn).
pub fn missed_messages<'a>(
    history: &'a [MessageRow],
    remote_conversation_id: Option<&str>,
    synced_seq: i64,
    before_seq: i64,
) -> Vec<&'a MessageRow> {
    history
        .iter()
        .filter(|message| {
            if message.seq <= synced_seq || message.seq >= before_seq {
                return false;
            }
            let own_reply = message.role == "assistant"
                && remote_conversation_id.is_some()
                && message.remote_conv_id.as_deref() == remote_conversation_id;
            !own_reply
        })
        .collect()
}

fn clip(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let mut clipped: String = trimmed.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// Build the hidden brief, or `None` when there is nothing to hand off.
///
/// `remote_conversation_id` is `None` for a brand-new/dead thread (cold
/// briefing). `max_messages` is the user's "context messages after rotation"
/// setting; 0 disables handoff entirely.
pub fn build_prompt(
    history: &[MessageRow],
    remote_conversation_id: Option<&str>,
    synced_seq: i64,
    before_seq: i64,
    max_messages: u32,
) -> Option<String> {
    if max_messages == 0 {
        return None;
    }
    let missed = missed_messages(history, remote_conversation_id, synced_seq, before_seq);
    if missed.is_empty() {
        return None;
    }

    let cold = remote_conversation_id.is_none();
    let budget = if cold {
        COLD_BUDGET
    } else if missed.len() >= LARGE_GAP {
        WARM_LARGE_BUDGET
    } else {
        WARM_SMALL_BUDGET
    };
    let header = if cold { COLD_HEADER } else { WARM_HEADER };

    let mut used = header.chars().count();
    let mut lines: Vec<String> = Vec::new();
    for message in missed.iter().rev().take(max_messages as usize) {
        let label = if message.role == "user" {
            "User"
        } else {
            "Assistant"
        };
        let body = clip(&message.content, MESSAGE_CLIP);
        if body.is_empty() {
            continue;
        }
        let line = format!("{label}: {body}");
        let cost = line.chars().count() + 1;
        if used + cost > budget {
            if lines.is_empty() {
                let room = budget.saturating_sub(used + label.chars().count() + 3);
                if room < 40 {
                    break;
                }
                lines.push(format!("{label}: {}", clip(&body, room)));
            }
            break;
        }
        used += cost;
        lines.push(line);
    }

    if lines.is_empty() {
        return None;
    }
    lines.reverse();

    let included = lines.len();
    let mut out = format!("{header}\n{}", lines.join("\n"));
    if included < missed.len() {
        // Honest and cheap: the account knows the brief is partial.
        let note = format!(
            "\n({} earlier turn{} omitted from this brief.)",
            missed.len() - included,
            if missed.len() - included == 1 {
                ""
            } else {
                "s"
            }
        );
        if out.chars().count() + note.chars().count() <= budget {
            out.push_str(&note);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(
        seq: i64,
        role: &str,
        account: Option<&str>,
        remote: Option<&str>,
        text: &str,
    ) -> MessageRow {
        MessageRow {
            id: format!("m{seq}"),
            seq,
            role: role.to_string(),
            content: text.to_string(),
            account_id: account.map(str::to_string),
            remote_conv_id: remote.map(str::to_string),
            created_at: seq,
        }
    }

    #[test]
    fn returning_account_gets_only_what_it_missed() {
        let history = vec![
            msg(1, "user", None, None, "q1"),
            msg(2, "assistant", Some("A"), Some("r-a"), "A answer"),
            msg(3, "user", None, None, "q2"),
            msg(4, "assistant", Some("B"), Some("r-b"), "B answer"),
        ];
        let brief = build_prompt(&history, Some("r-a"), 2, 5, 20).expect("A should get a brief");
        assert!(brief.contains("q2"), "{brief}");
        assert!(brief.contains("B answer"), "{brief}");
        assert!(!brief.contains("A answer"), "own reply replayed: {brief}");
        assert!(!brief.contains("q1"), "already-seen turn replayed: {brief}");
    }

    #[test]
    fn own_remote_replies_are_skipped_even_with_a_stale_cursor() {
        let history = vec![
            msg(1, "user", None, None, "q1"),
            msg(2, "assistant", Some("A"), Some("r-a"), "own answer"),
            msg(3, "user", None, None, "q2"),
        ];
        let brief = build_prompt(&history, Some("r-a"), 0, 4, 20).expect("brief exists");
        assert!(brief.contains("q1"));
        assert!(brief.contains("q2"));
        assert!(!brief.contains("own answer"));
    }

    #[test]
    fn cold_briefing_includes_other_accounts_history() {
        let history = vec![
            msg(1, "user", None, None, "q1"),
            msg(2, "assistant", Some("A"), Some("r-a"), "A answer"),
            msg(3, "user", None, None, "q2"),
            msg(4, "assistant", Some("B"), Some("r-b"), "B answer"),
        ];
        let brief = build_prompt(&history, None, 0, 5, 20).expect("cold brief should exist");
        assert!(brief.contains("new session"));
        assert!(brief.contains("q1"));
        assert!(brief.contains("A answer"));
        assert!(brief.contains("B answer"));
    }

    #[test]
    fn a_b_c_a_catches_up_on_both_other_accounts() {
        let history = vec![
            msg(1, "user", None, None, "q1"),
            msg(2, "assistant", Some("A"), Some("r-a"), "A answer"),
            msg(3, "user", None, None, "q2"),
            msg(4, "assistant", Some("B"), Some("r-b"), "B answer"),
            msg(5, "user", None, None, "q3"),
            msg(6, "assistant", Some("C"), Some("r-c"), "C answer"),
        ];
        let brief = build_prompt(&history, Some("r-a"), 2, 7, 20).expect("A should catch up");
        assert!(brief.contains("q2") && brief.contains("B answer"));
        assert!(brief.contains("q3") && brief.contains("C answer"));
        assert!(!brief.contains("A answer"));
    }

    #[test]
    fn no_missed_turns_means_no_prompt_overhead() {
        let history = vec![
            msg(1, "user", None, None, "q1"),
            msg(2, "assistant", Some("A"), Some("r-a"), "A answer"),
        ];
        assert!(build_prompt(&history, Some("r-a"), 2, 3, 20).is_none());
    }

    #[test]
    fn zero_context_setting_disables_handoff() {
        let history = vec![msg(1, "user", None, None, "q1")];
        assert!(build_prompt(&history, None, 0, 2, 0).is_none());
    }

    #[test]
    fn large_gap_respects_the_budget_and_keeps_the_newest_turn() {
        let mut history = Vec::new();
        for seq in 1..=30 {
            let role = if seq % 2 == 0 { "assistant" } else { "user" };
            let remote = if role == "assistant" {
                Some("r-b")
            } else {
                None
            };
            history.push(msg(
                seq,
                role,
                if role == "assistant" { Some("B") } else { None },
                remote,
                &format!("message {seq} {}", "x".repeat(400)),
            ));
        }
        let brief = build_prompt(&history, Some("r-a"), 0, 31, 20).expect("brief");
        assert!(brief.chars().count() <= WARM_LARGE_BUDGET);
        assert!(brief.contains("message 30"), "newest turn missing: {brief}");
        assert!(brief.contains("omitted"));
    }

    #[test]
    fn the_context_count_setting_limits_oldest_first() {
        let history = vec![
            msg(1, "user", None, None, "oldest"),
            msg(2, "user", None, None, "middle"),
            msg(3, "user", None, None, "newest"),
        ];
        let brief = build_prompt(&history, None, 0, 4, 2).expect("brief");
        assert!(!brief.contains("oldest"));
        assert!(brief.contains("middle"));
        assert!(brief.contains("newest"));
    }
}
