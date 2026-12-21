use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    Scroll,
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
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub samples: Option<Vec<SampleColor>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleColor {
    pub x: i32,
    pub y: i32,
    pub hex: String,
    pub rgb: [u8; 3],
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
        format: ImageFormat,
        quality: u8,
        scale: f32,
        grid: u32,
        mark: Option<MarkSpec>,
        save_path: Option<String>,
        #[serde(default)]
        sample: Vec<[i32; 2]>,
        #[serde(default)]
        no_image: bool,
        #[serde(default)]
        if_changed: bool,
    },
    Pointer {
        action: PointerOp,
        x: Option<i32>,
        y: Option<i32>,
        to_x: Option<i32>,
        to_y: Option<i32>,
        window_id: Option<u64>,
        window_query: Option<String>,
        button: u8,
        count: u32,
        #[serde(default = "default_hover_ms")]
        hover_ms: u64,
        hold_ms: u64,
        duration_ms: u64,
        scroll_dx: i32,
        scroll_dy: i32,
        modifiers: Vec<String>,
        #[serde(default)]
        check_change: bool,
        #[serde(default)]
        expect_change: bool,
        #[serde(default = "default_settle_ms")]
        settle_ms: u64,
    },
    Keyboard {
        action: KeyOp,
        text: Option<String>,
        key: Option<String>,
        combo: Option<String>,
        window_id: Option<u64>,
        window_query: Option<String>,
        delay_ms: u64,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        check_change: bool,
        #[serde(default)]
        expect_change: bool,
        #[serde(default = "default_settle_ms")]
        settle_ms: u64,
    },
    ClipboardRead,
    ClipboardWrite {
        text: String,
    },
    Exec {
        command: String,
        background: bool,
        timeout_ms: u64,
        cwd: Option<String>,
        wait_window_ms: u64,
    },
    Wait {
        kind: WaitKind,
        window_id: Option<u64>,
        window_query: Option<String>,
        timeout_ms: u64,
        quiet_ms: u64,
        ms: u64,
    },
    Batch {
        steps: Vec<BatchStep>,
        #[serde(default)]
        step_delay_ms: u64,
        #[serde(default = "default_true_rpc")]
        compact: bool,
    },
    Shutdown,
}

fn default_hover_ms() -> u64 {
    20
}

fn default_settle_ms() -> u64 {
    200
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
        meta: ScreenshotMeta,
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
    },
}
