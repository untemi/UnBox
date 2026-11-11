//! Rust AT-SPI bridge.
//!
//! This process runs inside the sandbox and speaks one JSON object per line on
//! a Unix socket. It exposes accessibility reads and semantic actions only. It
//! never injects input, never opens files, and never runs shell commands.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use atspi::connection::AccessibilityConnection;
use atspi::events::focus::FocusEvent;
use atspi::events::object::{AnnouncementEvent, StateChangedEvent, TextChangedEvent};
use atspi::events::{
    Event, ObjectEvents, WindowEvents, traits::EventProperties, traits::EventTypeProperties,
};
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::action::ActionProxy;
use atspi::proxy::component::ComponentProxy;
use atspi::proxy::editable_text::EditableTextProxy;
use atspi::proxy::selection::SelectionProxy;
use atspi::proxy::table::TableProxy;
use atspi::proxy::table_cell::TableCellProxy;
use atspi::proxy::text::TextProxy;
use atspi::proxy::value::ValueProxy;
use atspi::zbus;
use atspi::{CoordType, ScrollType, State};
use futures_lite::StreamExt;
use futures_lite::future::block_on;
use serde::Serialize;
use serde_json::{Value, json};

const MAX_NODES: usize = 250;
const MAX_DEPTH: usize = 25;
const MAX_TEXT: usize = 400;
const MAX_LINE: usize = 1 << 20;
const EVENT_HISTORY: usize = 256;
const SNAPSHOT_HISTORY: usize = 100;

#[derive(Debug)]
struct Error(String);

