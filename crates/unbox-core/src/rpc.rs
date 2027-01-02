use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::MountSpec;

pub const ENV_PROMPT_SPEC: &str = "UNBOX_PROMPT_SPEC";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessPromptSpec {
    pub request_id: String,
    pub session_id: String,
    pub reason: String,
    pub net: bool,
    pub mounts: Vec<MountSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_file: Option<PathBuf>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessPromptDecision {
    Allow,
    AllowCow,
    Deny,
    Cancel,
    Timeout,
}

impl AccessPromptDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::AllowCow => "allow_cow",
            Self::Deny => "deny",
            Self::Cancel => "cancel",
            Self::Timeout => "timeout",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessPromptResult {
    pub request_id: String,
    pub decision: AccessPromptDecision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: u64,
    pub pid: Option<u32>,
    pub app_id: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub focused: bool,
    pub maximized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PopupInfo {
    pub parent_window_id: u64,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputPace {
    #[default]
    Compat,
    Fast,
    Slow,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AfterAction {
    #[default]
    None,
    ChangedCrop,
    RegionCrop,
    Full,
    Thumbnail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AssertSpec {
    PixelEquals {
        x: i32,
        y: i32,
        hex: String,
        #[serde(default)]
        tolerance: u8,
        #[serde(default)]
        negate: bool,
    },
    WindowExists {
        window_id: Option<u64>,
        query: Option<String>,
        #[serde(default)]
        negate: bool,
    },
    FileExists {
        name: String,
        #[serde(default)]
        dir: Option<String>,
        #[serde(default)]
        min_bytes: u64,
        #[serde(default)]
        negate: bool,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Png,
    #[default]
    Jpeg,
}

impl ImageFormat {
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowOp {
    List,
    Focus,
    Close,
    Resize,
    Move,
    Maximize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerOp {
    Move,
    Click,
    Drag,
    DragPath,
    Scroll,
    Down,
    Up,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyOp {
    Type,
    Tap,
    Down,
    Up,
    Hotkey,
    ReleaseAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    Time,
    Window,
    WindowGone,
    Stable,
    Change,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MarkSpec {
    Point([i32; 2]),
    Last(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenshotMeta {
    pub width: u32,
    pub height: u32,
    pub origin: [i32; 2],
    pub frame: String,
    pub format: ImageFormat,
    pub bytes: usize,
    pub sha256: String,
    pub unchanged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointer: Option<[i32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_constraint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_lock_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_age_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub samples: Option<Vec<SampleColor>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regions: Option<Vec<RegionCropMeta>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_match: Option<ColorMatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleColor {
    pub x: i32,
    pub y: i32,
    pub hex: String,
    pub rgb: [u8; 3],
}

fn default_color_tol() -> u8 {
    8
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColorQuery {
    pub hex: String,
    #[serde(default = "default_color_tol")]
    pub tolerance: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColorMatch {
    pub hex: String,
    pub tolerance: u8,
    pub found: bool,
    pub count: u64,
    pub pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[u32; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub centroid: Option<[u32; 2]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegionCropMeta {
    pub index: usize,
    pub rect: [i32; 4],
    pub tile_origin: [u32; 2],
    pub width: u32,
    pub height: u32,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardEntry {
    pub mime: String,
    pub data_base64: String,
}

fn default_human_timeout_ms() -> u64 {
    120_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub tool: String,
    pub request: DaemonRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Status,
    Resize {
        width: u32,
        height: u32,
    },
    WindowAction {
        action: WindowOp,
        window_id: Option<u64>,
        query: Option<String>,
        x: Option<i32>,
        y: Option<i32>,
        width: Option<u32>,
        height: Option<u32>,
    },
    Screenshot {
        window_id: Option<u64>,
        window_query: Option<String>,
        region: Option<Rect>,
        #[serde(default)]
        regions: Vec<Rect>,
        format: ImageFormat,
        quality: u8,
        scale: f32,
        grid: u32,
        mark: Option<MarkSpec>,
        save_path: Option<String>,
        #[serde(default)]
        sample: Vec<[i32; 2]>,
        #[serde(default)]
        find_color: Option<ColorQuery>,
        #[serde(default)]
        no_image: bool,
        #[serde(default)]
        if_changed: bool,
        #[serde(default = "default_true")]
        cursor: bool,
    },
    Pointer {
        action: PointerOp,
        x: Option<i32>,
        y: Option<i32>,
        #[serde(default)]
        dx: Option<i32>,
        #[serde(default)]
        dy: Option<i32>,
        #[serde(default)]
        steps: Option<u32>,
        to_x: Option<i32>,
        to_y: Option<i32>,
        #[serde(default)]
        points: Vec<[i32; 2]>,
        window_id: Option<u64>,
        window_query: Option<String>,
        button: u8,
        count: u32,
        #[serde(default)]
        hover_ms: Option<u64>,
        #[serde(default)]
        hold_ms: Option<u64>,
        #[serde(default)]
        duration_ms: Option<u64>,
        scroll_dx: i32,
        scroll_dy: i32,
        modifiers: Vec<String>,
        #[serde(default)]
        pace: InputPace,
        #[serde(default)]
        region: Option<Rect>,
        #[serde(default)]
        check_change: bool,
        #[serde(default)]
        expect_change: bool,
        #[serde(default)]
        min_change_pct: Option<f64>,
        #[serde(default = "default_settle_ms")]
        settle_ms: u64,
        #[serde(default)]
        wait_ms: u64,
        #[serde(default)]
        after: AfterAction,
        #[serde(default = "default_crop_pad")]
        crop_pad: u32,
        #[serde(default)]
        grid: u32,
    },
    Keyboard {
        action: KeyOp,
        text: Option<String>,
        #[serde(default)]
        text_file: Option<String>,
        key: Option<String>,
        combo: Option<String>,
        #[serde(default)]
        x: Option<i32>,
        #[serde(default)]
        y: Option<i32>,
        window_id: Option<u64>,
        window_query: Option<String>,
        delay_ms: u64,
        #[serde(default)]
        hold_ms: Option<u64>,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        focus_click: u32,
        #[serde(default)]
        clear: bool,
        #[serde(default)]
        submit: bool,
        #[serde(default)]
        pace: InputPace,
        #[serde(default)]
        region: Option<Rect>,
        #[serde(default)]
        check_change: bool,
        #[serde(default)]
        expect_change: bool,
        #[serde(default)]
        min_change_pct: Option<f64>,
        #[serde(default = "default_settle_ms")]
        settle_ms: u64,
        #[serde(default)]
        wait_ms: u64,
        #[serde(default)]
        after: AfterAction,
        #[serde(default = "default_crop_pad")]
        crop_pad: u32,
        #[serde(default)]
        grid: u32,
    },
    ClipboardRead {
        #[serde(default)]
        mime: Option<String>,
        #[serde(default)]
        save_name: Option<String>,
        #[serde(default)]
        encoding: Option<String>,
    },
    ClipboardWrite {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        entries: Vec<ClipboardEntry>,
    },
    ClipboardMimes,
    ClipboardClear,
    Exec {
        command: String,
        background: bool,
        timeout_ms: u64,
        cwd: Option<String>,
        wait_window_ms: u64,
        #[serde(default)]
        maximize: bool,
        #[serde(default)]
        after: AfterAction,
        #[serde(default)]
        grid: u32,
    },
    Wait {
        kind: WaitKind,
        window_id: Option<u64>,
        window_query: Option<String>,
        #[serde(default)]
        region: Option<Rect>,
        timeout_ms: u64,
        quiet_ms: u64,
        ms: u64,
        #[serde(default)]
        min_change_pct: Option<f64>,
        #[serde(default)]
        max_change_pct: Option<f64>,
        #[serde(default)]
        since_last_shot: Option<bool>,
        #[serde(default)]
        wait_ms: u64,
        #[serde(default)]
        after: AfterAction,
        #[serde(default = "default_crop_pad")]
        crop_pad: u32,
        #[serde(default)]
        grid: u32,
    },
    Assert(AssertSpec),
    Batch {
        steps: Vec<BatchStep>,
        #[serde(default)]
        step_delay_ms: u64,
        #[serde(default = "default_true_rpc")]
        compact: bool,
        #[serde(default)]
        continue_on_error: bool,
        #[serde(default)]
        after: AfterAction,
        #[serde(default)]
        grid: u32,
    },
    RequestHuman {
        reason: String,
        #[serde(default = "default_human_timeout_ms")]
        timeout_ms: u64,
        #[serde(default)]
        after: AfterAction,
        #[serde(default)]
        grid: u32,
    },
    Subscribe {
        #[serde(default = "default_watch_fps")]
        max_fps: u32,
        #[serde(default)]
        max_width: u32,
        #[serde(default)]
        max_height: u32,
        #[serde(default = "default_watch_quality")]
        quality: u8,
        #[serde(default)]
        shm: bool,
    },
    RequestAccess {
        reason: String,
        #[serde(default)]
        net: bool,
        #[serde(default)]
        mounts: Vec<MountSpec>,
    },
    Shutdown,
}

fn default_watch_fps() -> u32 {
    24
}

fn default_watch_quality() -> u8 {
    80
}

fn default_settle_ms() -> u64 {
    350
}

fn default_crop_pad() -> u32 {
    24
}

fn default_true() -> bool {
    true
}

fn default_true_rpc() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonResponse {
    Ok {
        data: Value,
    },
    Image {
        meta: Box<ScreenshotMeta>,
        data_base64: String,
        mime: String,
    },
    Batch {
        data: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_base64: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
    },
    Err {
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_base64: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
    },
}

/// Real-time agent activity event broadcast by the compositor daemon to
/// subscribed live-preview watchers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AgentEventKind {
    PointerMove {
        x: i32,
        y: i32,
    },
    Click {
        x: i32,
        y: i32,
        button: u8,
        count: u32,
    },
    DragStart {
        x: i32,
        y: i32,
        to_x: i32,
        to_y: i32,
        button: u8,
    },
    DragEnd {
        from: [i32; 2],
        to: [i32; 2],
        button: u8,
    },
    Scroll {
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
    },
    Type {
        summary: String,
        chars: usize,
        method: String,
    },
    Key {
        action: String,
        label: String,
    },
    Hotkey {
        combo: String,
    },
    Exec {
        command: String,
        background: bool,
    },
    Wait {
        kind: String,
        detail: String,
    },
    Screenshot {
        frame: String,
        width: u32,
        height: u32,
    },
    Window {
        action: String,
        detail: String,
    },
    Clipboard {
        action: String,
        bytes: usize,
    },
    Assert {
        kind: String,
        ok: bool,
    },
    BatchStep {
        step: usize,
        total: usize,
        tool: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    ScreenChange {
        changed_box: [u32; 4],
        changed_pct: f64,
    },
    Popup {
        delta: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rect: Option<Rect>,
    },
    Resize {
        width: u32,
        height: u32,
    },
    AccessRequest {
        net: bool,
        mounts: usize,
        decision: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub event: AgentEventKind,
}

/// Live interactive input event forwarded from an authorized `unbox watch`
/// viewer in `[CONTROL]` mode to the sandboxed compositor.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatchInput {
    PointerMove { x: i32, y: i32 },
    PointerRelative { dx: f64, dy: f64 },
    PointerButton { button: u32, pressed: bool },
    PointerScroll { dx: i32, dy: i32 },
    Key { key: String, pressed: bool },
    Combo { combo: String },
    ReleaseAll,
}

/// Human resolution action sent from `unbox watch` for an active `request_human`
/// pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanControlAction {
    Resume,
    Cancel,
}

/// Active human-intervention request state mirrored to `unbox watch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanRequestInfo {
    pub reason: String,
    pub timeout_ms: u64,
    pub elapsed_ms: u64,
}

/// Optional client-to-daemon live control update sent over an active
/// `Subscribe` connection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WatchControl {
    #[serde(default)]
    pub max_fps: Option<u32>,
    #[serde(default)]
    pub max_width: Option<u32>,
    #[serde(default)]
    pub max_height: Option<u32>,
    #[serde(default)]
    pub quality: Option<u8>,
    #[serde(default)]
    pub paused: Option<bool>,
    #[serde(default)]
    pub follow: Option<bool>,
    #[serde(default)]
    pub control_active: Option<bool>,
    #[serde(default)]
    pub input: Option<WatchInput>,
    #[serde(default)]
    pub human_action: Option<HumanControlAction>,
}

/// Newline-delimited stream message pushed from the compositor daemon to
/// subscribed live-preview watchers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WatchMessage {
    Hello {
        session_id: String,
        width: u32,
        height: u32,
        renderer: String,
        windows: usize,
        pointer: [i32; 2],
        frame_gen: u64,
        event_seq: u64,
        #[serde(default)]
        popups: Vec<PopupInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pointer_constraint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        human_request: Option<HumanRequestInfo>,
    },
    PointerConstraint {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        constraint: Option<String>,
    },
    HumanRequest {
        active: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    Event {
        event: AgentEvent,
        pointer: [i32; 2],
        windows: usize,
        #[serde(default)]
        popups: Vec<PopupInfo>,
    },
    Frame {
        frame_gen: u64,
        width: u32,
        height: u32,
        src_width: u32,
        src_height: u32,
        pointer: [i32; 2],
        windows: usize,
        renderer: String,
        #[serde(default)]
        popups: Vec<PopupInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changed_box: Option<[u32; 4]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pointer_constraint: Option<String>,
        format: ImageFormat,
        data_base64: String,
    },
    ShmFrame {
        frame_gen: u64,
        width: u32,
        height: u32,
        src_width: u32,
        src_height: u32,
        pointer: [i32; 2],
        windows: usize,
        renderer: String,
        #[serde(default)]
        popups: Vec<PopupInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changed_box: Option<[u32; 4]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pointer_constraint: Option<String>,
        shm_path: String,
        slot_offset: usize,
        byte_len: usize,
    },
    Shutdown,
}
