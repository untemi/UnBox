//! Multi-session manager for `unbox-mcp`.
//!
//! Enables a single `unbox mcp` stdio process (for example when a host harness
//! multiplexes multiple concurrent agent threads over one shared MCP server) to
//! host multiple completely isolated UnBox sessions simultaneously without
//! collisions, while remaining zero-config and backwards-compatible when only
//! one session is active.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use unbox_compositor::session::{self, McpLease};
use unbox_core::SessionState;

/// Sanitize a user-supplied session label the same way `session::start_named`
/// does so lookups and stored names always match.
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

#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub session_id: Option<String>,
    pub name: Option<String>,
    pub base: PathBuf,
    pub isolated: bool,
    pub resolution: Option<String>,
    pub starting: bool,
}

impl SessionSummary {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "base": self.base.display().to_string(),
            "isolated": self.isolated,
        });
        if let Some(map) = obj.as_object_mut() {
            if let Some(ref id) = self.session_id {
                map.insert("session_id".into(), json!(id));
            }
            if let Some(ref name) = self.name {
                map.insert("name".into(), json!(name));
            }
            if let Some(ref res) = self.resolution {
                map.insert("resolution".into(), json!(res));
            }
            if self.starting {
                map.insert("starting".into(), json!(true));
            }
        }
        obj
    }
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
        summaries: Vec<SessionSummary>,
    },
    NotFound {
        selector: String,
        summaries: Vec<SessionSummary>,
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

    fn summary(&self) -> SessionSummary {
        let loaded = session::load(&self.base).ok().flatten();
        let (session_id, name, resolution) = match loaded {
            Some(ref st) if session::is_alive(st) => (
                Some(st.session_id.clone()),
                st.name.clone().or_else(|| self.name.clone()),
                Some(st.resolution.to_string()),
            ),
            _ => (self.session_id.clone(), self.name.clone(), None),
        };
        SessionSummary {
            session_id,
            name,
            base: self.base.clone(),
            isolated: self.isolated,
            resolution,
            starting: self.starting,
        }
    }

    fn label(&self) -> String {
        match (&self.name, &self.session_id) {
            (Some(n), Some(id)) => format!("\"{n}\" ({id})"),
            (Some(n), None) => format!("\"{n}\" (starting)"),
            (None, Some(id)) => id.clone(),
            (None, None) => self.base.display().to_string(),
        }
    }
}