impl From<zbus::Error> for Error {
    fn from(error: zbus::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<atspi::AtspiError> for Error {
    fn from(error: atspi::AtspiError) -> Self {
        Self(error.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self(error.to_string())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, Serialize)]
struct Row {
    #[serde(rename = "ref")]
    reference: String,
    depth: usize,
    role: String,
    name: String,
    value: String,
    states: Vec<String>,
    actions: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    interfaces: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bounds: Option<[i32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cell: Option<[i32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grid: Option<[i32; 2]>,
}

#[derive(Clone, Debug)]
struct SnapshotMeta {
    app: String,
    window: String,
    pid: u32,
    window_id: u64,
    truncated: bool,
    rows: Vec<Row>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
struct EventRecord {
    interface: String,
    member: String,
    sender: String,
    path: String,
    text: String,
    state: String,
    enabled: Option<bool>,
    property: String,
}

#[derive(Default)]
struct EventLog {
    sequence: u64,
    recent: VecDeque<EventRecord>,
}

struct Events {
    log: Mutex<EventLog>,
    changed: Condvar,
}

impl Events {
    fn new() -> Self {
        Self {
            log: Mutex::new(EventLog::default()),
            changed: Condvar::new(),
        }
    }

    fn push(&self, record: EventRecord) {
        if let Ok(mut log) = self.log.lock() {
            log.sequence = log.sequence.wrapping_add(1);
            if log.recent.len() >= EVENT_HISTORY {
                log.recent.pop_front();
            }
            log.recent.push_back(record);
        }
        self.changed.notify_all();
    }

    fn sequence(&self) -> u64 {
        self.log.lock().map(|log| log.sequence).unwrap_or(0)
    }

    fn wait_since(&self, sequence: u64, timeout: Duration) -> u64 {
        let Ok(log) = self.log.lock() else {
            thread::sleep(timeout);
            return sequence;
        };
        let (log, _) = self
            .changed
            .wait_timeout_while(log, timeout, |log| log.sequence == sequence)
            .unwrap_or_else(|error| error.into_inner());
        log.sequence
    }
}

struct Bridge {
    connection: AccessibilityConnection,
    token: String,
    counter: u64,
    refs: HashMap<String, atspi::ObjectRefOwned>,
    snapshots: HashMap<String, SnapshotMeta>,
    previous: HashMap<String, String>,
    events: Arc<Events>,
}

impl Bridge {
    fn new(connection: AccessibilityConnection) -> Self {
        let token = token();
        let events = start_events(&connection);
        Self {
            connection,
            token,
            counter: 0,
            refs: HashMap::new(),
            snapshots: HashMap::new(),
            previous: HashMap::new(),
            events,
        }
    }

    async fn windows(&self) -> Result<Value> {
        let root = self.connection.root_accessible_on_registry().await?;
        let apps = root.get_children().await?;
        let mut windows = Vec::new();
        for app_ref in apps {
            if app_ref.is_null() {
                continue;
            }
            let app_name = self.accessible_name(&app_ref).await.unwrap_or_default();
            let app_pid = self.pid_for(&app_ref).await.unwrap_or(0);
            let children = match self.children(&app_ref).await {
                Ok(children) => children,
                Err(_) => continue,
            };
            for window in children {
                if window.is_null() {
                    continue;
                }
                let (window_name, role, child_count) = self.window_info(&window).await;
                windows.push(json!({
                    "app": app_name,
                    "pid": app_pid,
                    "window": window_name,
                    "role": role,
                    "children": child_count,
                }));
                if windows.len() >= 64 {
                    break;
                }
            }
            if windows.len() >= 64 {
                break;
            }
        }
        Ok(json!({"ok": true, "windows": windows}))
    }

    async fn snapshot(&mut self, request: &Value) -> Result<Value> {
        let app_hint = string_field(request, "app");
        let window_hint = string_field(request, "window");
        let query = string_field(request, "query");
        let since = string_field(request, "since");
        let max_nodes = bounded_usize(request, "max_nodes", MAX_NODES, 1, MAX_NODES);
        let max_depth = bounded_usize(request, "max_depth", MAX_DEPTH, 1, MAX_DEPTH);
        let retries = bounded_usize(request, "retries", 10, 1, 50);
        let pid_hint = request.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
        let window_id = request
            .get("window_id")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let include_bounds = request
            .get("bounds")
            .and_then(Value::as_bool)
            .unwrap_or(!query.is_empty());
        let include_values = request
            .get("values")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut picked = None;
        for _ in 0..retries {
            if let Some(found) = self.pick(&app_hint, &window_hint, pid_hint).await {
                picked = Some(found);
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let Some(picked) = picked else {
            return Err(Error("ax_unavailable: no matching window".into()));
        };
        self.snapshot_window(
            picked,
            pid_hint,
            window_id,
            max_nodes,
            max_depth,
            &query,
            &since,
            include_bounds,
            include_values,
            Duration::from_secs(8),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn snapshot_window(
        &mut self,
        picked: Picked,
        request_pid: u32,
        request_window_id: u64,
        max_nodes: usize,
        max_depth: usize,
        query: &str,
        since: &str,
        include_bounds: bool,
        include_values: bool,
        time_budget: Duration,
    ) -> Result<Value> {
        let snap = format!("s{}", self.counter + 1);
        let mut budget = Budget {
            rows: max_nodes,
            depth: max_depth,
            visited: 0,
            visit_limit: if query.is_empty() { 10_000 } else { 20_000 },
            truncated: false,
            deadline: Instant::now() + time_budget,
        };
        let mut rows = Vec::new();
        let mut refs = HashMap::new();
        let mut stack = vec![(picked.window.clone(), 0usize)];
        while let Some((node, depth)) = stack.pop() {
            if rows.len() >= budget.rows
                || depth > budget.depth
                || budget.visited >= budget.visit_limit
                || Instant::now() >= budget.deadline
            {
                budget.truncated = true;
                break;
            }
            budget.visited += 1;
            let Ok(proxy) = self.accessible(&node).await else {
                continue;
            };
            let role = match proxy.get_role().await {
                Ok(role) => role,
                Err(_) => continue,
            };
            let role_name = role.name().to_string();
            let name = proxy.name().await.unwrap_or_default().trim().to_string();
            let name = truncate(&name, 200);
            let states = proxy
                .get_state()
                .await
                .map(|states| {
                    states
                        .iter()
                        .map(|state| state.to_static_str().to_string())
                        .take(20)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let actions = self.actions(&node).await.unwrap_or_default();
            let value = self
                .text_of(&node, &role_name, include_values)
                .await
                .unwrap_or_default();
            let mut keep = true;
            if !query.is_empty() {
                let query = query.to_lowercase();
                keep = keep
                    && (name.to_lowercase().contains(&query)
                        || value.to_lowercase().contains(&query)
                        || role_name.to_lowercase().contains(&query));
            }
            if keep {
                let reference = format!("a{}:{}:{}", self.token, snap, rows.len());
                let bounds = if include_bounds {
                    self.bounds_of(&node).await.ok()
                } else {
                    None
                };
                let interfaces = self.interface_names(&node).await.unwrap_or_default();
                let (cell, grid) = self.table_meta(&node, &role_name).await;
                rows.push(Row {
                    reference: reference.clone(),
                    depth,
                    role: role_name.clone(),
                    name,
                    value: truncate(&value, MAX_TEXT),
                    states,
                    actions,
                    interfaces,
                    bounds,
                    cell,
                    grid,
                });
                refs.insert(reference, node.clone());
            }
            if depth < max_depth
                && let Ok(children) = proxy.get_children().await
            {
                for child in children.into_iter().rev() {
                    if !child.is_null() {
                        stack.push((child, depth + 1));
                    }
                }
            }
        }

        let total = rows.len();
        let pid = if request_pid != 0 {
            request_pid
        } else {
            self.pid_for(&picked.app_ref).await.unwrap_or(0)
        };
        self.counter += 1;
        let snapshot_id = format!("s{}", self.counter);
        let window_id = request_window_id;
        let meta = SnapshotMeta {
            app: picked.app_name.clone(),
            window: picked.window_name.clone(),
            pid,
            window_id,
            truncated: budget.truncated,
            rows: rows.clone(),
        };
        let previous = self.previous.insert(
            format!("{}|{}", picked.app_name, picked.window_name),
            snapshot_id.clone(),
        );
        self.snapshots.insert(snapshot_id.clone(), meta.clone());
        self.refs.extend(refs);
        self.prune();

        let diff = if !since.is_empty() && since != snapshot_id {
            self.snapshots
                .get(since)
                .filter(|old| old.app == meta.app && old.window == meta.window)
                .map(|old| diff_rows(&old.rows, &rows))
        } else {
            None
        };
        Ok(json!({
            "ok": true,
            "snapshot": snapshot_id,
            "app": meta.app,
            "window": meta.window,
            "rows": rows,
            "total": total,
            "truncated": meta.truncated,
            "previous": previous,
            "diff": diff,
        }))
    }

    fn prune(&mut self) {
        while self.snapshots.len() > SNAPSHOT_HISTORY {
            let Some(old) = self.snapshots.keys().next().cloned() else {
                break;
            };
            self.snapshots.remove(&old);
            let prefix = format!("a{}:{}:", self.token, old);
            self.refs
                .retain(|reference, _| !reference.starts_with(&prefix));
        }
    }

    async fn action(&self, request: &Value) -> Result<Value> {
        let reference = string_field(request, "ref");
        let action = string_field(request, "action");
        let text = string_field(request, "text");
        let Some(node) = self.refs.get(&reference).cloned() else {
            return Err(Error("stale_ref: unknown ref".into()));
        };
        let role = match self.accessible(&node).await {
            Ok(proxy) => proxy
                .get_role()
                .await
                .map(|role| role.name().to_string())
                .unwrap_or_default(),
            Err(_) => String::new(),
        };
        match action.as_str() {
            "click" | "press" => self.action_click(&node, &role).await,
            "focus" => self.action_focus(&node).await,
            "set_value" => self.action_set_value(&node, &text).await,
            "set_text" => self.action_set_text(&node, &text).await,
            "do_action" => self.action_named(&node, &text).await,
            "expand" | "collapse" => self.action_expand(&node, action == "expand").await,
            "toggle" => self.action_toggle(&node).await,
            "select" => self.action_select(&node, &text).await,
            "select_text" => self.action_select_text(&node, &text).await,
            "scroll" => self.action_scroll(&node, &text).await,
            "get_text" => {
                let value = self.text_of(&node, &role, true).await?;
                Ok(json!({"ok": true, "value": value, "role": role}))
            }
            other => Err(Error(format!("unknown_action: {other}"))),
        }
    }

    async fn action_click(&self, node: &atspi::ObjectRefOwned, role: &str) -> Result<Value> {
        let actions = self.actions(node).await?;
        let wanted = [
            "click",
            "press",
            "activate",
            "toggle",
            "select",
            "expand or contract",
        ];
        let index = wanted.iter().find_map(|name| {
            actions
                .iter()
                .position(|action| action.eq_ignore_ascii_case(name))
        });
        let Some(index) = index else {
            return Err(Error("not_actionable: no click action".into()));
        };
        let proxy = self.action_proxy(node).await?;
        let done = proxy.do_action(index as i32).await?;
        Ok(json!({
            "ok": done,
            "effect": if done { "confirmed" } else { "unverifiable" },
            "method": "ax",
            "action": actions[index],
            "role": role,
        }))
    }

    async fn action_focus(&self, node: &atspi::ObjectRefOwned) -> Result<Value> {
        let proxy = self.component(node).await?;
        if proxy.grab_focus().await? {
            Ok(json!({"ok": true, "effect": "confirmed", "method": "ax"}))
        } else {
            Err(Error("not_actionable: cannot focus".into()))
        }
    }

    async fn action_set_value(&self, node: &atspi::ObjectRefOwned, text: &str) -> Result<Value> {
        let role = self
            .accessible(node)
            .await?
            .get_role()
            .await
            .map(|role| role.name().to_string())
            .unwrap_or_default();
        if !matches!(
            role.as_str(),
            "slider"
                | "spin button"
                | "progress bar"
                | "scroll bar"
                | "level bar"
                | "dial"
                | "meter"
        ) {
            return self.action_set_text(node, text).await;
        }
        if let Ok(proxy) = self.value(node).await
            && proxy.current_value().await.is_ok()
        {
            let target: f64 = text
                .parse()
                .map_err(|_| Error("invalid_value: value must be a number".into()))?;
            if proxy.set_current_value(target).await.is_ok() {
                let deadline = Instant::now() + Duration::from_millis(500);
                let mut current = proxy.current_value().await.ok();
                while current.is_some_and(|value| (value - target).abs() > 1e-6)
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(30));
                    current = proxy.current_value().await.ok();
                }
                let confirmed = current.is_some_and(|value| (value - target).abs() < 1e-6);
                return Ok(if confirmed {
                    json!({
                        "ok": true,
                        "effect": "confirmed",
                        "method": "ax",
                        "value": current,
                    })
                } else {
                    json!({
                        "ok": true,
                        "effect": "changed",
                        "method": "ax",
                        "verified": false,
                    })
                });
            }
        }
        self.action_set_text(node, text).await
    }

    async fn action_set_text(&self, node: &atspi::ObjectRefOwned, text: &str) -> Result<Value> {
        let interfaces = self.interface_names(node).await.unwrap_or_default();
        if !interfaces.iter().any(|name| name == "editabletext") {
            return Err(Error("not_actionable: object is not editable text".into()));
        }
        if let Ok(component) = self.component(node).await {
            let _ = component.grab_focus().await;
        }
        let editable = self.editable(node).await?;
        let done = editable.set_text_contents(text).await?;
        let current = self.text_of(node, "", false).await.unwrap_or_default();
        Ok(json!({
            "ok": done,
            "effect": if current == text { "confirmed" } else { "changed" },
            "method": "ax",
            "value": truncate(&current, MAX_TEXT),
        }))
    }

    async fn action_named(&self, node: &atspi::ObjectRefOwned, name: &str) -> Result<Value> {
        let actions = self.actions(node).await?;
        let Some(index) = actions
            .iter()
            .position(|action| action.eq_ignore_ascii_case(name))
        else {
            return Err(Error(format!("not_actionable: no action named {name}")));
        };
        let proxy = self.action_proxy(node).await?;
        let done = proxy.do_action(index as i32).await?;
        Ok(json!({
            "ok": done,
            "effect": if done { "confirmed" } else { "unverifiable" },
            "method": "ax",
            "action": actions[index],
        }))
    }

    async fn action_expand(&self, node: &atspi::ObjectRefOwned, expand: bool) -> Result<Value> {
        let actions = self.actions(node).await?;
        let state = self
            .accessible(node)
            .await?
            .get_state()
            .await
            .unwrap_or_default();
        let expanded = state.contains(State::Expanded);
        if expanded == expand {
            return Ok(json!({
                "ok": true,
                "effect": "confirmed",
                "method": "ax",
                "expanded": expanded,
            }));
        }
        let wanted = if expand { "expand" } else { "collapse" };
        let index = actions
            .iter()
            .position(|action| action.eq_ignore_ascii_case(wanted))
            .or_else(|| {
                actions
                    .iter()
                    .position(|action| action.eq_ignore_ascii_case("expand or contract"))
            });
        let Some(index) = index else {
            return Err(Error(format!("not_actionable: no {wanted} action")));
        };
        let proxy = self.action_proxy(node).await?;
        let done = proxy.do_action(index as i32).await?;
        Ok(json!({
            "ok": done,
            "effect": if done { "confirmed" } else { "unverifiable" },
            "method": "ax",
            "action": actions[index],
            "expanded": expand,
        }))
    }

    async fn action_toggle(&self, node: &atspi::ObjectRefOwned) -> Result<Value> {
        let actions = self.actions(node).await?;
        let Some(index) = actions
            .iter()
            .position(|action| action.eq_ignore_ascii_case("toggle"))
        else {
            return self.action_click(node, "").await;
        };
        let proxy = self.action_proxy(node).await?;
        let done = proxy.do_action(index as i32).await?;
        Ok(json!({
            "ok": done,
            "effect": if done { "confirmed" } else { "unverifiable" },
            "method": "ax",
            "action": actions[index],
        }))
    }

    async fn action_select(&self, node: &atspi::ObjectRefOwned, text: &str) -> Result<Value> {
        let index: i32 = text
            .parse()
            .map_err(|_| Error("invalid_value: index must be an integer".into()))?;
        if let Ok(selection) = self.selection(node).await {
            let done = selection.select_child(index).await?;
            return Ok(json!({
                "ok": done,
                "effect": if done { "confirmed" } else { "unverifiable" },
                "method": "ax",
                "index": index,
            }));
        }
        self.action_named(node, "select").await
    }

    async fn action_select_text(&self, node: &atspi::ObjectRefOwned, text: &str) -> Result<Value> {
        let (start, end) = text
            .split_once(',')
            .ok_or_else(|| Error("invalid_value: use start,end".into()))?;
        let start: i32 = start
            .trim()
            .parse()
            .map_err(|_| Error("invalid_value: start must be an integer".into()))?;
        let end: i32 = end
            .trim()
            .parse()
            .map_err(|_| Error("invalid_value: end must be an integer".into()))?;
        let text_proxy = self.text_proxy(node).await?;
        let done = text_proxy.set_selection(0, start, end).await?;
        Ok(json!({
            "ok": done,
            "effect": if done { "confirmed" } else { "unverifiable" },
            "method": "ax",
            "start": start,
            "end": end,
        }))
    }

    async fn action_scroll(&self, node: &atspi::ObjectRefOwned, text: &str) -> Result<Value> {
        let scroll = match text.to_lowercase().as_str() {
            "top" | "up" | "top-left" => ScrollType::TopLeft,
            "bottom" | "down" | "bottom-right" => ScrollType::BottomRight,
            "left" => ScrollType::LeftEdge,
            "right" => ScrollType::RightEdge,
            other => {
                return Err(Error(format!(
                    "invalid_value: unknown scroll target {other}"
                )));
            }
        };
        let component = self.component(node).await?;
        let done = component.scroll_to(scroll).await?;
        Ok(json!({
            "ok": done,
            "effect": if done { "confirmed" } else { "unverifiable" },
            "method": "ax",
            "target": text,
        }))
    }

    async fn ref_window(&self, reference: &str) -> Result<Value> {
        let (snap, _) = split_ref(&self.token, reference)
            .ok_or_else(|| Error("stale_ref: unknown ref".into()))?;
        let Some(meta) = self.snapshots.get(&snap) else {
            return Err(Error("stale_ref: unknown ref".into()));
        };
        Ok(json!({
            "ok": true,
            "app": meta.app,
            "window": meta.window,
            "pid": meta.pid,
            "id": meta.window_id,
        }))
    }

    async fn bounds(&self, reference: &str) -> Result<Value> {
        let Some(node) = self.refs.get(reference) else {
            return Err(Error("stale_ref: unknown ref".into()));
        };
        let bounds = self.bounds_of(node).await?;
        Ok(json!({"ok": true, "bounds": bounds}))
    }

    async fn wait(&mut self, request: &Value) -> Result<Value> {
        let kind = string_field(request, "kind");
        let text = string_field(request, "text");
        let role = string_field(request, "role");
        let name = string_field(request, "name");
        let timeout = bounded_usize(request, "timeout_ms", 5_000, 0, 60_000);
        let app = string_field(request, "app");
        let window = string_field(request, "window");
        let pid = request.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
        let window_id = request
            .get("window_id")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let deadline = Instant::now() + Duration::from_millis(timeout as u64);
        let mut sequence = self.events.sequence();
        let mut snapshot_sequence = sequence;
        let mut last_snapshot = Instant::now() - Duration::from_secs(1);
        loop {
            let current = self.events.sequence();
            if last_snapshot.elapsed() >= Duration::from_millis(250) || current != snapshot_sequence
            {
                snapshot_sequence = current;
                let targets = self.targets(&app, &window, pid).await?;
                for target in targets {
                    let snap = self
                        .snapshot_window(
                            target.clone(),
                            pid,
                            window_id,
                            MAX_NODES,
                            MAX_DEPTH,
                            if kind == "text" { &text } else { &role },
                            "",
                            false,
                            false,
                            deadline
                                .saturating_duration_since(Instant::now())
                                .min(Duration::from_secs(2)),
                        )
                        .await?;
                    let rows = snap
                        .get("rows")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    for row in rows {
                        let row_name = row.get("name").and_then(Value::as_str).unwrap_or("");
                        let row_value = row.get("value").and_then(Value::as_str).unwrap_or("");
                        let matches = if kind == "text" {
                            row_name.to_lowercase().contains(&text.to_lowercase())
                                || row_value.to_lowercase().contains(&text.to_lowercase())
                        } else {
                            row.get("role").and_then(Value::as_str) == Some(role.as_str())
                                && (name.is_empty()
                                    || row_name.to_lowercase().contains(&name.to_lowercase()))
                        };
                        if matches {
                            return Ok(json!({
                                "ok": true,
                                "found": row,
                                "snapshot": snap.get("snapshot"),
                            }));
                        }
                    }
                }
                last_snapshot = Instant::now();
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error(format!("timeout: {kind} not found")));
            }
            let next = remaining.min(Duration::from_millis(100));
            sequence = self.events.wait_since(sequence, next);
        }
    }

    async fn targets(&self, app: &str, window: &str, pid: u32) -> Result<Vec<Picked>> {
        if !app.is_empty() || !window.is_empty() || pid != 0 {
            return Ok(self.pick(app, window, pid).await.into_iter().collect());
        }
        let root = self.connection.root_accessible_on_registry().await?;
        let apps = root.get_children().await?;
        let mut targets = Vec::new();
        for app_ref in apps {
            if app_ref.is_null() {
                continue;
            }
            let app_name = self.accessible_name(&app_ref).await.unwrap_or_default();
            let app_pid = self.pid_for(&app_ref).await.unwrap_or(0);
            let Ok(children) = self.children(&app_ref).await else {
                continue;
            };
            for window_ref in children {
                if window_ref.is_null() {
                    continue;
                }
                let window_name = self.accessible_name(&window_ref).await.unwrap_or_default();
                targets.push(Picked {
                    app_ref: app_ref.clone(),
                    app_name: app_name.clone(),
                    app_pid,
                    window: window_ref,
                    window_name,
                });
                if targets.len() >= 64 {
                    return Ok(targets);
                }
            }
        }
        Ok(targets)
    }

    async fn pick(&self, app: &str, window: &str, pid: u32) -> Option<Picked> {
        let root = self.connection.root_accessible_on_registry().await.ok()?;
        let apps = root.get_children().await.ok()?;
        let mut candidates = Vec::new();
        for app_ref in apps {
            if app_ref.is_null() {
                continue;
            }
            let app_name = self.accessible_name(&app_ref).await.unwrap_or_default();
            let app_pid = self.pid_for(&app_ref).await.unwrap_or(0);
            if !app.is_empty() && !app_name.to_lowercase().contains(&app.to_lowercase()) {
                continue;
            }
            let Ok(children) = self.children(&app_ref).await else {
                continue;
            };
            for window_ref in children {
                if window_ref.is_null() {
                    continue;
                }
                let window_name = self.accessible_name(&window_ref).await.unwrap_or_default();
                if !window.is_empty()
                    && !window_name.to_lowercase().contains(&window.to_lowercase())
                {
                    continue;
                }
                let mut score = 0u64;
                if let Ok(proxy) = self.accessible(&window_ref).await {
                    if let Ok(count) = proxy.child_count().await {
                        score = count.max(0) as u64;
                    }
                    if let Ok(states) = proxy.get_state().await {
                        if states.contains(State::Active) {
                            score += 5_000;
                        }
                        if states.contains(State::Focused) {
                            score += 4_000;
                        }
                    }
                }
                candidates.push((
                    score,
                    Picked {
                        app_ref: app_ref.clone(),
                        app_name: app_name.clone(),
                        app_pid,
                        window: window_ref,
                        window_name,
                    },
                ));
            }
        }
        if candidates.is_empty() {
            return None;
        }
        if pid != 0 {
            let exact = candidates
                .iter()
                .filter(|(_, candidate)| candidate.app_pid == pid)
                .max_by_key(|(score, _)| *score);
            if let Some((_, candidate)) = exact {
                return Some(candidate.clone());
            }
            if app.is_empty() && window.is_empty() {
                return None;
            }
        }
        candidates
            .into_iter()
            .max_by_key(|(score, _)| *score)
            .map(|(_, candidate)| candidate)
    }

    async fn window_info(&self, window: &atspi::ObjectRefOwned) -> (String, String, i32) {
        let name = self.accessible_name(window).await.unwrap_or_default();
        let (role, children) = match self.accessible(window).await {
            Ok(proxy) => {
                let role = proxy
                    .get_role()
                    .await
                    .map(|role| role.name().to_string())
                    .unwrap_or_default();
                let children = proxy.child_count().await.unwrap_or(0);
                (role, children)
            }
            Err(_) => (String::new(), 0),
        };
        (name, role, children)
    }

    async fn accessible_name(&self, node: &atspi::ObjectRefOwned) -> Result<String> {
        Ok(self.accessible(node).await?.name().await?)
    }

    async fn children(&self, node: &atspi::ObjectRefOwned) -> Result<Vec<atspi::ObjectRefOwned>> {
        Ok(self.accessible(node).await?.get_children().await?)
    }

    async fn pid_for(&self, node: &atspi::ObjectRefOwned) -> Option<u32> {
        let name = node.name()?.clone();
        let dbus = zbus::fdo::DBusProxy::new(self.connection.connection())
            .await
            .ok()?;
        dbus.get_connection_unix_process_id(name.into()).await.ok()
    }

    async fn accessible(&self, node: &atspi::ObjectRefOwned) -> Result<AccessibleProxy<'_>> {
        let name = node
            .name()
            .ok_or_else(|| Error("stale_ref: node gone".into()))?;
        Ok(AccessibleProxy::builder(self.connection.connection())
            .destination(name.clone())?
            .path(node.path().clone())?
            .build()
            .await?)
    }

    async fn action_proxy(&self, node: &atspi::ObjectRefOwned) -> Result<ActionProxy<'_>> {
        let name = node
            .name()
            .ok_or_else(|| Error("stale_ref: node gone".into()))?;
        Ok(ActionProxy::builder(self.connection.connection())
            .destination(name.clone())?
            .path(node.path().clone())?
            .build()
            .await?)
    }

    async fn component(&self, node: &atspi::ObjectRefOwned) -> Result<ComponentProxy<'_>> {
        let name = node
            .name()
            .ok_or_else(|| Error("stale_ref: node gone".into()))?;
        Ok(ComponentProxy::builder(self.connection.connection())
            .destination(name.clone())?
            .path(node.path().clone())?
            .build()
            .await?)
    }

    async fn text_proxy(&self, node: &atspi::ObjectRefOwned) -> Result<TextProxy<'_>> {
        let name = node
            .name()
            .ok_or_else(|| Error("stale_ref: node gone".into()))?;
        Ok(TextProxy::builder(self.connection.connection())
            .destination(name.clone())?
            .path(node.path().clone())?
            .build()
            .await?)
    }

    async fn editable(&self, node: &atspi::ObjectRefOwned) -> Result<EditableTextProxy<'_>> {
        let name = node
            .name()
            .ok_or_else(|| Error("stale_ref: node gone".into()))?;
        Ok(EditableTextProxy::builder(self.connection.connection())
            .destination(name.clone())?
            .path(node.path().clone())?
            .build()
            .await?)
    }

    async fn value(&self, node: &atspi::ObjectRefOwned) -> Result<ValueProxy<'_>> {
        let name = node
            .name()
            .ok_or_else(|| Error("stale_ref: node gone".into()))?;
        Ok(ValueProxy::builder(self.connection.connection())
            .destination(name.clone())?
            .path(node.path().clone())?
            .build()
            .await?)
    }

    async fn selection(&self, node: &atspi::ObjectRefOwned) -> Result<SelectionProxy<'_>> {
        let name = node
            .name()
            .ok_or_else(|| Error("stale_ref: node gone".into()))?;
        Ok(SelectionProxy::builder(self.connection.connection())
            .destination(name.clone())?
            .path(node.path().clone())?
            .build()
            .await?)
    }

    async fn actions(&self, node: &atspi::ObjectRefOwned) -> Result<Vec<String>> {
        let proxy = self.action_proxy(node).await?;
        let actions = proxy.get_actions().await?;
        Ok(actions
            .into_iter()
            .map(|action| action.name.to_lowercase())
            .take(8)
            .collect())
    }

    async fn interface_names(&self, node: &atspi::ObjectRefOwned) -> Result<Vec<String>> {
        let interfaces = self.accessible(node).await?.get_interfaces().await?;
        Ok(interfaces
            .iter()
            .map(|interface| format!("{interface:?}").to_lowercase())
            .collect())
    }

    async fn table_meta(
        &self,
        node: &atspi::ObjectRefOwned,
        role: &str,
    ) -> (Option<[i32; 4]>, Option<[i32; 2]>) {
        if role.contains("table cell")
            && let Ok(proxy) = self.table_cell(node).await
            && let Ok((_, row, column, row_span, column_span)) = proxy.get_row_column_span().await
        {
            return (Some([row, column, row_span, column_span]), None);
        }
        if role.contains("table")
            && let Ok(proxy) = self.table(node).await
        {
            let rows = proxy.n_rows().await.ok();
            let columns = proxy.n_columns().await.ok();
            if let (Some(rows), Some(columns)) = (rows, columns) {
                return (None, Some([rows, columns]));
            }
        }
        (None, None)
    }

    async fn table(&self, node: &atspi::ObjectRefOwned) -> Result<TableProxy<'_>> {
        let name = node
            .name()
            .ok_or_else(|| Error("stale_ref: node gone".into()))?;
        Ok(TableProxy::builder(self.connection.connection())
            .destination(name.clone())?
            .path(node.path().clone())?
            .build()
            .await?)
    }

    async fn table_cell(&self, node: &atspi::ObjectRefOwned) -> Result<TableCellProxy<'_>> {
        let name = node
            .name()
            .ok_or_else(|| Error("stale_ref: node gone".into()))?;
        Ok(TableCellProxy::builder(self.connection.connection())
            .destination(name.clone())?
            .path(node.path().clone())?
            .build()
            .await?)
    }

