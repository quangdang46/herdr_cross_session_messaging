//! Unanswered-message reminders ("nudges").
//!
//! Agents sometimes finish delegated work but forget to report back to the
//! peer that asked — the `herdr-pool` instructions live in the skill, and
//! nothing forces a closing message. [`NudgeManager`] closes that gap: on a
//! slow scan it looks for `delivered` messages whose recipient has posted
//! nothing newer in the same thread for [`NUDGE_AFTER`], and sends the
//! recipient a gentle `[herdr-pool] reminder` prompt suggesting they
//! proactively continue the conversation.
//!
//! A nudge is a router-generated prompt — never a stored pool message, so
//! it cannot itself trigger further nudges or pollute threads. Reminders
//! are bounded three ways so a busy recipient is never spammed:
//!
//! - exactly one reminder per message, ever — persisted in
//!   `message_nudges`, so daemon restarts never re-spawn the reminder. Every
//!   reminder is a fresh `agent.prompt` (a new agent turn), so repeats are
//!   never worth it;
//! - at most [`NUDGE_PER_SWEEP_PER_RECIPIENT`] reminders per recipient per
//!   sweep, so a large backlog drains gradually instead of arriving as one
//!   burst of prompts.
//!
//! Delivery honors the same readiness gates as the outbox worker
//! (`interactive_ready`, `launch_pending`, offline, blocked).

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use herdr_pool_store::{AgentRecord, Message};
use herdr_runtime::{AgentRuntime, SendOutcome};

use crate::envelope::nudge_envelope;
use crate::pools::Pools;
use crate::registry_sync::now_millis;

/// How long a delivered message may sit unanswered before the reminder.
/// `HERDR_POOL_NUDGE_MINUTES` overrides (whole minutes);
/// `HERDR_POOL_NUDGE=0|false|no|off` disables the sweep entirely.
pub const NUDGE_AFTER: Duration = Duration::from_secs(10 * 60);
/// How often the sweep scans pool tables (the delivery poll is ~1s; the
/// nudge scan is deliberately much slower — it is a background courtesy,
/// not part of the delivery path).
pub const NUDGE_SCAN_INTERVAL: Duration = Duration::from_secs(60);
/// One reminder per message, ever — a reminder starts a new agent turn, so
/// repeating it would re-spawn the same unanswered conversation.
pub const NUDGE_MAX_PER_MESSAGE: i64 = 1;
/// Maximum reminders delivered to one recipient per sweep — bounds the
/// burst when many threads become eligible at once. `HERDR_POOL_NUDGE_PER_SWEEP`
/// overrides.
pub const NUDGE_PER_SWEEP_PER_RECIPIENT: usize = 2;