struct Inner {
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
    /// separate `unbox mcp` OS processes automatically isolate from each other.
    pub fn acquire_root_lease(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.root_lease.is_some() {
            return;
        }
        if let Ok(lease) = session::acquire_mcp_lease(&inner.root_base) {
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

        // If `root_base` isn't tracked yet but has a live daemon started
        // previously (e.g. before this MCP process connected), decide whether
        // to adopt it or let `fresh: true` replace it.
        if !has_root_slot(&inner.slots)
            && let Ok(Some(ext)) = session::load(&inner.root_base)
            && session::is_alive(&ext)
        {
            let should_adopt = if selector.is_some() {
                true
            } else if fresh && inner.slots.is_empty() {
                // Single-agent `fresh: true` on startup should replace an
                // abandoned daemon on root_base rather than spawning a second one.
                false
            } else {
                true
            };
            if should_adopt {
                adopt_root_locked(&mut inner, &ext);
            }
        }

        // Case 1: explicit `session` selector provided.
        if let Some(sel) = selector {
            if let Some(idx) = find_slot(&inner.slots, sel) {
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
                "no_session: unknown session '{sel}' (active: {}); omit 'session' (and pass 'name' if desired) to start a new session",
                describe_active(&inner.slots)
            ));
        }

        // Case 2: matching named slot already exists in this MCP server.
        if let Some(ref wanted_name) = clean_name
            && let Some(idx) = find_slot_by_name(&inner.slots, wanted_name)
        {
            let target = inner.slots[idx].target();
            if fresh {
                let slot_id = inner.slots[idx].slot_id;
                inner.slots[idx].starting = true;
                return Ok(StartPlan::Start {
                    target,
                    slot_id,
                    replace_existing: true,
                    name: Some(wanted_name.clone()),
                    is_new_slot: false,
                });
            }
            return Ok(StartPlan::Attach {
                target,
                active_sessions: inner.slots.len(),
            });
        }

        // Case 3: backwards-compatible single unnamed attach (`fresh: false`).
        if !fresh && clean_name.is_none() && inner.slots.len() == 1 {
            let target = inner.slots[0].target();
            return Ok(StartPlan::Attach {
                target,
                active_sessions: 1,
            });
        }

        // Case 4: allocate a fresh slot (reuse root_base if free, otherwise
        // lease a brand-new isolated sub-base so concurrent agents never collide).
        if !has_root_slot(&inner.slots) {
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
                replace_existing: fresh,
                name: clean_name,
                is_new_slot: true,
            })
        } else {
            let lease =
                session::acquire_isolated_mcp_lease(&inner.root_base).map_err(|e| e.to_string())?;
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
                replace_existing: true,
                name: clean_name,
                is_new_slot: true,
            })
        }
    }

    /// Record the outcome of a planned `start` operation. Returns the total
    /// number of active sessions managed by this MCP process.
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
        adopt_live_root_if_untracked(&mut inner);

        if let Some(sel) = selector {
            if let Some(idx) = find_slot(&inner.slots, sel) {
                return Ok(inner.slots[idx].target());
            }
            return Err(format!(
                "no_session: unknown session '{sel}' (active: {})",
                describe_active(&inner.slots)
            ));
        }

        match inner.slots.len() {
            0 => Ok(TargetSession {
                slot_id: None,
                base: inner.root_base.clone(),
                isolated: inner.root_isolated,
                op_lock: Arc::clone(&inner.root_op_lock),
            }),
            1 => Ok(inner.slots[0].target()),
            _ => Err(format!(
                "invalid_args: multiple active sessions in this MCP server ({}); pass session: \"<session_id or name>\" to target yours",
                describe_active(&inner.slots)
            )),
        }
    }

    /// Resolve a target session for `session {action: "stop"}`.
    /// Returns `Ok(None)` when an explicit `session` selector is already gone
    /// (idempotent stop without touching other sessions).
    pub fn resolve_stop(&self, selector: Option<&str>) -> Result<Option<TargetSession>, String> {
        session::reap_daemon_children();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune_dead_locked(&mut inner);
        adopt_live_root_if_untracked(&mut inner);

        if let Some(sel) = selector {
            return Ok(find_slot(&inner.slots, sel).map(|idx| inner.slots[idx].target()));
        }

        match inner.slots.len() {
            0 => Ok(Some(TargetSession {
                slot_id: None,
                base: inner.root_base.clone(),
                isolated: inner.root_isolated,
                op_lock: Arc::clone(&inner.root_op_lock),
            })),
            1 => Ok(Some(inner.slots[0].target())),
            _ => Err(format!(
                "invalid_args: multiple active sessions in this MCP server ({}); pass session: \"<session_id or name>\" so you only stop your own session",
                describe_active(&inner.slots)
            )),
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
        adopt_live_root_if_untracked(&mut inner);

        if let Some(sel) = selector {
            if let Some(idx) = find_slot(&inner.slots, sel) {
                return StatusPlan::Single {
                    target: inner.slots[idx].target(),
                    active_sessions: inner.slots.len(),
                };
            }
            return StatusPlan::NotFound {
                selector: sel.to_string(),
                summaries: inner.slots.iter().map(SessionSlot::summary).collect(),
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
            _ => StatusPlan::Multiple {
                summaries: inner.slots.iter().map(SessionSlot::summary).collect(),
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

fn adopt_root_locked(inner: &mut Inner, state: &SessionState) {
    let slot_id = alloc_slot_id(inner);
    inner.slots.push(SessionSlot {
        slot_id,
        base: inner.root_base.clone(),
        isolated: inner.root_isolated,
        is_root: true,
        session_id: Some(state.session_id.clone()),
        name: state.name.clone(),
        starting: false,
        _lease: None,
        op_lock: Arc::clone(&inner.root_op_lock),
    });
}

fn adopt_live_root_if_untracked(inner: &mut Inner) {
    if !has_root_slot(&inner.slots)
        && let Ok(Some(ext)) = session::load(&inner.root_base)
        && session::is_alive(&ext)
    {
        adopt_root_locked(inner, &ext);
    }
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

fn find_slot(slots: &[SessionSlot], selector: &str) -> Option<usize> {
    // 1. Exact session_id match.
    if let Some(idx) = slots
        .iter()
        .position(|s| s.session_id.as_deref() == Some(selector))
    {
        return Some(idx);
    }
    // 2. Exact name match.
    if let Some(idx) = slots
        .iter()
        .position(|s| s.name.as_deref() == Some(selector))
    {
        return Some(idx);
    }
    // 3. Unique case-insensitive name match.
    let mut matches = slots.iter().enumerate().filter(|(_, s)| {
        s.name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(selector))
    });
    let first = matches.next()?;
    if matches.next().is_none() {
        Some(first.0)
    } else {
        None
    }
}

fn find_slot_by_name(slots: &[SessionSlot], name: &str) -> Option<usize> {
    if let Some(idx) = slots.iter().position(|s| s.name.as_deref() == Some(name)) {
        return Some(idx);
    }
    let mut matches = slots.iter().enumerate().filter(|(_, s)| {
        s.name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    });
    let first = matches.next()?;
    if matches.next().is_none() {
        Some(first.0)
    } else {
        None
    }
}

fn describe_active(slots: &[SessionSlot]) -> String {
    if slots.is_empty() {
        return "none".to_string();
    }
    slots
        .iter()
        .map(SessionSlot::label)
        .collect::<Vec<_>>()
        .join(", ")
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
        let state = SessionState {
            session_id: session_id.to_string(),
            name: name.map(str::to_string),
            boot_id,
            daemon_pid: pid,
            daemon_start: start,
            resolution: Resolution::DEFAULT,
            policy: SandboxPolicy::default(),
            paths: SessionPaths::for_session(base, session_id),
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
    fn shared_mcp_server_isolates_multiple_named_sessions_and_rejects_ambiguous_calls() {
        let root = temp_dir("unbox-multi-mcp");
        let mgr = SessionManager::new(root.clone());
        mgr.acquire_root_lease();

        // Agent 1 starts session "fast-low" -> gets root_base.
        let (slot1, base1) = match mgr.plan_start(None, Some("fast-low"), true).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base),
            StartPlan::Attach { .. } => panic!("expected Start for agent 1"),
        };
        let st1 = write_live_fake_state(&base1, "s-aaa-1", Some("fast-low"));
        assert_eq!(mgr.finish_start(slot1, true, Some(&st1)), 1);

        // Single-session mode: omitting `session` routes cleanly to Agent 1.
        let resolved = mgr.resolve(None).unwrap();
        assert_eq!(resolved.base, base1);

        // Agent 2 starts session "normal-low" with fresh=true -> MUST NOT touch Agent 1;
        // gets a brand-new isolated sub-base!
        let (slot2, base2, iso2) = match mgr.plan_start(None, Some("normal-low"), true).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base, target.isolated),
            StartPlan::Attach { .. } => panic!("expected Start for agent 2"),
        };
        assert!(iso2);
        assert_ne!(base2, base1);
        let st2 = write_live_fake_state(&base2, "s-bbb-2", Some("normal-low"));
        assert_eq!(mgr.finish_start(slot2, true, Some(&st2)), 2);

        // Agent 3 starts session "normal-max" with fresh=true -> gets a 3rd distinct base!
        let (slot3, base3, iso3) = match mgr.plan_start(None, Some("normal-max"), true).unwrap() {
            StartPlan::Start {
                target, slot_id, ..
            } => (slot_id, target.base, target.isolated),
            StartPlan::Attach { .. } => panic!("expected Start for agent 3"),
        };
        assert!(iso3);
        assert_ne!(base3, base1);
        assert_ne!(base3, base2);
        let st3 = write_live_fake_state(&base3, "s-ccc-3", Some("normal-max"));
        assert_eq!(mgr.finish_start(slot3, true, Some(&st3)), 3);

        // Multi-session safety: omitting `session` MUST fail fast with an ambiguity error.
        let ambig = mgr.resolve(None).unwrap_err();
        assert!(ambig.contains("multiple active sessions"), "got: {ambig}");
        let ambig_stop = mgr.resolve_stop(None).unwrap_err();
        assert!(
            ambig_stop.contains("multiple active sessions"),
            "got: {ambig_stop}"
        );

        // Explicit `session` by name OR session_id routes to the exact right base.
        assert_eq!(mgr.resolve(Some("fast-low")).unwrap().base, base1);
        assert_eq!(mgr.resolve(Some("s-bbb-2")).unwrap().base, base2);
        assert_eq!(mgr.resolve(Some("NORMAL-MAX")).unwrap().base, base3);

        // Status without selector reports all 3 sessions cleanly.
        match mgr.plan_status(None) {
            StatusPlan::Multiple { summaries } => assert_eq!(summaries.len(), 3),
            _ => panic!("expected Multiple status"),
        }

        // Stopping Agent 1 removes only slot 1; Agent 2 & 3 stay isolated.
        let stop1 = mgr.resolve_stop(Some("fast-low")).unwrap().unwrap();
        assert_eq!(stop1.base, base1);
        let _ = fs::remove_file(base1.join("session.json"));
        mgr.remove_slot(stop1.slot_id);
        assert_eq!(mgr.active_count(), 2);

        // Stopping Agent 2 leaves only Agent 3 -> omitting `session` becomes unambiguous again!
        let stop2 = mgr.resolve_stop(Some("s-bbb-2")).unwrap().unwrap();
        let _ = fs::remove_file(base2.join("session.json"));
        mgr.remove_slot(stop2.slot_id);
        assert_eq!(mgr.active_count(), 1);
        assert_eq!(mgr.resolve(None).unwrap().base, base3);

        // Idempotent stop on already-stopped session returns Ok(None) without touching Agent 3.
        assert!(mgr.resolve_stop(Some("fast-low")).unwrap().is_none());
        assert_eq!(mgr.active_count(), 1);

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
}