    async fn text_of(
        &self,
        node: &atspi::ObjectRefOwned,
        role: &str,
        include_values: bool,
    ) -> Result<String> {
        if role == "password text" {
            return Ok("[redacted]".into());
        }
        let mut parts = Vec::new();
        if let Ok(proxy) = self.text_proxy(node).await
            && let Ok(count) = proxy.character_count().await
            && count > 0
        {
            let end = count.min(MAX_TEXT as i32);
            if let Ok(text) = proxy.get_text(0, end).await
                && !text.is_empty()
            {
                parts.push(text);
            }
        }
        if include_values
            && matches!(
                role,
                "slider" | "spin button" | "progress bar" | "level bar" | "dial" | "meter"
            )
            && let Ok(proxy) = self.value(node).await
            && let Ok(value) = proxy.current_value().await
        {
            let rounded = (value * 100.0).round() / 100.0;
            parts.push(rounded.to_string());
        }
        Ok(truncate(&parts.join(" | "), MAX_TEXT))
    }

    async fn bounds_of(&self, node: &atspi::ObjectRefOwned) -> Result<[i32; 4]> {
        let proxy = self.component(node).await?;
        let (x, y, width, height) = proxy.get_extents(CoordType::Window).await?;
        if width <= 0 || height <= 0 {
            return Err(Error("no bounds: empty rectangle".into()));
        }
        Ok([x, y, width, height])
    }
}