fn env_flag_disabled(var: &str) -> bool {
    std::env::var(var)
        .map(|v| {
            matches!(
                v.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(false)
}

fn env_minutes(var: &str, default: Duration) -> Duration {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|m| *m > 0)
        .map(|m| Duration::from_secs(m.saturating_mul(60)))
        .unwrap_or(default)
}

fn env_usize(var: &str, default: usize) -> usize {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
}

/// Periodic unanswered-mail reminder sweeper. Single-threaded by design —
/// owned by the delivery worker thread. Per-message state lives in the
/// pool db (`message_nudges`), not in memory.
pub struct NudgeManager {
    runtime: Arc<dyn AgentRuntime>,
    pools: Arc<Pools>,
    enabled: bool,
    after: Duration,
    per_sweep_per_recipient: usize,
    /// Last scan start; `None` until the first sweep.
    last_scan: Cell<Option<Instant>>,
}

impl NudgeManager {
    pub fn new(runtime: Arc<dyn AgentRuntime>, pools: Arc<Pools>) -> Self {
        Self {
            runtime,
            pools,
            enabled: !env_flag_disabled("HERDR_POOL_NUDGE"),
            after: env_minutes("HERDR_POOL_NUDGE_MINUTES", NUDGE_AFTER),
            per_sweep_per_recipient: env_usize(
                "HERDR_POOL_NUDGE_PER_SWEEP",
                NUDGE_PER_SWEEP_PER_RECIPIENT,
            ),
            last_scan: Cell::new(None),
        }
    }

    /// Override the unanswered threshold (tests).
    pub fn with_timings(mut self, after: Duration) -> Self {
        self.after = after;
        self
    }

    /// Force the next [`Self::sweep`] to run regardless of
    /// [`NUDGE_SCAN_INTERVAL`] (tests).
    pub fn reset_scan_timer(&self) {
        self.last_scan.set(None);
    }

    /// One throttled sweep across every known pool. Cheap no-ops when
    /// disabled, inside the scan interval, or when nothing qualifies.
    pub fn sweep(&self) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.last_scan.get() {
            if now.duration_since(last) < NUDGE_SCAN_INTERVAL {
                return;
            }
        }
        self.last_scan.set(Some(now));

        let cutoff = now_millis().saturating_sub(self.after.as_millis() as i64);
        for pool in self.pools.all() {
            let messages = pool.messages();
            let candidates = match messages.unanswered_delivered(cutoff) {
                Ok(c) => c,
                Err(err) => {
                    tracing::warn!(scope = %pool.scope_key(), error = %err, "unanswered_delivered failed");
                    continue;
                }
            };
            // Only the newest unanswered message per (thread, recipient)
            // is worth a reminder — older ones are covered by it. Sort
            // oldest-first so the per-recipient sweep cap drains the
            // backlog in a stable order.
            let mut candidates = latest_per_thread(candidates);
            candidates.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));

            // Successful reminders sent per recipient this sweep.
            let mut sent: HashMap<String, usize> = HashMap::new();
            for msg in &candidates {
                if sent.get(&msg.to_agent).copied().unwrap_or(0) >= self.per_sweep_per_recipient {
                    continue;
                }
                if self.maybe_nudge(pool.as_ref(), &messages, msg) {
                    *sent.entry(msg.to_agent.clone()).or_insert(0) += 1;
                }
            }
        }
    }

    /// Send the reminder for one candidate if it has never been nudged and
    /// the recipient is ready. Returns `true` when a reminder prompt was
    /// delivered.
    fn maybe_nudge(
        &self,
        pool: &herdr_pool_store::PoolStore,
        messages: &herdr_pool_store::MessageStore<'_>,
        msg: &Message,
    ) -> bool {
        match messages.nudge_state(&msg.id) {
            Ok(Some(_)) => return false,
            Ok(None) => {}
            Err(err) => {
                tracing::debug!(message = %msg.id, error = %err, "nudge_state failed");
                return false;
            }
        }

        let registry = pool.registry();
        let recipient = match registry.get_agent(&msg.to_agent) {
            Ok(Some(r)) => r,
            _ => return false,
        };
        // Only nudge an agent that is actually at the prompt. A `working`
        // recipient accepts `agent.prompt` as a new user turn — the reminder
        // cancels its in-flight work and re-spawns it (the "nudge storm" the
        // sweep exists to avoid, not cause). `done` counts as
        // idle-awaiting-user and is safe to prompt; `blocked`, `unknown`,
        // and `offline` all fail the match.
        if !matches!(recipient.status.as_str(), "idle" | "done") {
            return false;
        }
        if !recipient.interactive_ready || recipient.launch_pending {
            return false;
        }
        let Some(target) = prompt_target(&recipient) else {
            return false;
        };
        // Registry status can lag the live agent by an event or two — an
        // agent that just went `working` still reads `idle` here, and the
        // reminder would cancel its turn. Re-check the freshest record
        // before spending a prompt on it.
        match self.runtime.get_agent(&target) {
            Ok(agent)
                if matches!(
                    agent.status,
                    herdr_runtime::RuntimeStatus::Idle | herdr_runtime::RuntimeStatus::Done
                ) => {}
            Ok(agent) => {
                tracing::debug!(message = %msg.id, status = %agent.status, "nudge skipped: recipient no longer idle");
                return false;
            }
            Err(err) => {
                tracing::debug!(message = %msg.id, error = %err, "nudge skipped: recipient lookup failed");
                return false;
            }
        }
        // `idle` also covers "user is typing a command" — an `agent.prompt`
        // pastes into that composer and presses Enter, landing the reminder
        // in the middle of what they typed. Check the live composer before
        // spending a prompt; a non-empty input line means hands on keyboard.
        match self.runtime.read_agent(&target, 6) {
            Ok(text) if composer_busy(&text) => {
                tracing::debug!(message = %msg.id, "nudge skipped: recipient composer is in use");
                return false;
            }
            Ok(_) => {}
            Err(err) => {
                tracing::debug!(message = %msg.id, error = %err, "nudge skipped: composer read failed");
                return false;
            }
        }
        let sender = registry.get_agent(&msg.from_agent).ok().flatten();

        match self
            .runtime
            .send_prompt(&target, &nudge_envelope(msg, sender.as_ref()))
        {
            Ok(SendOutcome::Delivered { .. }) => {
                if let Err(err) = messages.record_nudge(&msg.id, now_millis()) {
                    tracing::debug!(message = %msg.id, error = %err, "record_nudge failed");
                }
                tracing::info!(
                    message = %msg.id,
                    to = %msg.to_agent,
                    "sent unanswered-message reminder"
                );
                true
            }
            Ok(SendOutcome::Deferred { .. }) => {
                // Busy or mid-launch: skip quietly; the next scan retries.
                tracing::debug!(message = %msg.id, "nudge deferred");
                false
            }
            Ok(SendOutcome::Failed { message, .. }) => {
                tracing::debug!(message = %msg.id, error = %message, "nudge prompt failed");
                false
            }
            Err(err) => {
                tracing::debug!(message = %msg.id, error = %err, "nudge prompt failed");
                false
            }
        }
    }
}

