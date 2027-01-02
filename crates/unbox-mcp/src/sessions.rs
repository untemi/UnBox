//! Multi-session manager for `unbox-mcp`.
//!
//! Enforces strict capability-token isolation across both separate `unbox mcp`
//! processes and multiplexed shared MCP servers:
//! - A running UnBox daemon is never auto-adopted or overwritten by a new
//!   agent or MCP process.
//! - Display `name`s are purely cosmetic labels (for `unbox watch`) and never
//!   act as lookup, attach, or replacement keys.
//! - Callers can only target a session they started (or explicitly attach to an
//!   existing running session by supplying its exact unguessable `session_id`).
//! - Status and error responses never enumerate other callers' active sessions.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use unbox_compositor::session::{self, McpLease};
use unbox_core::SessionState;

/// Sanitize a user-supplied session display label the same way
/// `session::start_named` does.
pub fn normalize_session_name(raw: Option<&str>) -> Option<String> {
    raw.and_then(|s| {
        let cleaned: String = s
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(32)
            .collect();
        let trimmed = cleaned.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    })
}

/// Extract an optional non-empty trimmed `session` selector from tool args.
pub fn parse_session_selector(args: &Value) -> Option<&str> {
    args.get("session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

use serde_json::Value;

#[derive(Clone, Debug)]
pub struct TargetSession {
    pub slot_id: Option<u64>,
    pub base: PathBuf,
    pub isolated: bool,
    pub op_lock: Arc<Mutex<()>>,
}

pub enum StartPlan {
    Attach {
        target: TargetSession,
        active_sessions: usize,
    },
    Start {
        target: TargetSession,
        slot_id: u64,
        replace_existing: bool,
        name: Option<String>,
        is_new_slot: bool,
    },
}

pub enum StatusPlan {
    Empty {
        root_base: PathBuf,
        root_isolated: bool,
    },
    Single {
        target: TargetSession,
        active_sessions: usize,
    },
    Multiple {
        active_count: usize,
    },
    NotFound {
        selector: String,
    },
}

struct SessionSlot {
    slot_id: u64,
    base: PathBuf,
    isolated: bool,
    is_root: bool,
    session_id: Option<String>,
    name: Option<String>,
    starting: bool,
    _lease: Option<McpLease>,
    op_lock: Arc<Mutex<()>>,
}

impl SessionSlot {
    fn target(&self) -> TargetSession {
        TargetSession {
            slot_id: Some(self.slot_id),
            base: self.base.clone(),
            isolated: self.isolated,
            op_lock: Arc::clone(&self.op_lock),
        }
    }
}

struct Inner {
    preferred_base: PathBuf,
    root_base: PathBuf,
    root_isolated: bool,
    root_lease: Option<McpLease>,
    root_op_lock: Arc<Mutex<()>>,
    next_slot_id: u64,
    slots: Vec<SessionSlot>,
}

pub struct SessionManager {
    inner: Mutex<Inner>,
}

impl SessionManager {
    pub fn new(base: PathBuf) -> Self {
        Self {
            inner: Mutex::new(Inner {
                preferred_base: base.clone(),
                root_base: base,
                root_isolated: false,
                root_lease: None,
                root_op_lock: Arc::new(Mutex::new(())),
                next_slot_id: 1,
                slots: Vec::new(),
            }),
        }
    }

    /// Acquire the primary kernel `flock` lease for this MCP process so
    /// separate `unbox mcp` OS processes automatically isolate from each other
    /// and never collide with an already-running daemon on `preferred_base`.
    pub fn acquire_root_lease(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.root_lease.is_some() {
            return;
        }
        if let Ok(lease) = session::acquire_mcp_lease(&inner.preferred_base) {
            inner.root_base = lease.base.clone();
            inner.root_isolated = lease.isolated;
            inner.root_lease = Some(lease);
        }
    }

    /// Plan a `session {action: "start", ...}` operation without holding the
    /// manager lock across daemon startup.
    pub fn plan_start(
        &self,
        selector: Option<&str>,
        raw_name: Option<&str>,
        fresh: bool,
    ) -> Result<StartPlan, String> {
        session::reap_daemon_children();
        let clean_name = normalize_session_name(raw_name);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune_dead_locked(&mut inner);

        // Case 1: explicit capability `session_id` provided.
        if let Some(sel) = selector {
            if let Some(idx) = find_or_attach_exact_id_locked(&mut inner, sel) {
                let target = inner.slots[idx].target();
                if fresh {
                    let slot_id = inner.slots[idx].slot_id;
                    inner.slots[idx].starting = true;
                    if clean_name.is_some() {
                        inner.slots[idx].name = clean_name.clone();
                    }
                    let final_name = inner.slots[idx].name.clone();
                    return Ok(StartPlan::Start {
                        target,
                        slot_id,
                        replace_existing: true,
                        name: final_name,
                        is_new_slot: false,
                    });
                }
                return Ok(StartPlan::Attach {
                    target,
                    active_sessions: inner.slots.len(),
                });
            }
            return Err(format!(
                "no_session: unknown session '{sel}'; omit 'session' to start a new isolated session"
            ));
        }

        // Case 2: always allocate a brand-new isolated slot. Never silently
        // attach to an existing or in-flight slot without an exact session_id,
        // never reuse a base that currently hosts a live daemon, and never
        // collide on display `name`.
        if !has_root_slot(&inner.slots) && !session::has_live_session(&inner.root_base) {
            let slot_id = alloc_slot_id(&mut inner);
            let slot = SessionSlot {
                slot_id,
                base: inner.root_base.clone(),
                isolated: inner.root_isolated,
                is_root: true,
                session_id: None,
                name: clean_name.clone(),
                starting: true,
                _lease: None,
                op_lock: Arc::clone(&inner.root_op_lock),
            };
            let target = slot.target();
            inner.slots.push(slot);
            Ok(StartPlan::Start {
                target,
                slot_id,
                replace_existing: false,
                name: clean_name,
                is_new_slot: true,
            })
        } else {
            let lease = session::acquire_isolated_mcp_lease(&inner.preferred_base)
                .map_err(|e| e.to_string())?;
            let slot_id = alloc_slot_id(&mut inner);
            let slot = SessionSlot {
                slot_id,
                base: lease.base.clone(),
                isolated: true,
                is_root: false,
                session_id: None,
                name: clean_name.clone(),
                starting: true,
                _lease: Some(lease),
                op_lock: Arc::new(Mutex::new(())),
            };
            let target = slot.target();
            inner.slots.push(slot);
            Ok(StartPlan::Start {
                target,
                slot_id,
                replace_existing: false,
                name: clean_name,
                is_new_slot: true,
            })
        }
    }

    /// Record the outcome of a planned `start` operation. Returns the total
    /// number of active sessions tracked by this MCP process.
    pub fn finish_start(
        &self,
        slot_id: u64,
        is_new_slot: bool,
        state: Option<&SessionState>,
    ) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match state {
            Some(st) => {
                if let Some(slot) = inner.slots.iter_mut().find(|s| s.slot_id == slot_id) {
                    slot.starting = false;
                    slot.session_id = Some(st.session_id.clone());
                    slot.name = st.name.clone();
                }
            }
            None => {
                if is_new_slot {
                    inner.slots.retain(|s| s.slot_id != slot_id);
                } else if let Some(slot) = inner.slots.iter_mut().find(|s| s.slot_id == slot_id) {
                    slot.starting = false;
                }
            }
        }
        inner.slots.len()
    }

    /// Resolve a target session for any session-scoped tool (`exec`, `click`,
    /// `screenshot`, `type`, `wait`, `windows`, `clipboard`, `files`, `batch`,
    /// `session resize`, `session request_access`).
    pub fn resolve(&self, selector: Option<&str>) -> Result<TargetSession, String> {
        session::reap_daemon_children();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune_dead_locked(&mut inner);

        if let Some(sel) = selector {
            if let Some(idx) = find_or_attach_exact_id_locked(&mut inner, sel) {
                return Ok(inner.slots[idx].target());
            }
            return Err(format!("no_session: unknown session '{sel}'"));
        }

        match inner.slots.len() {
            0 => Err(
                "no_session: no active session; call session {action: \"start\"} first".into(),
            ),
            1 => Ok(inner.slots[0].target()),
            _ => Err(
                "invalid_args: multiple active sessions on this MCP server; pass the session_id returned by your session start".into(),
            ),
        }
    }

    /// Resolve a target session for `session {action: "stop"}`.
    /// Returns `Ok(None)` when no matching session is active (idempotent stop
    /// without touching any other session).
    pub fn resolve_stop(&self, selector: Option<&str>) -> Result<Option<TargetSession>, String> {
        session::reap_daemon_children();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune_dead_locked(&mut inner);

        if let Some(sel) = selector {
            return Ok(find_or_attach_exact_id_locked(&mut inner, sel)
                .map(|idx| inner.slots[idx].target()));
        }

        match inner.slots.len() {
            0 => Ok(None),
            1 => Ok(Some(inner.slots[0].target())),
            _ => Err(
                "invalid_args: multiple active sessions on this MCP server; pass your session_id so you only stop your own session".into(),
            ),
        }
    }

    /// Remove a stopped session slot from the table (releasing any isolated
    /// `McpLease` it held).
    pub fn remove_slot(&self, slot_id: Option<u64>) {
        if let Some(id) = slot_id {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.slots.retain(|s| s.slot_id != id);
        }
    }

    /// Plan a `session {action: "status"}` inspection.
    pub fn plan_status(&self, selector: Option<&str>) -> StatusPlan {
        session::reap_daemon_children();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune_dead_locked(&mut inner);

        if let Some(sel) = selector {
            if let Some(idx) = find_or_attach_exact_id_locked(&mut inner, sel) {
                return StatusPlan::Single {
                    target: inner.slots[idx].target(),
                    active_sessions: inner.slots.len(),
                };
            }
            return StatusPlan::NotFound {
                selector: sel.to_string(),
            };
        }

        match inner.slots.len() {
            0 => StatusPlan::Empty {
                root_base: inner.root_base.clone(),
                root_isolated: inner.root_isolated,
            },
            1 => StatusPlan::Single {
                target: inner.slots[0].target(),
                active_sessions: 1,
            },
            count => StatusPlan::Multiple {
                active_count: count,
            },
        }
    }

    pub fn active_count(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.slots.len()
    }
}

fn alloc_slot_id(inner: &mut Inner) -> u64 {
    let id = inner.next_slot_id;
    inner.next_slot_id += 1;
    id
}

fn has_root_slot(slots: &[SessionSlot]) -> bool {
    slots.iter().any(|s| s.is_root)
}

fn prune_dead_locked(inner: &mut Inner) {
    inner.slots.retain(|slot| {
        if slot.starting {
            return true;
        }
        session::load(&slot.base)
            .ok()
            .flatten()
            .is_some_and(|st| session::is_alive(&st))
    });
}

fn find_slot_by_exact_id(slots: &[SessionSlot], selector: &str) -> Option<usize> {
    slots
        .iter()
        .position(|s| s.session_id.as_deref() == Some(selector))
}

/// Find a tracked slot by exact `session_id`, or attach to a live external
/// session across the host if (and only if) the caller presented its exact
/// unguessable `session_id`.
fn find_or_attach_exact_id_locked(inner: &mut Inner, selector: &str) -> Option<usize> {
    if let Some(idx) = find_slot_by_exact_id(&inner.slots, selector) {
        return Some(idx);
    }
    let extra = [inner.preferred_base.clone(), inner.root_base.clone()];
    let reg = session::find_live_by_exact_id(selector, &extra)?;
    let slot_id = alloc_slot_id(inner);
    inner.slots.push(SessionSlot {
        slot_id,
        base: reg.state.paths.base.clone(),
        isolated: true,
        is_root: false,
        session_id: Some(reg.state.session_id.clone()),
        name: reg.state.name.clone(),
        starting: false,
        _lease: None,
        op_lock: Arc::new(Mutex::new(())),
    });
    Some(inner.slots.len() - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};
    use unbox_core::{Resolution, SandboxPolicy, SessionPaths};

    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_live_fake_state(base: &Path, session_id: &str, name: Option<&str>) -> SessionState {
        let pid = std::process::id();
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let start: u64 = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .unwrap()
            .trim()
            .to_string();
        let paths = SessionPaths::for_session(base, session_id);
        fs::create_dir_all(&paths.work).unwrap();
        fs::write(&paths.ctl_sock, b"").unwrap();
        let state = SessionState {
            session_id: session_id.to_string(),
            name: name.map(str::to_string),
            boot_id,
            daemon_pid: pid,
            daemon_start: start,
            resolution: Resolution::DEFAULT,
            policy: SandboxPolicy::default(),
            paths,
        };
        fs::create_dir_all(base).unwrap();
        fs::write(
            base.join("session.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        state
    }

    #[test]
    fn shared_mcp_server_enforces_capability_session_ids_and_hides_siblings() {
        let root = temp_dir("unbox-multi-mcp");
        let mgr = SessionManager::new(root.clone());
        mgr.acquire_root_lease();

        // Agent 1 starts session with display label "browser" -> gets root_base.
        let (slot1, base1) = match mgr.plan_start(None, Some("browser"), true).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base),
            StartPlan::Attach { .. } => panic!("expected Start for agent 1"),
        };
        let st1 = write_live_fake_state(&base1, "s-aaa-capability-1", Some("browser"));
        assert_eq!(mgr.finish_start(slot1, true, Some(&st1)), 1);

        // Single-session mode: omitting `session` routes cleanly to Agent 1.
        let resolved = mgr.resolve(None).unwrap();
        assert_eq!(resolved.base, base1);

        // Agent 2 starts with the EXACT SAME display label "browser" -> MUST NOT
        // attach to or replace Agent 1; gets a brand-new isolated sub-base!
        let (slot2, base2, iso2) = match mgr.plan_start(None, Some("browser"), false).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base, target.isolated),
            StartPlan::Attach { .. } => {
                panic!("same display name must never attach to sibling session")
            }
        };
        assert!(iso2);
        assert_ne!(base2, base1);
        let st2 = write_live_fake_state(&base2, "s-bbb-capability-2", Some("browser"));
        assert_eq!(mgr.finish_start(slot2, true, Some(&st2)), 2);

        // Multi-session safety: omitting `session` MUST fail fast WITHOUT leaking
        // any sibling session_id or display name.
        let ambig = mgr.resolve(None).unwrap_err();
        assert!(ambig.contains("multiple active sessions"), "got: {ambig}");
        assert!(!ambig.contains("s-aaa-capability-1"));
        assert!(!ambig.contains("s-bbb-capability-2"));
        assert!(!ambig.contains("browser"));

        let ambig_stop = mgr.resolve_stop(None).unwrap_err();
        assert!(
            ambig_stop.contains("multiple active sessions"),
            "got: {ambig_stop}"
        );
        assert!(!ambig_stop.contains("s-aaa-capability-1"));

        // Display name is NOT an authorized selector; only exact session_id works.
        assert!(mgr.resolve(Some("browser")).is_err());
        assert_eq!(mgr.resolve(Some("s-aaa-capability-1")).unwrap().base, base1);
        assert_eq!(mgr.resolve(Some("s-bbb-capability-2")).unwrap().base, base2);

        // Status without selector reports count only (no sibling IDs/names).
        match mgr.plan_status(None) {
            StatusPlan::Multiple { active_count } => assert_eq!(active_count, 2),
            _ => panic!("expected Multiple status"),
        }

        // Stopping Agent 1 by exact session_id removes only slot 1.
        let stop1 = mgr
            .resolve_stop(Some("s-aaa-capability-1"))
            .unwrap()
            .unwrap();
        assert_eq!(stop1.base, base1);
        let _ = fs::remove_file(base1.join("session.json"));
        mgr.remove_slot(stop1.slot_id);
        assert_eq!(mgr.active_count(), 1);
        assert_eq!(mgr.resolve(None).unwrap().base, base2);

        // Idempotent stop on already-stopped or unknown selector never touches Agent 2.
        assert!(
            mgr.resolve_stop(Some("s-aaa-capability-1"))
                .unwrap()
                .is_none()
        );
        assert!(mgr.resolve_stop(Some("browser")).unwrap().is_none());
        assert_eq!(mgr.active_count(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn new_mcp_process_never_adopts_live_daemon_unless_exact_session_id_supplied() {
        let root = temp_dir("unbox-no-adopt");
        let existing = write_live_fake_state(&root, "s-dead-mcp-owner-1", Some("kept-open"));

        // A brand-new MCP process starts against `root`, where `existing` is still
        // running without an MCP owner lock.
        let mgr = SessionManager::new(root.clone());
        mgr.acquire_root_lease();

        // Must NOT see, resolve, or stop the pre-existing session implicitly.
        assert!(matches!(mgr.plan_status(None), StatusPlan::Empty { .. }));
        assert!(mgr.resolve(None).is_err());
        assert!(mgr.resolve_stop(None).unwrap().is_none());

        // Starting a new session allocates an isolated base without clobbering `existing`.
        let (slot1, base1) = match mgr.plan_start(None, None, false).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base),
            StartPlan::Attach { .. } => panic!("must never auto-attach to external live daemon"),
        };
        assert_ne!(base1, root);
        mgr.finish_start(slot1, true, None);

        // Supplying the exact unguessable session_id explicitly attaches cleanly.
        let attached = mgr.resolve(Some(&existing.session_id)).unwrap();
        assert_eq!(attached.base, root);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unnamed_fresh_start_while_another_session_is_live_allocates_new_slot() {
        let root = temp_dir("unbox-multi-unnamed");
        let mgr = SessionManager::new(root.clone());
        mgr.acquire_root_lease();

        let (slot1, base1) = match mgr.plan_start(None, None, true).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base),
            StartPlan::Attach { .. } => panic!("expected Start"),
        };
        let st1 = write_live_fake_state(&base1, "s-111-1", None);
        mgr.finish_start(slot1, true, Some(&st1));

        // Second concurrent agent calls `start {fresh: true}` without a name:
        // must NOT clobber Agent 1's live session!
        let (slot2, base2) = match mgr.plan_start(None, None, true).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base),
            StartPlan::Attach { .. } => panic!("expected Start for 2nd concurrent agent"),
        };
        assert_ne!(base2, base1);
        let st2 = write_live_fake_state(&base2, "s-222-2", None);
        assert_eq!(mgr.finish_start(slot2, true, Some(&st2)), 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unnamed_non_fresh_start_never_attaches_to_inflight_or_existing_session() {
        let root = temp_dir("unbox-multi-no-implicit-attach");
        let mgr = SessionManager::new(root.clone());
        mgr.acquire_root_lease();

        // First unnamed start is still in-flight (starting: true).
        let (slot1, base1) = match mgr.plan_start(None, None, false).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base),
            StartPlan::Attach { .. } => panic!("expected Start for first caller"),
        };

        // Second concurrent unnamed start must NOT attach to the in-flight slot.
        let (slot2, base2, iso2) = match mgr.plan_start(None, None, false).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base, target.isolated),
            StartPlan::Attach { .. } => {
                panic!("unnamed start must not attach to in-flight sibling session")
            }
        };
        assert!(iso2);
        assert_ne!(base2, base1);

        let st1 = write_live_fake_state(&base1, "s-inflight-1", None);
        assert_eq!(mgr.finish_start(slot1, true, Some(&st1)), 2);
        let st2 = write_live_fake_state(&base2, "s-inflight-2", None);
        assert_eq!(mgr.finish_start(slot2, true, Some(&st2)), 2);

        // Even after a single session is fully started, omitting session/name/fresh
        // starts a fresh isolated session instead of silently attaching.
        let _ = fs::remove_file(base2.join("session.json"));
        mgr.remove_slot(Some(slot2));
        assert_eq!(mgr.active_count(), 1);
        let (slot3, base3) = match mgr.plan_start(None, None, false).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base),
            StartPlan::Attach { .. } => {
                panic!("unnamed start must not implicitly attach to existing session")
            }
        };
        assert_ne!(base3, base1);
        mgr.finish_start(slot3, true, None);

        let _ = fs::remove_dir_all(&root);
    }
}