#[derive(Clone, Debug)]
struct Picked {
    app_ref: atspi::ObjectRefOwned,
    app_name: String,
    app_pid: u32,
    window: atspi::ObjectRefOwned,
    window_name: String,
}

#[derive(Clone, Copy)]
struct Budget {
    rows: usize,
    depth: usize,
    visited: usize,
    visit_limit: usize,
    truncated: bool,
    deadline: Instant,
}

pub fn run(socket: &Path) -> std::result::Result<(), String> {
    let _ = block_on(atspi::connection::set_session_accessibility(true));
    let connection = block_on(AccessibilityConnection::new())
        .map_err(|error| format!("ax_unavailable: {error}"))?;
    let mut bridge = Bridge::new(connection);
    serve(socket, &mut bridge).map_err(|error| error.to_string())
}

fn serve(socket: &Path, bridge: &mut Bridge) -> Result<()> {
    remove_stale(socket);
    let listener = UnixListener::bind(socket)?;
    listener.set_nonblocking(true)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    let inode = fs::metadata(socket)?.ino();
    eprintln!("axbridge ready on {}", socket.display());
    loop {
        if !socket_alive(socket, inode) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(20)));
                let reader = BufReader::new(stream.try_clone()?);
                let mut writer = stream;
                handle_client(reader, &mut writer, bridge);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
    let _ = fs::remove_file(socket);
    Ok(())
}