/// Detect a non-empty composer line in a recent TUI snapshot. Claude and
/// Codex render input after a `❯` (or `>`) prompt marker; the marker alone
/// means an empty, safe-to-prompt composer. Restrict to the last few lines
/// so transcript text containing the marker cannot trigger a false positive.
pub(crate) fn composer_busy(recent: &str) -> bool {
    recent.lines().rev().take(6).any(|line| {
        line.find(['❯', '>']).is_some_and(|pos| {
            line[pos + '❯'.len_utf8()..]
                .chars()
                .any(|c| !c.is_whitespace())
        })
    })
}

/// Newest message per `(thread_id, to_agent)` — older unanswered mail in
/// the same thread is covered by the reminder for the latest one.
fn latest_per_thread(messages: Vec<Message>) -> Vec<Message> {
    let mut latest: HashMap<(Option<String>, String), Message> = HashMap::new();
    for msg in messages {
        let key = (msg.thread_id.clone(), msg.to_agent.clone());
        // `id` is uuidv7 — ordering by (created_at, id) breaks millisecond
        // ties the same way insertion order would.
        let older = |a: &Message, b: &Message| (a.created_at, &a.id) < (b.created_at, &b.id);
        match latest.get(&key) {
            Some(existing) if !older(existing, &msg) => {}
            _ => {
                latest.insert(key, msg);
            }
        }
    }
    latest.into_values().collect()
}