fn socket_alive(path: &Path, inode: u64) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.ino() == inode)
}

fn handle_client(mut reader: BufReader<UnixStream>, writer: &mut UnixStream, bridge: &mut Bridge) {
    loop {
        let mut line = Vec::new();
        let read = (&mut reader)
            .take((MAX_LINE + 1) as u64)
            .read_until(b'\n', &mut line);
        let read = match read {
            Ok(read) => read,
            Err(_) => break,
        };
        if read == 0 {
            break;
        }
        if line.len() > MAX_LINE {
            let _ = write_response(writer, &json!({"ok": false, "error": "request too large"}));
            break;
        }
        let request: Value = match serde_json::from_slice::<Value>(&line) {
            Ok(value) if value.is_object() => value,
            Ok(_) => {
                let _ = write_response(
                    writer,
                    &json!({"ok": false, "error": "request must be an object"}),
                );
                continue;
            }
            Err(_) => {
                let _ = write_response(writer, &json!({"ok": false, "error": "bad json"}));
                continue;
            }
        };
        let response = block_on(handle_request(bridge, &request))
            .unwrap_or_else(|error| json!({"ok": false, "error": error.to_string()}));
        if write_response(writer, &response).is_err() {
            break;
        }
    }
}

async fn handle_request(bridge: &mut Bridge, request: &Value) -> Result<Value> {
    match request.get("cmd").and_then(Value::as_str) {
        Some("ping") => Ok(json!({"ok": true})),
        Some("windows") => bridge.windows().await,
        Some("snapshot") => bridge.snapshot(request).await,
        Some("bounds") => bridge.bounds(string_field(request, "ref").as_str()).await,
        Some("ref_window") => {
            bridge
                .ref_window(string_field(request, "ref").as_str())
                .await
        }
        Some("action") => bridge.action(request).await,
        Some("wait") => bridge.wait(request).await,
        Some(other) => Err(Error(format!("unknown cmd: {other}"))),
        None => Err(Error("missing cmd".into())),
    }
}

fn write_response(writer: &mut UnixStream, response: &Value) -> std::io::Result<()> {
    let mut bytes =
        serde_json::to_vec(response).map_err(|error| std::io::Error::other(error.to_string()))?;
    bytes.push(b'\n');
    writer.write_all(&bytes)?;
    writer.flush()
}

fn start_events(connection: &AccessibilityConnection) -> Arc<Events> {
    let events = Arc::new(Events::new());
    if std::env::var("UNBOX_AX_EVENTS").as_deref() != Ok("1") {
        return events;
    }
    let sink = events.clone();
    let connection = connection.clone();
    thread::spawn(move || {
        block_on(async move {
            // Register only the events that wake a text or state wait. Broad
            // object registration makes some toolkits emit malformed property
            // dictionaries that can take the application down.
            let _ = connection.register_event::<TextChangedEvent>().await;
            let _ = connection.register_event::<StateChangedEvent>().await;
            let _ = connection.register_event::<AnnouncementEvent>().await;
            let _ = connection.register_event::<FocusEvent>().await;
            let mut stream = Box::pin(connection.event_stream());
            while let Some(item) = stream.next().await {
                if let Ok(event) = item {
                    sink.push(summarize(&event));
                }
            }
        });
    });
    events
}

fn summarize(event: &Event) -> EventRecord {
    let mut record = EventRecord {
        interface: event.interface().to_string(),
        member: event.member().to_string(),
        sender: event.sender().to_string(),
        path: event.path().to_string(),
        text: String::new(),
        state: String::new(),
        enabled: None,
        property: String::new(),
    };
    match event {
        Event::Object(ObjectEvents::TextChanged(inner)) => {
            record.text = inner.text.clone();
        }
        Event::Object(ObjectEvents::Announcement(inner)) => {
            record.text = inner.text.clone();
        }
        Event::Object(ObjectEvents::StateChanged(inner)) => {
            record.state = inner.state.to_static_str().to_string();
            record.enabled = Some(inner.enabled);
        }
        Event::Object(ObjectEvents::PropertyChange(inner)) => {
            record.property = inner.property.clone();
        }
        Event::Window(WindowEvents::Activate(_)) => {
            record.property = "active".into();
        }
        Event::Window(WindowEvents::Deactivate(_)) => {
            record.property = "inactive".into();
        }
        Event::Window(WindowEvents::Create(_)) => {
            record.property = "created".into();
        }
        Event::Window(WindowEvents::Destroy(_)) => {
            record.property = "destroyed".into();
        }
        Event::Window(WindowEvents::Close(_)) => {
            record.property = "closed".into();
        }
        _ => {}
    }
    record
}