/// Same target policy as the delivery worker: `agent.prompt` accepts pane
/// id and agent name but not `terminal_id`, so pane id is preferred.
fn prompt_target(record: &AgentRecord) -> Option<String> {
    record
        .pane_id
        .clone()
        .filter(|p| !p.is_empty())
        .or_else(|| record.name.clone().filter(|n| !n.is_empty()))
        .or_else(|| record.terminal_id.clone().filter(|t| !t.is_empty()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use herdr_runtime::{
        EnvLookup, EventStream, RuntimeAgent, RuntimeError, RuntimeStatus, SelfIdentity,
        WaitOutcome, WaitRequest,
    };

    use super::*;

    struct PromptSpy {
        sent: AtomicUsize,
        agent: RuntimeAgent,
        screen: std::sync::Mutex<String>,
    }

    impl AgentRuntime for PromptSpy {
        fn list_agents(&self) -> Result<Vec<RuntimeAgent>, RuntimeError> {
            Ok(vec![self.agent.clone()])
        }

        fn get_agent(&self, handle: &str) -> Result<RuntimeAgent, RuntimeError> {
            if handle == self.agent.handle {
                Ok(self.agent.clone())
            } else {
                Err(RuntimeError::NotFound {
                    handle: handle.to_string(),
                })
            }
        }

        fn send_prompt(&self, _handle: &str, _text: &str) -> Result<SendOutcome, RuntimeError> {
            self.sent.fetch_add(1, Ordering::SeqCst);
            Ok(SendOutcome::Delivered { started: None })
        }

        fn wait_agent(
            &self,
            _handle: &str,
            _req: WaitRequest,
        ) -> Result<WaitOutcome, RuntimeError> {
            Err(RuntimeError::Unsupported("spy".into()))
        }

        fn read_agent(&self, _handle: &str, _lines: u32) -> Result<String, RuntimeError> {
            Ok(self
                .screen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone())
        }

        fn send_keys(&self, _handle: &str, _keys: &[String]) -> Result<(), RuntimeError> {
            Ok(())
        }

        fn self_identity(&self, _env: &EnvLookup<'_>) -> Result<SelfIdentity, RuntimeError> {
            Ok(SelfIdentity {
                handle: None,
                agent: None,
            })
        }

        fn subscribe_events(&self, _watched: &[String]) -> Result<EventStream, RuntimeError> {
            let (_tx, rx) = std::sync::mpsc::channel();
            Ok(EventStream {
                snapshot: Vec::new(),
                events: rx,
            })
        }
    }

    fn msg(id: &str, thread: Option<&str>, from: &str, to: &str, created: i64) -> Message {
        Message {
            id: id.into(),
            thread_id: thread.map(str::to_string),
            from_agent: from.into(),
            to_agent: to.into(),
            kind: "message".into(),
            content: "hi".into(),
            status: herdr_pool_store::MessageStatus::Delivered,
            attempt_count: 0,
            next_retry_at: None,
            delivered_at: Some(created),
            acked_at: None,
            created_at: created,
        }
    }

    #[test]
    fn composer_busy_detects_typed_input_but_not_empty_prompt() {
        assert!(!composer_busy("────\n❯\n────\n  shell:main"));
        assert!(composer_busy("────\n❯ opencode models\n────\n  shell:main"));
        assert!(composer_busy("────\n> hi\n────"));
    }

    #[test]
    fn latest_per_thread_keeps_newest_per_recipient() {
        let msgs = vec![
            msg("msg_1", Some("th_1"), "ag_a", "ag_b", 100),
            msg("msg_2", Some("th_1"), "ag_a", "ag_b", 200),
            msg("msg_3", Some("th_1"), "ag_c", "ag_d", 150),
            msg("msg_4", None, "ag_a", "ag_b", 50),
        ];
        let picked = latest_per_thread(msgs);
        assert_eq!(picked.len(), 3);
        assert!(picked.iter().any(|m| m.id == "msg_2"));
        assert!(picked.iter().any(|m| m.id == "msg_3"));
        assert!(picked.iter().any(|m| m.id == "msg_4"));
        assert!(!picked.iter().any(|m| m.id == "msg_1"));
    }

    #[test]
    fn sweep_sends_one_reminder_per_message_ever() {
        let dir = tempfile::tempdir().unwrap();
        let pools = Arc::new(Pools::open(dir.path()).unwrap());
        let pool = pools
            .for_scope_key("scope", std::path::Path::new("/project"))
            .unwrap();
        let now = now_millis();
        let spy = Arc::new(PromptSpy {
            sent: AtomicUsize::new(0),
            screen: std::sync::Mutex::new(String::new()),
            agent: RuntimeAgent {
                handle: "w1:p1".into(),
                terminal_id: None,
                kind: Some("claude".into()),
                name: None,
                cwd: None,
                foreground_cwd: None,
                status: RuntimeStatus::Idle,
                interactive_ready: true,
                launch_pending: false,
                extra: Default::default(),
            },
        });
        pool.registry()
            .upsert_agent(&AgentRecord {
                agent_id: "ag_recipient".into(),
                scope_key: "scope".into(),
                pane_id: Some("w1:p1".into()),
                status: "idle".into(),
                interactive_ready: true,
                launch_pending: false,
                agent_kind: Some("claude".into()),
                name: None,
                terminal_id: None,
                cwd: None,
                bootstrap_version: None,
                first_seen_at: now,
                last_seen_at: now,
                offline_at: None,
            })
            .unwrap();
        let msg = pool
            .messages()
            .send("ag_sender", "ag_recipient", "ping")
            .unwrap();
        pool.messages().mark_delivered(&msg.id).unwrap();
        let store = pool.messages();
        let old = now - NUDGE_AFTER.as_millis() as i64 - 1000;
        let db = rusqlite::Connection::open(dir.path().join("pools/scope/pool.db")).unwrap();
        db.execute(
            "UPDATE messages SET delivered_at = ?1, created_at = ?1 WHERE id = ?2",
            rusqlite::params![old, msg.id],
        )
        .unwrap();

        let manager = NudgeManager::new(spy.clone(), pools.clone()).with_timings(Duration::ZERO);
        manager.sweep();
        assert_eq!(spy.sent.load(Ordering::SeqCst), 1);
        assert_eq!(store.nudge_state(&msg.id).unwrap().unwrap().count, 1);

        // Same sweep again, then a fresh manager (daemon restart) — neither
        // may prompt the same message a second time.
        manager.reset_scan_timer();
        manager.sweep();
        NudgeManager::new(spy.clone(), pools)
            .with_timings(Duration::ZERO)
            .sweep();
        assert_eq!(spy.sent.load(Ordering::SeqCst), 1);
    }
}