fn diff_rows(old: &[Row], new: &[Row]) -> Value {
    fn group(rows: &[Row]) -> HashMap<(usize, String, String), Vec<&Row>> {
        let mut grouped: HashMap<(usize, String, String), Vec<&Row>> = HashMap::new();
        for row in rows {
            grouped
                .entry((row.depth, row.role.clone(), row.name.clone()))
                .or_default()
                .push(row);
        }
        grouped
    }
    let old_map = group(old);
    let new_map = group(new);
    let mut rows = Vec::new();
    for (key, items) in &new_map {
        let olds = old_map.get(key).map(Vec::as_slice).unwrap_or(&[]);
        for (index, row) in items.iter().enumerate() {
            if index >= olds.len() {
                let mut value = serde_json::to_value(row).unwrap_or_default();
                if let Some(object) = value.as_object_mut() {
                    object.insert("op".into(), json!("+"));
                }
                rows.push(value);
                continue;
            }
            let before = olds[index];
            if before.value != row.value
                || before.states != row.states
                || before.actions != row.actions
                || before.interfaces != row.interfaces
                || before.bounds != row.bounds
                || before.cell != row.cell
                || before.grid != row.grid
            {
                let mut value = serde_json::to_value(row).unwrap_or_default();
                if let Some(object) = value.as_object_mut() {
                    object.insert("op".into(), json!("~"));
                    if before.value != row.value {
                        object.insert("old_value".into(), json!(before.value));
                    }
                }
                rows.push(value);
            }
        }
    }
    for (key, items) in &old_map {
        let news = new_map.get(key).map(Vec::as_slice).unwrap_or(&[]);
        for row in items.iter().skip(news.len()) {
            rows.push(json!({
                "op": "-",
                "depth": row.depth,
                "role": row.role,
                "name": row.name,
                "ref": row.reference,
            }));
        }
    }
    Value::Array(rows.into_iter().take(200).collect())
}

fn split_ref(token: &str, reference: &str) -> Option<(String, usize)> {
    let mut parts = reference.split(':');
    let prefix = parts.next()?;
    if prefix != format!("a{token}") {
        return None;
    }
    let snapshot = parts.next()?.to_string();
    let index = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((snapshot, index))
}

fn token() -> String {
    let mut bytes = [0u8; 4];
    let _ = fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn string_field(request: &Value, key: &str) -> String {
    request
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn bounded_usize(request: &Value, key: &str, default: usize, min: usize, max: usize) -> usize {
    request
        .get(key)
        .and_then(Value::as_u64)
        .map_or(default, |value| value as usize)
        .clamp(min, max)
}

fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn remove_stale(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        let _ = fs::remove_dir_all(path);
    } else {
        let _ = fs::remove_file(path);
    }
}
