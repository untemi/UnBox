//! Embedded headless Smithay Wayland compositor state.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::surface::render_elements_from_surface_tree;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::pixman::PixmanRenderer;
use smithay::backend::renderer::utils::{draw_render_elements, on_commit_buffer_handler};
use smithay::backend::renderer::{
    Bind, Color32F, ExportMem, Frame, ImportDma, Offscreen, Renderer,
};
use smithay::desktop::utils::{send_frames_surface_tree, under_from_surface_tree};
use smithay::desktop::{
    PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy, Space,
    Window, WindowSurfaceType, find_popup_root_surface, get_popup_toplevel_coords,
    space::space_render_elements,
};
use smithay::input::keyboard::{
    FilterResult, KeyboardTarget, Keycode, KeysymHandle, ModifiersState, XkbConfig,
};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, Focus as PointerFocus, GestureHoldBeginEvent, GestureHoldEndEvent,
    GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
    GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent, PointerHandle, PointerTarget,
    RelativeMotionEvent,
};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::{EventLoop, LoopHandle, RegistrationToken};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_seat, wl_surface::WlSurface};
use smithay::reexports::wayland_server::{Client, DisplayHandle, Resource};
use smithay::utils::{
    Buffer as BufferCoords, IsAlive, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Scale,
    Serial, Size, Transform,
};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    CompositorClientState, CompositorHandler, CompositorState, RectangleKind, SurfaceAttributes,
    TraversalAction, with_states, with_surface_tree_downward,
};
use smithay::wayland::dmabuf::{
    DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::pointer_constraints::{
    PointerConstraint, PointerConstraintsHandler, PointerConstraintsState, with_pointer_constraint,
};
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
    clear_data_device_selection, request_data_device_client_selection, set_data_device_selection,
};
use smithay::wayland::selection::{SelectionHandler, SelectionSource, SelectionTarget};
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState;
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{Reorder, ResizeEdge, X11Window, XwmId};
use smithay::xwayland::{
    X11Surface, X11Wm, XWayland, XWaylandClientData, XWaylandEvent, XwmHandler,
};
use smithay::{
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_output,
    delegate_pointer_constraints, delegate_relative_pointer, delegate_seat, delegate_shm,
    delegate_viewporter, delegate_virtual_keyboard_manager, delegate_xdg_decoration,
    delegate_xdg_shell, delegate_xwayland_shell,
};
use unbox_core::{
    AgentEventKind, Error, ImageFormat, MarkSpec, PopupInfo, Rect, Resolution, Result, WindowInfo,
};

use crate::watch::WatchHub;

#[derive(Debug, Clone, PartialEq)]
pub enum KeyboardFocusTarget {
    Wayland(WlSurface),
    X11(X11Surface),
}

impl From<WlSurface> for KeyboardFocusTarget {
    fn from(surface: WlSurface) -> Self {
        Self::Wayland(surface)
    }
}

impl From<X11Surface> for KeyboardFocusTarget {
    fn from(surface: X11Surface) -> Self {
        Self::X11(surface)
    }
}

impl IsAlive for KeyboardFocusTarget {
    fn alive(&self) -> bool {
        match self {
            Self::Wayland(s) => s.alive(),
            Self::X11(s) => s.alive(),
        }
    }
}

impl WaylandFocus for KeyboardFocusTarget {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            Self::Wayland(s) => Some(Cow::Borrowed(s)),
            Self::X11(s) => s.wl_surface().map(Cow::Owned),
        }
    }
}

impl KeyboardTarget<UnboxCompositor> for KeyboardFocusTarget {
    fn enter(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        match self {
            Self::Wayland(s) => KeyboardTarget::enter(s, seat, data, keys, serial),
            Self::X11(s) => KeyboardTarget::enter(s, seat, data, keys, serial),
        }
    }

    fn leave(&self, seat: &Seat<UnboxCompositor>, data: &mut UnboxCompositor, serial: Serial) {
        match self {
            Self::Wayland(s) => KeyboardTarget::leave(s, seat, data, serial),
            Self::X11(s) => KeyboardTarget::leave(s, seat, data, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        match self {
            Self::Wayland(s) => KeyboardTarget::key(s, seat, data, key, state, serial, time),
            Self::X11(s) => KeyboardTarget::key(s, seat, data, key, state, serial, time),
        }
    }

    fn modifiers(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        match self {
            Self::Wayland(s) => KeyboardTarget::modifiers(s, seat, data, modifiers, serial),
            Self::X11(s) => KeyboardTarget::modifiers(s, seat, data, modifiers, serial),
        }
    }
}

impl From<PopupKind> for KeyboardFocusTarget {
    fn from(popup: PopupKind) -> Self {
        Self::Wayland(popup.wl_surface().clone())
    }
}

impl PointerTarget<UnboxCompositor> for KeyboardFocusTarget {
    fn enter(&self, seat: &Seat<UnboxCompositor>, data: &mut UnboxCompositor, event: &MotionEvent) {
        match self {
            Self::Wayland(s) => PointerTarget::enter(s, seat, data, event),
            Self::X11(s) => PointerTarget::enter(s, seat, data, event),
        }
    }

    fn motion(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &MotionEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::motion(s, seat, data, event),
            Self::X11(s) => PointerTarget::motion(s, seat, data, event),
        }
    }

    fn relative_motion(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &RelativeMotionEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::relative_motion(s, seat, data, event),
            Self::X11(s) => PointerTarget::relative_motion(s, seat, data, event),
        }
    }

    fn button(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &ButtonEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::button(s, seat, data, event),
            Self::X11(s) => PointerTarget::button(s, seat, data, event),
        }
    }

    fn axis(&self, seat: &Seat<UnboxCompositor>, data: &mut UnboxCompositor, frame: AxisFrame) {
        match self {
            Self::Wayland(s) => PointerTarget::axis(s, seat, data, frame),
            Self::X11(s) => PointerTarget::axis(s, seat, data, frame),
        }
    }

    fn frame(&self, seat: &Seat<UnboxCompositor>, data: &mut UnboxCompositor) {
        match self {
            Self::Wayland(s) => PointerTarget::frame(s, seat, data),
            Self::X11(s) => PointerTarget::frame(s, seat, data),
        }
    }

    fn leave(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        serial: Serial,
        time: u32,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::leave(s, seat, data, serial, time),
            Self::X11(s) => PointerTarget::leave(s, seat, data, serial, time),
        }
    }

    fn gesture_swipe_begin(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &GestureSwipeBeginEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_swipe_begin(s, seat, data, event),
            Self::X11(s) => PointerTarget::gesture_swipe_begin(s, seat, data, event),
        }
    }

    fn gesture_swipe_update(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &GestureSwipeUpdateEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_swipe_update(s, seat, data, event),
            Self::X11(s) => PointerTarget::gesture_swipe_update(s, seat, data, event),
        }
    }

    fn gesture_swipe_end(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &GestureSwipeEndEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_swipe_end(s, seat, data, event),
            Self::X11(s) => PointerTarget::gesture_swipe_end(s, seat, data, event),
        }
    }

    fn gesture_pinch_begin(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &GesturePinchBeginEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_pinch_begin(s, seat, data, event),
            Self::X11(s) => PointerTarget::gesture_pinch_begin(s, seat, data, event),
        }
    }

    fn gesture_pinch_update(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &GesturePinchUpdateEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_pinch_update(s, seat, data, event),
            Self::X11(s) => PointerTarget::gesture_pinch_update(s, seat, data, event),
        }
    }

    fn gesture_pinch_end(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &GesturePinchEndEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_pinch_end(s, seat, data, event),
            Self::X11(s) => PointerTarget::gesture_pinch_end(s, seat, data, event),
        }
    }

    fn gesture_hold_begin(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &GestureHoldBeginEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_hold_begin(s, seat, data, event),
            Self::X11(s) => PointerTarget::gesture_hold_begin(s, seat, data, event),
        }
    }

    fn gesture_hold_end(
        &self,
        seat: &Seat<UnboxCompositor>,
        data: &mut UnboxCompositor,
        event: &GestureHoldEndEvent,
    ) {
        match self {
            Self::Wayland(s) => PointerTarget::gesture_hold_end(s, seat, data, event),
            Self::X11(s) => PointerTarget::gesture_hold_end(s, seat, data, event),
        }
    }
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

pub struct RenderedFrame {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub origin: [i32; 2],
    pub frame: &'static str,
}

pub struct ManagedWindow {
    pub id: u64,
    pub window: Window,
    pub pid: Option<u32>,
    pub maximized: bool,
}

pub enum UnboxRenderer {
    Gles(Box<GlesRenderer>),
    Pixman(PixmanRenderer),
}

impl UnboxRenderer {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Gles(_) => "gles",
            Self::Pixman(_) => "pixman",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShotCacheKey {
    pub frame_gen: u64,
    pub window_id: Option<u64>,
    pub region: Option<Rect>,
    pub format: ImageFormat,
    pub quality: u8,
    pub scale_bits: u32,
    pub grid: u32,
    pub mark: Option<MarkSpec>,
    pub cursor: Option<[i32; 2]>,
    pub has_save_path: bool,
}

#[derive(Debug, Clone)]
pub struct ObservedFrame {
    pub window_id: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Hard memory cap on total stored clipboard payload bytes (10 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 10 * 1024 * 1024;
/// Hard cap on tracked MIME type entries per clipboard selection.
pub const MAX_CLIPBOARD_MIMES: usize = 64;

pub const TEXT_CLIPBOARD_MIMES: &[&str] =
    &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

pub fn is_plain_text_mime(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    lower == "text/plain"
        || lower.starts_with("text/plain;")
        || matches!(mime, "UTF8_STRING" | "STRING" | "TEXT")
}

#[derive(Debug, Clone)]
pub struct ActiveHumanRequest {
    pub reason: String,
    pub started_at: Instant,
    pub timeout_ms: u64,
}

impl ActiveHumanRequest {
    pub fn to_info(&self) -> unbox_core::HumanRequestInfo {
        unbox_core::HumanRequestInfo {
            reason: self.reason.clone(),
            timeout_ms: self.timeout_ms,
            elapsed_ms: self.started_at.elapsed().as_millis() as u64,
        }
    }
}

pub struct UnboxCompositor {
    pub start_time: Instant,
    pub dh: DisplayHandle,
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub shm_state: ShmState,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: Option<DmabufGlobal>,
    pub render_node: Option<PathBuf>,
    pub output_manager_state: OutputManagerState,
    pub viewporter_state: ViewporterState,
    pub relative_pointer_state: RelativePointerManagerState,
    pub pointer_constraints_state: PointerConstraintsState,
    pub virtual_keyboard_state: VirtualKeyboardManagerState,
    pub xwayland_shell_state: XWaylandShellState,
    pub xwayland_loop: Option<EventLoop<'static, Self>>,
    pub xwayland_handle: Option<LoopHandle<'static, Self>>,
    pub xwayland_token: Option<RegistrationToken>,
    pub x11_wm: Option<X11Wm>,
    pub xwayland_display: Option<u32>,
    pub xwayland_ready: bool,
    pub xwayland_failed: bool,
    pub x11_override_redirect: Vec<Window>,
    pub seat_state: SeatState<Self>,
    pub data_device_state: DataDeviceState,
    pub popups: PopupManager,
    pub space: Space<Window>,
    pub output: Output,
    pub seat: Seat<Self>,
    pub renderer: UnboxRenderer,
    pub effective_gpu: bool,

    pub resolution: Resolution,
    pub next_window_id: u64,
    pub windows: Vec<ManagedWindow>,
    pub focused_window_id: Option<u64>,
    pub pointer_pos: Point<f64, Logical>,
    pub last_click_pos: Option<[i32; 2]>,
    pub pressed_evdev: Vec<u32>,
    pub pressed_buttons: Vec<u32>,
    pub clipboard_entries: BTreeMap<String, Vec<u8>>,
    pub client_clipboard_mimes: Vec<String>,
    pub client_owns_clipboard: bool,
    pub x11_owns_clipboard: bool,
    pub active_human_request: Option<ActiveHumanRequest>,
    pub pending_human_action: Option<unbox_core::HumanControlAction>,
    pub last_watch_pointer_constraint: Option<&'static str>,
    pub pointer_lock_hint_sent: bool,
    pub last_frame_hash: Option<String>,
    pub last_shot_key: Option<ShotCacheKey>,
    pub last_shot_bytes: usize,
    pub last_shot_dims: (u32, u32),
    pub last_shot_origin: [i32; 2],
    pub last_observed_frame: Option<ObservedFrame>,
    pub input_since_last_shot: bool,
    pub frame_gen: u64,
    pub last_commit_at: Instant,
    pub last_input_at: Option<Instant>,
    pub last_input_frame_gen: u64,
    pub last_screen_gen: u64,
    pub last_screen_size: (u32, u32),
    pub last_screen_rgba: Vec<u8>,
    pub cached_gles: Option<(u32, u32, GlesTexture)>,
    pub shot_seq: u64,
    pub bg_children: Vec<Child>,
    pub last_access_denial: Option<Instant>,
    pub watch: WatchHub,
}

impl UnboxCompositor {
    pub fn new(dh: DisplayHandle, resolution: Resolution, use_gpu: bool) -> Result<Self> {
        let compositor_state = CompositorState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let mut dmabuf_state = DmabufState::new();
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let relative_pointer_state = RelativePointerManagerState::new::<Self>(&dh);
        let pointer_constraints_state = PointerConstraintsState::new::<Self>(&dh);
        // Restrict zwp_virtual_keyboard_manager_v1 so untrusted sandboxed Wayland
        // clients cannot inject synthetic keystrokes across windows bypassing
        // `pressed_evdev`, `mark_input`, and event auditing.
        let virtual_keyboard_state = VirtualKeyboardManagerState::new::<Self, _>(&dh, |_| false);
        let xwayland_shell_state = XWaylandShellState::new::<Self>(&dh);
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "unbox-seat");
        let data_device_state = DataDeviceState::new::<Self>(&dh);

        seat.add_keyboard(XkbConfig::default(), 200, 25)
            .map_err(|err| Error::Protocol(format!("failed to init XKB keyboard: {err}")))?;
        seat.add_pointer();

        let output = Output::new(
            "UNBOX-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "UnBox".into(),
                model: "Headless".into(),
            },
        );
        let mode = OutputMode {
            size: (resolution.width as i32, resolution.height as i32).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            None,
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let _global = output.create_global::<Self>(&dh);

        let mut space = Space::default();
        space.map_output(&output, (0, 0));

        let (renderer, dmabuf_global, render_node) = if use_gpu {
            match unbox_sys::create_headless_gles_renderer() {
                Ok(gles) => {
                    let formats: Vec<_> = gles.renderer.dmabuf_formats().into_iter().collect();
                    let global = if let Some(dev_id) =
                        gles.render_node.as_deref().and_then(device_rdev)
                        && let Ok(feedback) =
                            DmabufFeedbackBuilder::new(dev_id, formats.iter().copied()).build()
                    {
                        Some(
                            dmabuf_state
                                .create_global_with_default_feedback::<Self>(&dh, &feedback),
                        )
                    } else if !formats.is_empty() {
                        Some(dmabuf_state.create_global::<Self>(&dh, formats))
                    } else {
                        None
                    };
                    (
                        UnboxRenderer::Gles(Box::new(gles.renderer)),
                        global,
                        gles.render_node,
                    )
                }
                Err(err) => {
                    eprintln!("unbox compositor: GLES init failed ({err}), falling back to Pixman");
                    let pix = PixmanRenderer::new().map_err(|e| {
                        Error::Protocol(format!("failed to init PixmanRenderer: {e}"))
                    })?;
                    (UnboxRenderer::Pixman(pix), None, None)
                }
            }
        } else {
            let pix = PixmanRenderer::new()
                .map_err(|err| Error::Protocol(format!("failed to init PixmanRenderer: {err}")))?;
            (UnboxRenderer::Pixman(pix), None, None)
        };

        let effective_gpu = matches!(renderer, UnboxRenderer::Gles(_));
        let center: Point<f64, Logical> = Point::from((
            resolution.width as f64 / 2.0,
            resolution.height as f64 / 2.0,
        ));

        Ok(Self {
            start_time: Instant::now(),
            dh,
            compositor_state,
            xdg_shell_state,
            xdg_decoration_state,
            shm_state,
            dmabuf_state,
            dmabuf_global,
            render_node,
            output_manager_state,
            viewporter_state,
            relative_pointer_state,
            pointer_constraints_state,
            virtual_keyboard_state,
            xwayland_shell_state,
            xwayland_loop: None,
            xwayland_handle: None,
            xwayland_token: None,
            x11_wm: None,
            xwayland_display: None,
            xwayland_ready: false,
            xwayland_failed: false,
            x11_override_redirect: Vec::new(),
            seat_state,
            data_device_state,
            popups: PopupManager::default(),
            space,
            output,
            seat,
            renderer,
            effective_gpu,
            resolution,
            next_window_id: 1,
            windows: Vec::new(),
            focused_window_id: None,
            pointer_pos: center,
            last_click_pos: None,
            pressed_evdev: Vec::new(),
            pressed_buttons: Vec::new(),
            clipboard_entries: BTreeMap::new(),
            client_clipboard_mimes: Vec::new(),
            client_owns_clipboard: false,
            x11_owns_clipboard: false,
            active_human_request: None,
            pending_human_action: None,
            last_watch_pointer_constraint: None,
            pointer_lock_hint_sent: false,
            last_frame_hash: None,
            last_shot_key: None,
            last_shot_bytes: 0,
            last_shot_dims: (0, 0),
            last_shot_origin: [0, 0],
            last_observed_frame: None,
            input_since_last_shot: false,
            frame_gen: 1,
            last_commit_at: Instant::now(),
            last_input_at: None,
            last_input_frame_gen: 0,
            last_screen_gen: 0,
            last_screen_size: (0, 0),
            last_screen_rgba: Vec::new(),
            cached_gles: None,
            shot_seq: 0,
            bg_children: Vec::new(),
            last_access_denial: None,
            watch: WatchHub::default(),
        })
    }

    pub fn start_xwayland(&mut self, work_dir: &Path) -> Result<u32> {
        if let Some(d) = self.xwayland_display {
            return Ok(d);
        }
        let real_xwayland = find_host_binary("Xwayland").ok_or_else(|| {
            Error::Protocol(
                "Xwayland binary not found on host PATH (install xorg-xwayland to use --xwayland)"
                    .into(),
            )
        })?;
        // Disable MIT-SHM on Xwayland so sandboxed X11 clients running inside an
        // isolated CLONE_NEWIPC namespace never hit BadAccess on SysV ShmAttach
        // while keeping SysV IPC isolation 100% intact.
        let wrapper_dir = work_dir.join("xwl-bin");
        std::fs::create_dir_all(&wrapper_dir).map_err(|source| Error::Io {
            path: wrapper_dir.clone(),
            source,
        })?;
        let _ = std::fs::set_permissions(&wrapper_dir, std::fs::Permissions::from_mode(0o700));
        let wrapper_bin = wrapper_dir.join("Xwayland");
        let escaped_bin = real_xwayland.to_string_lossy().replace('\'', "'\\''");
        let wrapper_script = format!("#!/bin/sh\nexec '{escaped_bin}' -extension MIT-SHM \"$@\"\n");
        std::fs::write(&wrapper_bin, wrapper_script).map_err(|source| Error::Io {
            path: wrapper_bin.clone(),
            source,
        })?;
        std::fs::set_permissions(&wrapper_bin, std::fs::Permissions::from_mode(0o700)).map_err(
            |source| Error::Io {
                path: wrapper_bin.clone(),
                source,
            },
        )?;

        let x11_dir = Path::new("/tmp/.X11-unix");
        if !x11_dir.exists() {
            let _ = std::fs::create_dir_all(x11_dir);
            let _ = std::fs::set_permissions(x11_dir, std::fs::Permissions::from_mode(0o1777));
        }
        let event_loop: EventLoop<'static, Self> = EventLoop::try_new().map_err(|err| {
            Error::Protocol(format!("failed to create Xwayland event loop: {err}"))
        })?;
        let handle = event_loop.handle();
        let host_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let wrapper_path_env = format!("{}:{host_path}", wrapper_dir.display());
        let (xwayland, client) = XWayland::spawn(
            &self.dh,
            None,
            [("PATH", wrapper_path_env.as_str())],
            false,
            Stdio::null(),
            Stdio::null(),
            |_| (),
        )
        .map_err(|err| {
            Error::Protocol(format!(
                "failed to start Xwayland (ensure the `Xwayland` binary is installed on host): {err}"
            ))
        })?;
        let display_num = xwayland.display_number();
        let wm_handle = handle.clone();
        let token = handle
            .insert_source(xwayland, move |event, _, state: &mut Self| match event {
                XWaylandEvent::Ready {
                    x11_socket,
                    display_number,
                } => match X11Wm::start_wm(wm_handle.clone(), x11_socket, client.clone()) {
                    Ok(wm) => {
                        state.x11_wm = Some(wm);
                        state.xwayland_display = Some(display_number);
                        state.xwayland_ready = true;
                    }
                    Err(err) => {
                        eprintln!("unbox compositor: X11Wm startup failed: {err}");
                        state.xwayland_failed = true;
                    }
                },
                XWaylandEvent::Error => {
                    eprintln!("unbox compositor: Xwayland exited unexpectedly");
                    state.xwayland_failed = true;
                    state.xwayland_ready = false;
                    // Do not clear `state.x11_wm` here: `X11Wm`'s own calloop
                    // source may still fire in the same dispatch batch and call
                    // `XwmHandler::xwm_state` before `XwmHandler::disconnected`
                    // runs and clears `state.x11_wm`.
                }
            })
            .map_err(|err| Error::Protocol(format!("failed to register Xwayland source: {err}")))?;
        self.xwayland_display = Some(display_num);
        self.xwayland_ready = false;
        self.xwayland_failed = false;
        self.xwayland_token = Some(token);
        self.xwayland_handle = Some(handle);
        self.xwayland_loop = Some(event_loop);
        Ok(display_num)
    }

    pub fn dispatch_xwayland(&mut self) {
        if let Some(mut xloop) = self.xwayland_loop.take() {
            let _ = xloop.dispatch(Some(Duration::ZERO), self);
            self.xwayland_loop = Some(xloop);
        }
    }

    pub fn xwayland_poll_fd(&self) -> Option<BorrowedFd<'_>> {
        self.xwayland_loop.as_ref().map(|l| l.as_fd())
    }

    pub fn xwayland_socket_path(&self) -> Option<PathBuf> {
        self.xwayland_display
            .map(|d| PathBuf::from(format!("/tmp/.X11-unix/X{d}")))
    }

    pub fn shutdown_xwayland(&mut self) {
        if let Some(tok) = self.xwayland_token.take()
            && let Some(ref xloop) = self.xwayland_loop
        {
            xloop.handle().remove(tok);
        }
        self.x11_wm = None;
        self.xwayland_handle = None;
        self.xwayland_loop = None;
        self.xwayland_display = None;
        self.xwayland_ready = false;
        self.x11_override_redirect.clear();
    }

    pub fn now_ms(&self) -> u32 {
        self.start_time.elapsed().as_millis() as u32
    }

    pub fn now_us(&self) -> u64 {
        self.start_time.elapsed().as_micros() as u64
    }

    fn clamp_to_output(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        let max_x = self.resolution.width.saturating_sub(1) as f64;
        let max_y = self.resolution.height.saturating_sub(1) as f64;
        Point::from((pos.x.clamp(0.0, max_x), pos.y.clamp(0.0, max_y)))
    }

    /// Returns `(wl_surface_origin, visible_geometry_rect)` in global logical
    /// coordinates. `wl_surface_origin` accounts for CSD `geometry().loc` so
    /// surface-local pointer constraint regions and cursor hints stay exact.
    fn surface_origin_and_rect(
        &self,
        surface: &WlSurface,
    ) -> Option<(Point<f64, Logical>, Rectangle<f64, Logical>)> {
        for mw in self.windows.iter().rev() {
            let win_loc = self
                .space
                .element_location(&mw.window)
                .unwrap_or((0, 0).into());
            if let Some(toplevel) = mw.window.toplevel() {
                for (popup, offset) in PopupManager::popups_for_surface(toplevel.wl_surface()) {
                    if popup.wl_surface() == surface {
                        let geom = popup.geometry();
                        let surf_origin = win_loc + offset - geom.loc;
                        let vis_origin = win_loc + offset;
                        let vis_size: Size<f64, Logical> =
                            (geom.size.w.max(1) as f64, geom.size.h.max(1) as f64).into();
                        return Some((
                            surf_origin.to_f64(),
                            Rectangle::new(vis_origin.to_f64(), vis_size),
                        ));
                    }
                }
            }
            if mw.window.wl_surface().as_deref() == Some(surface) {
                let bbox = mw.window.geometry();
                let surf_origin = win_loc - bbox.loc;
                let w = if bbox.size.w > 0 {
                    bbox.size.w as f64
                } else {
                    self.resolution.width as f64
                };
                let h = if bbox.size.h > 0 {
                    bbox.size.h as f64
                } else {
                    self.resolution.height as f64
                };
                return Some((
                    surf_origin.to_f64(),
                    Rectangle::new(win_loc.to_f64(), (w, h).into()),
                ));
            }
        }
        self.surface_under(self.pointer_pos)
            .filter(|(s, _)| s == surface)
            .map(|(_, origin)| {
                (
                    origin,
                    Rectangle::new(
                        origin,
                        (self.resolution.width as f64, self.resolution.height as f64).into(),
                    ),
                )
            })
    }

    fn surface_bounds(
        &self,
        surface: &WlSurface,
    ) -> Option<(Point<f64, Logical>, Size<f64, Logical>)> {
        self.surface_origin_and_rect(surface)
            .map(|(origin, rect)| (origin, rect.size))
    }

    pub fn record_observed_frame(
        &mut self,
        window_id: Option<u64>,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) {
        self.last_observed_frame = Some(ObservedFrame {
            window_id,
            width,
            height,
            rgba: rgba.to_vec(),
        });
        self.input_since_last_shot = false;
    }

    pub fn pointer_constraint_kind(&self) -> Option<&'static str> {
        let pointer = self.seat.get_pointer()?;
        let focused = pointer.current_focus()?.wl_surface()?.into_owned();
        with_pointer_constraint(&focused, &pointer, |constraint| {
            let c = constraint?;
            if !c.is_active() {
                return None;
            }
            match &*c {
                PointerConstraint::Locked(_) => Some("locked"),
                PointerConstraint::Confined(_) => Some("confined"),
            }
        })
    }

    /// Return the pointer-lock hint once per transition into `"locked"`.
    /// Resets automatically whenever the pointer is no longer locked.
    pub fn take_pointer_lock_hint(&mut self, constraint: Option<&str>) -> Option<&'static str> {
        const POINTER_LOCK_HINT: &str = "Pointer is locked (cursor overlay hidden). click {dx, dy} moves and clicks in one call (large moves auto-step); use action: \"move\" to aim first, omit coords on click to click in place, and pass grid: 100 to gauge deltas.";
        if constraint == Some("locked") {
            if self.pointer_lock_hint_sent {
                None
            } else {
                self.pointer_lock_hint_sent = true;
                Some(POINTER_LOCK_HINT)
            }
        } else {
            self.pointer_lock_hint_sent = false;
            None
        }
    }

    fn maybe_activate_pointer_constraint(
        &self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
    ) {
        let Some(focused) = pointer
            .current_focus()
            .and_then(|f| f.wl_surface().map(Cow::into_owned))
        else {
            return;
        };
        if &focused != surface {
            return;
        }
        let local = self
            .surface_bounds(surface)
            .map(|(origin, _)| self.pointer_pos - origin)
            .unwrap_or(self.pointer_pos);
        let local_i32: Point<i32, Logical> =
            (local.x.floor() as i32, local.y.floor() as i32).into();
        with_pointer_constraint(surface, pointer, |constraint| {
            let Some(constraint) = constraint else {
                return;
            };
            if constraint.is_active() {
                return;
            }
            let in_region = constraint.region().is_none_or(|r| r.contains(local_i32));
            if in_region {
                constraint.activate();
            }
        });
    }

    fn deactivate_pointer_constraint_if_other(&self, new_surface: Option<&WlSurface>) {
        if let Some(pointer) = self.seat.get_pointer()
            && let Some(focused) = pointer
                .current_focus()
                .and_then(|f| f.wl_surface().map(Cow::into_owned))
            && new_surface != Some(&focused)
        {
            with_pointer_constraint(&focused, &pointer, |constraint| {
                if let Some(c) = constraint
                    && c.is_active()
                {
                    c.deactivate();
                }
            });
        }
    }

    fn clamp_confined_pos(
        &self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        candidate: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        let Some((origin, vis_rect)) = self.surface_origin_and_rect(surface) else {
            return self.clamp_to_output(candidate);
        };
        let clamped_surface = Point::from((
            candidate.x.clamp(
                vis_rect.loc.x,
                vis_rect.loc.x + (vis_rect.size.w - 1.0).max(0.0),
            ),
            candidate.y.clamp(
                vis_rect.loc.y,
                vis_rect.loc.y + (vis_rect.size.h - 1.0).max(0.0),
            ),
        ));
        let region_pos = with_pointer_constraint(surface, pointer, |constraint| {
            let c = constraint?;
            let region = c.region()?;
            if region.rects.is_empty() {
                return None;
            }
            let check = |pt: Point<f64, Logical>| -> bool {
                let local = pt - origin;
                region.contains((local.x.floor() as i32, local.y.floor() as i32))
            };
            if check(clamped_surface) {
                return Some(clamped_surface);
            }
            let mut min_x = i32::MAX;
            let mut min_y = i32::MAX;
            let mut max_x = i32::MIN;
            let mut max_y = i32::MIN;
            for (kind, rect) in &region.rects {
                if matches!(kind, RectangleKind::Add) && rect.size.w > 0 && rect.size.h > 0 {
                    min_x = min_x.min(rect.loc.x);
                    min_y = min_y.min(rect.loc.y);
                    max_x = max_x.max(rect.loc.x + rect.size.w - 1);
                    max_y = max_y.max(rect.loc.y + rect.size.h - 1);
                }
            }
            if min_x <= max_x && min_y <= max_y {
                let boxed = Point::from((
                    candidate
                        .x
                        .clamp(origin.x + min_x as f64, origin.x + max_x as f64),
                    candidate
                        .y
                        .clamp(origin.y + min_y as f64, origin.y + max_y as f64),
                ));
                if check(boxed) {
                    return Some(boxed);
                }
            }
            let slide_x = Point::from((clamped_surface.x, self.pointer_pos.y));
            if check(slide_x) {
                return Some(slide_x);
            }
            let slide_y = Point::from((self.pointer_pos.x, clamped_surface.y));
            if check(slide_y) {
                return Some(slide_y);
            }
            Some(self.pointer_pos)
        });
        self.clamp_to_output(region_pos.unwrap_or(clamped_surface))
    }

    pub fn pointer_xy(&self) -> [i32; 2] {
        [
            self.pointer_pos.x.round() as i32,
            self.pointer_pos.y.round() as i32,
        ]
    }

    pub fn emit_event(&mut self, kind: AgentEventKind) {
        let ts_ms = self.start_time.elapsed().as_millis() as u64;
        let pointer = self.pointer_xy();
        let popups = if self.watch.has_subscribers() {
            self.list_popups()
        } else {
            Vec::new()
        };
        let win_count = self.windows.len();
        self.watch
            .record_event(ts_ms, kind, pointer, win_count, &popups);
    }

    pub fn apply_watch_input(&mut self, input: unbox_core::WatchInput) {
        use unbox_core::WatchInput;
        match input {
            WatchInput::PointerMove { x, y } => {
                if self.pointer_constraint_kind() != Some("locked") {
                    self.pointer_move(x as f64, y as f64);
                }
            }
            WatchInput::PointerRelative { dx, dy } => {
                self.pointer_move_relative(dx, dy);
            }
            WatchInput::PointerButton { button, pressed } => {
                if let Ok(btn_u8) = u8::try_from(button)
                    && let Ok(code) = crate::keys::mouse_button_code(btn_u8)
                {
                    self.pointer_button(code, pressed);
                }
            }
            WatchInput::PointerScroll { dx, dy } => {
                self.pointer_scroll(dx, dy);
            }
            WatchInput::Key { key, pressed } => {
                if let Ok(kp) = crate::keys::lookup_key(&key) {
                    self.send_evdev(kp.evdev, pressed);
                }
            }
            WatchInput::Combo { combo } => {
                if let Ok((mods, kp)) = crate::keys::parse_combo(&combo) {
                    let mut newly_pressed = Vec::new();
                    for m in mods {
                        if !self.pressed_evdev.contains(&m) {
                            self.send_evdev(m, true);
                            newly_pressed.push(m);
                        }
                    }
                    if kp.shift
                        && !self.pressed_evdev.contains(&crate::keys::EVDEV_LEFTSHIFT)
                        && !self.pressed_evdev.contains(&crate::keys::EVDEV_RIGHTSHIFT)
                    {
                        self.send_evdev(crate::keys::EVDEV_LEFTSHIFT, true);
                        newly_pressed.push(crate::keys::EVDEV_LEFTSHIFT);
                    }
                    self.send_evdev(kp.evdev, true);
                    self.send_evdev(kp.evdev, false);
                    for m in newly_pressed.into_iter().rev() {
                        self.send_evdev(m, false);
                    }
                }
            }
            WatchInput::ReleaseAll => {
                self.release_all_keys();
                self.release_all_pointer_buttons();
            }
        }
    }

    pub fn flush_watchers(&mut self) -> bool {
        if !self.watch.has_subscribers() && !self.watch.has_pending_release() {
            return false;
        }
        let polled = self.watch.poll_and_drain();
        let had_input = !polled.inputs.is_empty();
        for input in polled.inputs {
            self.apply_watch_input(input);
        }
        if let Some(action) = polled.human_action {
            self.pending_human_action = Some(action);
        }
        let cur_constraint = self.pointer_constraint_kind();
        if cur_constraint != self.last_watch_pointer_constraint {
            self.last_watch_pointer_constraint = cur_constraint;
            self.watch
                .broadcast_pointer_constraint(cur_constraint.map(str::to_string));
        }
        if !self.watch.any_due_for_frame(self.frame_gen) {
            return had_input;
        }
        if self.render_screen_cached().is_ok() {
            let popups = self.list_popups();
            let win_count = self.windows.len();
            let pointer = self.pointer_xy();
            let renderer = self.renderer.kind_name();
            self.watch.push_frames(
                &self.last_screen_rgba,
                self.resolution.width,
                self.resolution.height,
                self.frame_gen,
                pointer,
                win_count,
                renderer,
                &popups,
                cur_constraint,
            );
        }
        had_input
    }

    pub fn bump_frame_gen(&mut self) {
        self.frame_gen = self.frame_gen.wrapping_add(1);
        if self.frame_gen == 0 {
            self.frame_gen = 1;
        }
    }

    pub fn mark_input(&mut self) {
        self.last_input_at = Some(Instant::now());
        self.last_input_frame_gen = self.frame_gen;
        self.input_since_last_shot = true;
    }

    pub fn frame_age_ms(&self) -> u64 {
        self.last_commit_at.elapsed().as_millis() as u64
    }

    pub fn has_pending_frame_callbacks(&self) -> bool {
        let surface_has_cb = |surface: &WlSurface| -> bool {
            let found = std::cell::Cell::new(false);
            with_surface_tree_downward(
                surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |_, states, _| {
                    if !found.get()
                        && !states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .frame_callbacks
                            .is_empty()
                    {
                        found.set(true);
                    }
                },
                |_, _, _| !found.get(),
            );
            found.get()
        };
        for mw in &self.windows {
            if let Some(surf) = mw.window.wl_surface()
                && surface_has_cb(&surf)
            {
                return true;
            }
            if let Some(toplevel) = mw.window.toplevel() {
                for (popup, _) in PopupManager::popups_for_surface(toplevel.wl_surface()) {
                    if surface_has_cb(popup.wl_surface()) {
                        return true;
                    }
                }
            }
        }
        for ov in &self.x11_override_redirect {
            if let Some(surf) = ov.wl_surface()
                && surface_has_cb(&surf)
            {
                return true;
            }
        }
        false
    }

    pub fn has_screen_changed_since(&mut self, since_gen: u64) -> bool {
        self.prune_dead_windows();
        self.frame_gen != since_gen
    }

    pub fn resize_output(&mut self, resolution: Resolution) {
        self.resolution = resolution;
        let mode = OutputMode {
            size: (resolution.width as i32, resolution.height as i32).into(),
            refresh: 60_000,
        };
        self.output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            None,
            Some((0, 0).into()),
        );
        self.output.set_preferred(mode);

        // Reconfigure maximized windows so they match the resized output.
        let maximized_wins: Vec<Window> = self
            .windows
            .iter()
            .filter(|mw| mw.maximized)
            .map(|mw| {
                if let Some(toplevel) = mw.window.toplevel() {
                    toplevel.with_pending_state(|s| {
                        s.states.set(xdg_toplevel::State::Maximized);
                        s.size = Some((resolution.width as i32, resolution.height as i32).into());
                    });
                    toplevel.send_configure();
                } else if let Some(x11) = mw.window.x11_surface() {
                    let _ = x11.set_maximized(true);
                    let _ = x11.configure(Rectangle::new(
                        (0, 0).into(),
                        (resolution.width as i32, resolution.height as i32).into(),
                    ));
                }
                mw.window.clone()
            })
            .collect();
        for win in maximized_wins {
            self.space.map_element(win, (0, 0), false);
        }

        let center: Point<f64, Logical> = Point::from((
            resolution.width as f64 / 2.0,
            resolution.height as f64 / 2.0,
        ));
        let has_pointer_grab = self.seat.get_pointer().is_some_and(|p| p.is_grabbed());
        if self.pointer_constraint_kind().is_none() && !has_pointer_grab {
            self.pointer_move_inner(center.x, center.y, false);
        } else {
            let clamped = self.clamp_to_output(self.pointer_pos);
            self.pointer_pos = clamped;
            if let Some(pointer) = self.seat.get_pointer() {
                pointer.set_location(clamped);
            }
        }
        self.bump_frame_gen();
    }

    fn clear_focus_when_no_windows(&mut self) {
        self.deactivate_pointer_constraint_if_other(None);
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, None, serial);
        }
        if let Some(pointer) = self.seat.get_pointer() {
            let pos = self.pointer_pos;
            let time = self.now_ms();
            pointer.motion(
                self,
                None,
                &MotionEvent {
                    location: pos,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
        }
    }

    pub fn prune_dead_windows(&mut self) {
        let mut removed = false;
        self.windows.retain(|mw| {
            let alive = mw.window.alive();
            if !alive {
                self.space.unmap_elem(&mw.window);
                removed = true;
            }
            alive
        });
        self.x11_override_redirect.retain(|w| {
            let alive = w.alive();
            if !alive {
                self.space.unmap_elem(w);
                removed = true;
            }
            alive
        });
        if removed {
            self.bump_frame_gen();
            if let Some(fid) = self.focused_window_id
                && !self.windows.iter().any(|w| w.id == fid)
            {
                self.focused_window_id = self.windows.last().map(|w| w.id);
                if let Some(new_id) = self.focused_window_id {
                    let _ = self.focus_window_by_id(new_id);
                } else {
                    self.clear_focus_when_no_windows();
                }
            } else if self.windows.is_empty() {
                self.clear_focus_when_no_windows();
            }
        }
        self.space.refresh();
        self.popups.cleanup();
    }

    pub fn send_frames(&mut self) {
        let elapsed = self.start_time.elapsed();
        for mw in &self.windows {
            mw.window.send_frame(&self.output, elapsed, None, |_, _| {
                Some(self.output.clone())
            });
            if let Some(toplevel) = mw.window.toplevel() {
                for (popup, _) in PopupManager::popups_for_surface(toplevel.wl_surface()) {
                    send_frames_surface_tree(
                        popup.wl_surface(),
                        &self.output,
                        elapsed,
                        None,
                        |_, _| Some(self.output.clone()),
                    );
                }
            }
        }
        for ov in &self.x11_override_redirect {
            ov.send_frame(&self.output, elapsed, None, |_, _| {
                Some(self.output.clone())
            });
        }
    }

    pub fn list_windows(&mut self) -> Vec<WindowInfo> {
        self.prune_dead_windows();
        let mut out = Vec::with_capacity(self.windows.len());
        for mw in &self.windows {
            let loc = self
                .space
                .element_location(&mw.window)
                .unwrap_or((0, 0).into());
            let mut bbox = mw.window.geometry();
            if (bbox.size.w <= 0 || bbox.size.h <= 0)
                && let Some(x11) = mw.window.x11_surface()
            {
                bbox = x11.geometry();
            }
            let (app_id, title) = toplevel_meta(&mw.window);
            let pid = mw
                .pid
                .or_else(|| mw.window.x11_surface().and_then(X11Surface::pid));
            out.push(WindowInfo {
                id: mw.id,
                pid,
                app_id,
                title,
                x: loc.x,
                y: loc.y,
                width: bbox.size.w.max(0) as u32,
                height: bbox.size.h.max(0) as u32,
                focused: self.focused_window_id == Some(mw.id),
                maximized: mw.maximized,
            });
        }
        out
    }

    pub fn list_popups(&mut self) -> Vec<PopupInfo> {
        self.prune_dead_windows();
        let mut out = Vec::new();
        for mw in &self.windows {
            let Some(toplevel) = mw.window.toplevel() else {
                continue;
            };
            let win_loc = self
                .space
                .element_location(&mw.window)
                .unwrap_or((0, 0).into());
            for (popup, offset) in PopupManager::popups_for_surface(toplevel.wl_surface()) {
                let geom = popup.geometry();
                if geom.size.w <= 0 || geom.size.h <= 0 {
                    continue;
                }
                out.push(PopupInfo {
                    parent_window_id: mw.id,
                    x: win_loc.x + offset.x,
                    y: win_loc.y + offset.y,
                    width: geom.size.w as u32,
                    height: geom.size.h as u32,
                });
            }
        }
        let parent_id = self.focused_window_id.unwrap_or(0);
        for ov in &self.x11_override_redirect {
            let Some(x11) = ov.x11_surface() else {
                continue;
            };
            let geom = x11.geometry();
            if geom.size.w <= 0 || geom.size.h <= 0 {
                continue;
            }
            let loc = self.space.element_location(ov).unwrap_or(geom.loc);
            out.push(PopupInfo {
                parent_window_id: parent_id,
                x: loc.x,
                y: loc.y,
                width: geom.size.w as u32,
                height: geom.size.h as u32,
            });
        }
        out
    }

    pub fn resolve_window(&mut self, id: Option<u64>, query: Option<&str>) -> Result<WindowInfo> {
        let list = self.list_windows();
        if let Some(id) = id {
            return list
                .into_iter()
                .find(|w| w.id == id)
                .ok_or_else(|| Error::WindowNotFound(format!("window id {id}")));
        }
        if let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) {
            let needle = q.to_ascii_lowercase();
            let matches: Vec<WindowInfo> = list
                .into_iter()
                .filter(|w| {
                    w.app_id.to_ascii_lowercase().contains(&needle)
                        || w.title.to_ascii_lowercase().contains(&needle)
                })
                .collect();
            return matches
                .iter()
                .find(|w| w.focused)
                .cloned()
                .or_else(|| matches.into_iter().next())
                .ok_or_else(|| Error::WindowNotFound(format!("window matching '{q}'")));
        }
        // Default to the currently focused window (or the topmost open window)
        // when no explicit id or query is provided.
        list.iter()
            .find(|w| w.focused)
            .cloned()
            .or_else(|| list.into_iter().last())
            .ok_or_else(|| Error::WindowNotFound("no open windows".into()))
    }

    pub fn focus_window_by_id(&mut self, id: u64) -> Result<WindowInfo> {
        let (kb_target, wl_surface, raise_x11) = {
            let mw = self
                .windows
                .iter()
                .find(|w| w.id == id)
                .ok_or_else(|| Error::WindowNotFound(format!("window id {id}")))?;
            self.space.raise_element(&mw.window, true);
            if let Some(x11) = mw.window.x11_surface() {
                (
                    Some(KeyboardFocusTarget::X11(x11.clone())),
                    x11.wl_surface(),
                    Some(x11.clone()),
                )
            } else if let Some(toplevel) = mw.window.toplevel() {
                let surf = toplevel.wl_surface().clone();
                (
                    Some(KeyboardFocusTarget::Wayland(surf.clone())),
                    Some(surf),
                    None,
                )
            } else {
                (None, None, None)
            }
        };

        if let (Some(x11), Some(wm)) = (raise_x11.as_ref(), self.x11_wm.as_mut()) {
            let _ = wm.raise_window(x11);
        }

        for mw in &self.windows {
            if let Some(toplevel) = mw.window.toplevel() {
                toplevel.with_pending_state(|s| {
                    if mw.id == id {
                        s.states.set(xdg_toplevel::State::Activated);
                    } else {
                        s.states.unset(xdg_toplevel::State::Activated);
                    }
                });
                toplevel.send_pending_configure();
            } else if let Some(x11) = mw.window.x11_surface() {
                let _ = x11.set_activated(mw.id == id);
            }
        }
        self.focused_window_id = Some(id);
        self.bump_frame_gen();
        self.deactivate_pointer_constraint_if_other(wl_surface.as_ref());
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, kb_target, serial);
        }
        // Deliver wl_pointer.enter at the current pointer position when no
        // popup grab is active so newly opened/focused windows know which
        // region is hovered even before the first explicit pointer move.
        let has_pointer_grab = self.seat.get_pointer().is_some_and(|p| p.is_grabbed());
        if !has_pointer_grab {
            let pos = self.pointer_pos;
            self.pointer_move_inner(pos.x, pos.y, false);
        }
        self.resolve_window(Some(id), None)
    }

    pub fn close_window_by_id(&mut self, id: u64) -> Result<()> {
        let mw = self
            .windows
            .iter()
            .find(|w| w.id == id)
            .ok_or_else(|| Error::WindowNotFound(format!("window id {id}")))?;
        if let Some(toplevel) = mw.window.toplevel() {
            toplevel.send_close();
        } else if let Some(x11) = mw.window.x11_surface() {
            let _ = x11.close();
        }
        Ok(())
    }

    pub fn resize_window_by_id(&mut self, id: u64, width: u32, height: u32) -> Result<WindowInfo> {
        let loc = self
            .windows
            .iter()
            .find(|w| w.id == id)
            .and_then(|w| self.space.element_location(&w.window))
            .unwrap_or((0, 0).into());
        let mw = self
            .windows
            .iter_mut()
            .find(|w| w.id == id)
            .ok_or_else(|| Error::WindowNotFound(format!("window id {id}")))?;
        mw.maximized = false;
        if let Some(toplevel) = mw.window.toplevel() {
            toplevel.with_pending_state(|s| {
                s.states.unset(xdg_toplevel::State::Maximized);
                s.size = Some((width as i32, height as i32).into());
            });
            toplevel.send_configure();
        } else if let Some(x11) = mw.window.x11_surface() {
            let _ = x11.set_maximized(false);
            let _ = x11.configure(Rectangle::new(loc, (width as i32, height as i32).into()));
        }
        self.bump_frame_gen();
        self.resolve_window(Some(id), None)
    }

    pub fn move_window_by_id(&mut self, id: u64, x: i32, y: i32) -> Result<WindowInfo> {
        let win = self
            .windows
            .iter()
            .find(|w| w.id == id)
            .map(|w| w.window.clone())
            .ok_or_else(|| Error::WindowNotFound(format!("window id {id}")))?;
        if let Some(x11) = win.x11_surface() {
            let size = x11.geometry().size;
            let _ = x11.configure(Rectangle::new((x, y).into(), size));
        }
        self.space.map_element(win, (x, y), false);
        self.bump_frame_gen();
        self.resolve_window(Some(id), None)
    }

    pub fn maximize_window_by_id(&mut self, id: u64) -> Result<WindowInfo> {
        let res = self.resolution;
        let win = {
            let mw = self
                .windows
                .iter_mut()
                .find(|w| w.id == id)
                .ok_or_else(|| Error::WindowNotFound(format!("window id {id}")))?;
            mw.maximized = true;
            if let Some(toplevel) = mw.window.toplevel() {
                toplevel.with_pending_state(|s| {
                    s.states.set(xdg_toplevel::State::Maximized);
                    s.size = Some((res.width as i32, res.height as i32).into());
                });
                toplevel.send_configure();
            } else if let Some(x11) = mw.window.x11_surface() {
                let _ = x11.set_maximized(true);
                let _ = x11.configure(Rectangle::new(
                    (0, 0).into(),
                    (res.width as i32, res.height as i32).into(),
                ));
            }
            mw.window.clone()
        };
        self.space.map_element(win, (0, 0), true);
        self.bump_frame_gen();
        self.focus_window_by_id(id)
    }

    /// Render the full virtual output into the cached RGBA8 buffer, skipping
    /// rendering and GPU readback completely when no surface commit or layout
    /// change has occurred since the last render.
    pub fn render_screen_cached(&mut self) -> Result<&[u8]> {
        self.prune_dead_windows();
        let w = self.resolution.width;
        let h = self.resolution.height;
        let expected_len = w as usize * h as usize * 4;

        if self.last_screen_gen == self.frame_gen
            && self.last_screen_size == (w, h)
            && self.last_screen_rgba.len() == expected_len
        {
            return Ok(&self.last_screen_rgba);
        }

        let format = smithay::backend::allocator::Fourcc::Abgr8888;
        let bg = Color32F::new(0.08, 0.09, 0.11, 1.0);
        let buf_size: Size<i32, BufferCoords> = (w as i32, h as i32).into();
        let phys_size: Size<i32, Physical> = (w as i32, h as i32).into();
        let damage = [Rectangle::from_size(phys_size)];

        match &mut self.renderer {
            UnboxRenderer::Gles(gles) => {
                let mut buffer: GlesTexture = match self.cached_gles.take() {
                    Some((cw, ch, tex)) if cw == w && ch == h => tex,
                    _ => gles
                        .create_buffer(format, buf_size)
                        .map_err(|err| Error::Protocol(format!("create_buffer failed: {err}")))?,
                };
                let space = &self.space;
                let output = &self.output;
                let rgba_out = &mut self.last_screen_rgba;
                let render_res = (|| -> Result<()> {
                    let elements = space_render_elements(gles.as_mut(), [space], output, 1.0)
                        .map_err(|err| {
                            Error::Protocol(format!("space_render_elements failed: {err}"))
                        })?;
                    let mut target = gles.bind(&mut buffer).map_err(|err| {
                        Error::Protocol(format!("bind framebuffer failed: {err}"))
                    })?;
                    {
                        let mut frame = gles
                            .render(&mut target, phys_size, Transform::Normal)
                            .map_err(|err| {
                                Error::Protocol(format!("render begin failed: {err}"))
                            })?;
                        frame
                            .clear(bg, &damage)
                            .map_err(|err| Error::Protocol(format!("frame clear failed: {err}")))?;
                        draw_render_elements(&mut frame, Scale::from(1.0), &elements, &damage)
                            .map_err(|err| {
                                Error::Protocol(format!("draw elements failed: {err}"))
                            })?;
                        let _ = frame.finish().map_err(|err| {
                            Error::Protocol(format!("frame finish failed: {err}"))
                        })?;
                    }
                    let mapping = gles
                        .copy_framebuffer(&target, Rectangle::from_size(buf_size), format)
                        .map_err(|err| {
                            Error::Protocol(format!("copy_framebuffer failed: {err}"))
                        })?;
                    let mapped = gles
                        .map_texture(&mapping)
                        .map_err(|err| Error::Protocol(format!("map_texture failed: {err}")))?;
                    rgba_out.clear();
                    rgba_out.extend_from_slice(mapped);
                    Ok(())
                })();
                self.cached_gles = Some((w, h, buffer));
                render_res?;
            }
            UnboxRenderer::Pixman(pix) => {
                let mut buffer = pix
                    .create_buffer(format, buf_size)
                    .map_err(|err| Error::Protocol(format!("create_buffer failed: {err}")))?;
                let elements = space_render_elements(pix, [&self.space], &self.output, 1.0)
                    .map_err(|err| {
                        Error::Protocol(format!("space_render_elements failed: {err}"))
                    })?;
                let mut target = pix
                    .bind(&mut buffer)
                    .map_err(|err| Error::Protocol(format!("bind framebuffer failed: {err}")))?;
                {
                    let mut frame = pix
                        .render(&mut target, phys_size, Transform::Normal)
                        .map_err(|err| Error::Protocol(format!("render begin failed: {err}")))?;
                    frame
                        .clear(bg, &damage)
                        .map_err(|err| Error::Protocol(format!("frame clear failed: {err}")))?;
                    draw_render_elements(&mut frame, Scale::from(1.0), &elements, &damage)
                        .map_err(|err| Error::Protocol(format!("draw elements failed: {err}")))?;
                    let _ = frame
                        .finish()
                        .map_err(|err| Error::Protocol(format!("frame finish failed: {err}")))?;
                }
                let mapping = pix
                    .copy_framebuffer(&target, Rectangle::from_size(buf_size), format)
                    .map_err(|err| Error::Protocol(format!("copy_framebuffer failed: {err}")))?;
                let mapped = pix
                    .map_texture(&mapping)
                    .map_err(|err| Error::Protocol(format!("map_texture failed: {err}")))?;
                self.last_screen_rgba.clear();
                self.last_screen_rgba.extend_from_slice(mapped);
            }
        }

        self.last_screen_gen = self.frame_gen;
        self.last_screen_size = (w, h);
        Ok(&self.last_screen_rgba)
    }

    /// Render either the full virtual output or a single window directly into
    /// an RGBA8 pixel buffer using the active Smithay renderer (hardware GLES
    /// or software Pixman).
    pub fn render_rgba(&mut self, window_id: Option<u64>) -> Result<RenderedFrame> {
        if window_id.is_none() {
            let w = self.resolution.width;
            let h = self.resolution.height;
            let bytes = self.render_screen_cached()?.to_vec();
            return Ok(RenderedFrame {
                rgba: bytes,
                width: w,
                height: h,
                origin: [0, 0],
                frame: "screen",
            });
        }
        self.prune_dead_windows();
        let format = smithay::backend::allocator::Fourcc::Abgr8888;
        let bg = Color32F::new(0.08, 0.09, 0.11, 1.0);

        if let Some(id) = window_id {
            let info = self.resolve_window(Some(id), None)?;
            let w = info.width.max(1);
            let h = info.height.max(1);
            let (surface, win_geom_loc, toplevel_surface) = self
                .windows
                .iter()
                .find(|m| m.id == id)
                .and_then(|m| {
                    let surf = m.window.wl_surface().map(Cow::into_owned)?;
                    let geom_loc = m.window.geometry().loc;
                    let tl_surf = m.window.toplevel().map(|t| t.wl_surface().clone());
                    Some((surf, geom_loc, tl_surf))
                })
                .ok_or_else(|| Error::WindowNotFound(format!("window id {id}")))?;
            let render_origin = (-win_geom_loc.x, -win_geom_loc.y);
            let popup_trees: Vec<(WlSurface, (i32, i32))> = toplevel_surface
                .as_ref()
                .map(|tl| {
                    let mut list: Vec<_> = PopupManager::popups_for_surface(tl)
                        .map(|(popup, offset)| {
                            let pg = popup.geometry();
                            (
                                popup.wl_surface().clone(),
                                (offset.x - pg.loc.x, offset.y - pg.loc.y),
                            )
                        })
                        .collect();
                    // Front-to-back order: topmost popups first before toplevel.
                    list.reverse();
                    list
                })
                .unwrap_or_default();

            let buf_size: Size<i32, BufferCoords> = (w as i32, h as i32).into();
            let phys_size: Size<i32, Physical> = (w as i32, h as i32).into();
            let damage = [Rectangle::from_size(phys_size)];

            let bytes = match &mut self.renderer {
                UnboxRenderer::Gles(gles) => {
                    let mut buffer: GlesTexture = gles
                        .create_buffer(format, buf_size)
                        .map_err(|err| Error::Protocol(format!("create_buffer failed: {err}")))?;
                    let mut elements: Vec<
                        smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement<
                            GlesRenderer,
                        >,
                    > = Vec::new();
                    for (psurf, ploc) in &popup_trees {
                        elements.extend(render_elements_from_surface_tree(
                            gles.as_mut(),
                            psurf,
                            *ploc,
                            Scale::from(1.0),
                            1.0,
                            Kind::Unspecified,
                        ));
                    }
                    elements.extend(render_elements_from_surface_tree(
                        gles.as_mut(),
                        &surface,
                        render_origin,
                        Scale::from(1.0),
                        1.0,
                        Kind::Unspecified,
                    ));
                    let mut target = gles.bind(&mut buffer).map_err(|err| {
                        Error::Protocol(format!("bind framebuffer failed: {err}"))
                    })?;
                    {
                        let mut frame = gles
                            .render(&mut target, phys_size, Transform::Normal)
                            .map_err(|err| {
                                Error::Protocol(format!("render begin failed: {err}"))
                            })?;
                        frame
                            .clear(bg, &damage)
                            .map_err(|err| Error::Protocol(format!("frame clear failed: {err}")))?;
                        draw_render_elements(&mut frame, Scale::from(1.0), &elements, &damage)
                            .map_err(|err| {
                                Error::Protocol(format!("draw elements failed: {err}"))
                            })?;
                        let _ = frame.finish().map_err(|err| {
                            Error::Protocol(format!("frame finish failed: {err}"))
                        })?;
                    }
                    let mapping = gles
                        .copy_framebuffer(&target, Rectangle::from_size(buf_size), format)
                        .map_err(|err| {
                            Error::Protocol(format!("copy_framebuffer failed: {err}"))
                        })?;
                    gles.map_texture(&mapping)
                        .map_err(|err| Error::Protocol(format!("map_texture failed: {err}")))?
                        .to_vec()
                }
                UnboxRenderer::Pixman(pix) => {
                    let mut buffer = pix
                        .create_buffer(format, buf_size)
                        .map_err(|err| Error::Protocol(format!("create_buffer failed: {err}")))?;
                    let mut elements: Vec<
                        smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement<
                            PixmanRenderer,
                        >,
                    > = Vec::new();
                    for (psurf, ploc) in &popup_trees {
                        elements.extend(render_elements_from_surface_tree(
                            pix,
                            psurf,
                            *ploc,
                            Scale::from(1.0),
                            1.0,
                            Kind::Unspecified,
                        ));
                    }
                    elements.extend(render_elements_from_surface_tree(
                        pix,
                        &surface,
                        render_origin,
                        Scale::from(1.0),
                        1.0,
                        Kind::Unspecified,
                    ));
                    let mut target = pix.bind(&mut buffer).map_err(|err| {
                        Error::Protocol(format!("bind framebuffer failed: {err}"))
                    })?;
                    {
                        let mut frame = pix
                            .render(&mut target, phys_size, Transform::Normal)
                            .map_err(|err| {
                                Error::Protocol(format!("render begin failed: {err}"))
                            })?;
                        frame
                            .clear(bg, &damage)
                            .map_err(|err| Error::Protocol(format!("frame clear failed: {err}")))?;
                        draw_render_elements(&mut frame, Scale::from(1.0), &elements, &damage)
                            .map_err(|err| {
                                Error::Protocol(format!("draw elements failed: {err}"))
                            })?;
                        let _ = frame.finish().map_err(|err| {
                            Error::Protocol(format!("frame finish failed: {err}"))
                        })?;
                    }
                    let mapping = pix
                        .copy_framebuffer(&target, Rectangle::from_size(buf_size), format)
                        .map_err(|err| {
                            Error::Protocol(format!("copy_framebuffer failed: {err}"))
                        })?;
                    pix.map_texture(&mapping)
                        .map_err(|err| Error::Protocol(format!("map_texture failed: {err}")))?
                        .to_vec()
                }
            };

            return Ok(RenderedFrame {
                rgba: bytes,
                width: w,
                height: h,
                origin: [info.x, info.y],
                frame: "window",
            });
        }
        unreachable!("window_id.is_none() handled above via render_screen_cached");
    }

    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        // Check live popups topmost-first so popups overhanging parent window
        // bounds still receive accurate pointer enter, motion, and button events.
        for mw in self.windows.iter().rev() {
            let Some(toplevel) = mw.window.toplevel() else {
                continue;
            };
            let win_loc = self
                .space
                .element_location(&mw.window)
                .unwrap_or((0, 0).into());
            let popups: Vec<_> = PopupManager::popups_for_surface(toplevel.wl_surface()).collect();
            for (popup, offset) in popups.into_iter().rev() {
                let popup_loc = win_loc + offset - popup.geometry().loc;
                if let Some((surf, surf_loc)) = under_from_surface_tree(
                    popup.wl_surface(),
                    pos - popup_loc.to_f64(),
                    (0, 0),
                    WindowSurfaceType::ALL,
                ) {
                    return Some((surf, (surf_loc + popup_loc).to_f64()));
                }
            }
        }
        self.space.element_under(pos).and_then(|(window, loc)| {
            window
                .surface_under(pos - loc.to_f64(), WindowSurfaceType::ALL)
                .map(|(surface, surf_loc)| (surface, (surf_loc + loc).to_f64()))
        })
    }

    pub fn pointer_move(&mut self, x: f64, y: f64) {
        self.pointer_move_inner(x, y, true);
    }

    fn pointer_move_inner(&mut self, x: f64, y: f64, record_input: bool) {
        if record_input {
            self.mark_input();
        }
        let old_pos = self.pointer_pos;
        let raw_target = Point::from((x, y));
        let delta = Point::from((raw_target.x - old_pos.x, raw_target.y - old_pos.y));
        let target = self.clamp_to_output(raw_target);
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.now_ms();
        let utime = self.now_us();

        if let Some(pointer) = self.seat.get_pointer() {
            if let Some(focused_target) = pointer.current_focus()
                && let Some(focused) = focused_target.wl_surface().map(Cow::into_owned)
            {
                let active_constraint = with_pointer_constraint(&focused, &pointer, |c| {
                    let c = c?;
                    if !c.is_active() {
                        return None;
                    }
                    Some(matches!(&*c, PointerConstraint::Locked(_)))
                });
                if let Some(is_locked) = active_constraint {
                    if is_locked {
                        if delta.x != 0.0 || delta.y != 0.0 {
                            let under = self
                                .surface_bounds(&focused)
                                .map(|(o, _)| (focused_target.clone(), o))
                                .or_else(|| {
                                    self.surface_under(self.pointer_pos)
                                        .map(|(s, o)| (KeyboardFocusTarget::Wayland(s), o))
                                });
                            pointer.relative_motion(
                                self,
                                under,
                                &RelativeMotionEvent {
                                    delta,
                                    delta_unaccel: delta,
                                    utime,
                                },
                            );
                            pointer.frame(self);
                        }
                        return;
                    }
                    let confined_pos = self.clamp_confined_pos(&focused, &pointer, raw_target);
                    self.pointer_pos = confined_pos;
                    let origin = self
                        .surface_bounds(&focused)
                        .map(|(o, _)| o)
                        .unwrap_or_else(|| Point::from((0.0, 0.0)));
                    let under = Some((focused_target.clone(), origin));
                    pointer.motion(
                        self,
                        under.clone(),
                        &MotionEvent {
                            location: confined_pos,
                            serial,
                            time,
                        },
                    );
                    if delta.x != 0.0 || delta.y != 0.0 {
                        pointer.relative_motion(
                            self,
                            under,
                            &RelativeMotionEvent {
                                delta,
                                delta_unaccel: delta,
                                utime,
                            },
                        );
                    }
                    pointer.frame(self);
                    self.emit_event(AgentEventKind::PointerMove {
                        x: confined_pos.x.round() as i32,
                        y: confined_pos.y.round() as i32,
                    });
                    return;
                }
            }

            self.pointer_pos = target;
            let under_wl = self.surface_under(target);
            let under = under_wl
                .as_ref()
                .map(|(s, o)| (KeyboardFocusTarget::Wayland(s.clone()), *o));
            pointer.motion(
                self,
                under.clone(),
                &MotionEvent {
                    location: target,
                    serial,
                    time,
                },
            );
            if delta.x != 0.0 || delta.y != 0.0 {
                pointer.relative_motion(
                    self,
                    under,
                    &RelativeMotionEvent {
                        delta,
                        delta_unaccel: delta,
                        utime,
                    },
                );
            }
            pointer.frame(self);
            if let Some((ref surf, _)) = under_wl {
                self.maybe_activate_pointer_constraint(surf, &pointer);
            }
        } else {
            self.pointer_pos = target;
        }
        self.emit_event(AgentEventKind::PointerMove {
            x: self.pointer_pos.x.round() as i32,
            y: self.pointer_pos.y.round() as i32,
        });
    }

    pub fn pointer_move_relative(&mut self, dx: f64, dy: f64) {
        self.mark_input();
        let delta = Point::from((dx, dy));
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.now_ms();
        let utime = self.now_us();

        let Some(pointer) = self.seat.get_pointer() else {
            self.pointer_pos = self.clamp_to_output(self.pointer_pos + delta);
            self.emit_event(AgentEventKind::PointerMove {
                x: self.pointer_pos.x.round() as i32,
                y: self.pointer_pos.y.round() as i32,
            });
            return;
        };

        if pointer.current_focus().is_none() {
            let cur = self.pointer_pos;
            let under_wl = self.surface_under(cur);
            if let Some((ref surf, origin)) = under_wl {
                pointer.motion(
                    self,
                    Some((KeyboardFocusTarget::Wayland(surf.clone()), origin)),
                    &MotionEvent {
                        location: cur,
                        serial,
                        time,
                    },
                );
                pointer.frame(self);
                self.maybe_activate_pointer_constraint(surf, &pointer);
            }
        }

        if let Some(focused_target) = pointer.current_focus()
            && let Some(focused) = focused_target.wl_surface().map(Cow::into_owned)
        {
            self.maybe_activate_pointer_constraint(&focused, &pointer);
            let active_constraint = with_pointer_constraint(&focused, &pointer, |c| {
                let c = c?;
                if !c.is_active() {
                    return None;
                }
                Some(matches!(&*c, PointerConstraint::Locked(_)))
            });

            if let Some(is_locked) = active_constraint {
                if is_locked {
                    let under = self
                        .surface_bounds(&focused)
                        .map(|(o, _)| (focused_target.clone(), o))
                        .or_else(|| {
                            self.surface_under(self.pointer_pos)
                                .map(|(s, o)| (KeyboardFocusTarget::Wayland(s), o))
                        });
                    pointer.relative_motion(
                        self,
                        under,
                        &RelativeMotionEvent {
                            delta,
                            delta_unaccel: delta,
                            utime,
                        },
                    );
                    pointer.frame(self);
                    return;
                }
                let candidate = self.pointer_pos + delta;
                let confined_pos = self.clamp_confined_pos(&focused, &pointer, candidate);
                self.pointer_pos = confined_pos;
                let origin = self
                    .surface_bounds(&focused)
                    .map(|(o, _)| o)
                    .unwrap_or_else(|| Point::from((0.0, 0.0)));
                let under = Some((focused_target.clone(), origin));
                pointer.motion(
                    self,
                    under.clone(),
                    &MotionEvent {
                        location: confined_pos,
                        serial,
                        time,
                    },
                );
                pointer.relative_motion(
                    self,
                    under,
                    &RelativeMotionEvent {
                        delta,
                        delta_unaccel: delta,
                        utime,
                    },
                );
                pointer.frame(self);
                self.emit_event(AgentEventKind::PointerMove {
                    x: confined_pos.x.round() as i32,
                    y: confined_pos.y.round() as i32,
                });
                return;
            }
        }

        let next = self.clamp_to_output(self.pointer_pos + delta);
        self.pointer_pos = next;
        let under_wl = self.surface_under(next);
        let under = under_wl
            .as_ref()
            .map(|(s, o)| (KeyboardFocusTarget::Wayland(s.clone()), *o));
        pointer.motion(
            self,
            under.clone(),
            &MotionEvent {
                location: next,
                serial,
                time,
            },
        );
        pointer.relative_motion(
            self,
            under,
            &RelativeMotionEvent {
                delta,
                delta_unaccel: delta,
                utime,
            },
        );
        pointer.frame(self);
        if let Some((ref surf, _)) = under_wl {
            self.maybe_activate_pointer_constraint(surf, &pointer);
        }
        self.emit_event(AgentEventKind::PointerMove {
            x: next.x.round() as i32,
            y: next.y.round() as i32,
        });
    }

    fn popup_owner_window_id_under(&self, pos: Point<f64, Logical>) -> Option<u64> {
        for mw in self.windows.iter().rev() {
            let Some(toplevel) = mw.window.toplevel() else {
                continue;
            };
            let win_loc = self
                .space
                .element_location(&mw.window)
                .unwrap_or((0, 0).into());
            let popups: Vec<_> = PopupManager::popups_for_surface(toplevel.wl_surface()).collect();
            for (popup, offset) in popups.into_iter().rev() {
                let popup_loc = win_loc + offset - popup.geometry().loc;
                if under_from_surface_tree(
                    popup.wl_surface(),
                    pos - popup_loc.to_f64(),
                    (0, 0),
                    WindowSurfaceType::ALL,
                )
                .is_some()
                {
                    return Some(mw.id);
                }
            }
        }
        None
    }

    pub fn pointer_button(&mut self, button_code: u32, pressed: bool) {
        self.mark_input();
        let has_pointer_grab = self.seat.get_pointer().is_some_and(|p| p.is_grabbed());
        if pressed && !has_pointer_grab && self.pointer_constraint_kind().is_none() {
            // Focus window under pointer on press only if not already focused,
            // no popup grab is active, and no pointer constraint is active.
            // Resolve overhanging popups to their parent window first so clicks
            // on non-grabbing popups never raise an underlying window.
            let win_id = self
                .popup_owner_window_id_under(self.pointer_pos)
                .or_else(|| {
                    self.space
                        .element_under(self.pointer_pos)
                        .and_then(|(window, _)| {
                            self.windows
                                .iter()
                                .find(|mw| &mw.window == window)
                                .map(|mw| mw.id)
                        })
                });
            if let Some(id) = win_id
                && self.focused_window_id != Some(id)
            {
                let _ = self.focus_window_by_id(id);
            }
        }
        if pressed {
            if !self.pressed_buttons.contains(&button_code) {
                self.pressed_buttons.push(button_code);
            }
        } else {
            self.pressed_buttons.retain(|&b| b != button_code);
        }
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.now_ms();
        let state = if pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.button(
                self,
                &ButtonEvent {
                    button: button_code,
                    state,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
            if pressed
                && let Some(focused) = pointer
                    .current_focus()
                    .and_then(|f| f.wl_surface().map(Cow::into_owned))
            {
                self.maybe_activate_pointer_constraint(&focused, &pointer);
            }
        }
    }

    pub fn pointer_scroll(&mut self, dx: i32, dy: i32) {
        self.mark_input();
        let time = self.now_ms();
        let mut frame = AxisFrame::new(time).source(AxisSource::Wheel);
        if dy != 0 {
            frame = frame
                .value(Axis::Vertical, (dy * 15) as f64)
                .v120(Axis::Vertical, dy * 120);
        }
        if dx != 0 {
            frame = frame
                .value(Axis::Horizontal, (dx * 15) as f64)
                .v120(Axis::Horizontal, dx * 120);
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.axis(self, frame);
            pointer.frame(self);
        }
    }

    pub fn send_evdev(&mut self, evdev: u32, pressed: bool) {
        self.mark_input();
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.now_ms();
        let key_state = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        if pressed {
            if !self.pressed_evdev.contains(&evdev) {
                self.pressed_evdev.push(evdev);
            }
        } else {
            self.pressed_evdev.retain(|&k| k != evdev);
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.input::<(), _>(
                self,
                Keycode::new(evdev + 8),
                key_state,
                serial,
                time,
                |_, _, _| FilterResult::Forward,
            );
        }
    }

    pub fn release_all_keys(&mut self) -> usize {
        let held = std::mem::take(&mut self.pressed_evdev);
        let count = held.len();
        for evdev in held {
            self.send_evdev(evdev, false);
        }
        count
    }

    pub fn release_all_pointer_buttons(&mut self) -> usize {
        let held = std::mem::take(&mut self.pressed_buttons);
        let count = held.len();
        for button_code in held {
            self.pointer_button(button_code, false);
        }
        count
    }

    pub fn set_clipboard(&mut self, text: String) {
        let _ = self.set_clipboard_entries(vec![(
            "text/plain;charset=utf-8".to_string(),
            text.into_bytes(),
        )]);
    }

    pub fn set_clipboard_entries(
        &mut self,
        entries: Vec<(String, Vec<u8>)>,
    ) -> Result<Vec<String>> {
        if entries.is_empty() {
            self.clear_clipboard();
            return Ok(Vec::new());
        }
        if entries.len() > MAX_CLIPBOARD_MIMES {
            return Err(Error::InvalidArgument(format!(
                "clipboard supports at most {MAX_CLIPBOARD_MIMES} MIME entries"
            )));
        }
        let mut total_bytes = 0usize;
        let mut next = BTreeMap::new();
        for (raw_mime, bytes) in entries {
            let mime = raw_mime.trim().to_string();
            if mime.is_empty() || mime.len() > 128 || mime.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(Error::InvalidArgument(format!(
                    "invalid clipboard MIME type '{raw_mime}'"
                )));
            }
            total_bytes = total_bytes.saturating_add(bytes.len());
            if total_bytes > MAX_CLIPBOARD_BYTES {
                return Err(Error::InvalidArgument(format!(
                    "clipboard payload exceeds {MAX_CLIPBOARD_BYTES} byte limit"
                )));
            }
            next.insert(mime, bytes);
        }

        // Replace previous clipboard contents immediately so old buffers are freed.
        self.clipboard_entries = next;
        self.client_clipboard_mimes.clear();
        self.client_owns_clipboard = false;
        self.x11_owns_clipboard = false;

        let mimes = self.advertised_compositor_mimes();
        let dh = self.dh.clone();
        let seat = self.seat.clone();
        set_data_device_selection(&dh, &seat, mimes.clone(), ());
        if let Some(ref mut wm) = self.x11_wm {
            let _ = wm.new_selection(SelectionTarget::Clipboard, Some(mimes.clone()));
        }
        Ok(mimes)
    }

    pub fn clear_clipboard(&mut self) {
        self.clipboard_entries.clear();
        self.client_clipboard_mimes.clear();
        self.client_owns_clipboard = false;
        self.x11_owns_clipboard = false;
        let dh = self.dh.clone();
        let seat = self.seat.clone();
        clear_data_device_selection(&dh, &seat);
        if let Some(ref mut wm) = self.x11_wm {
            let _ = wm.new_selection(SelectionTarget::Clipboard, None);
        }
    }

    fn advertised_compositor_mimes(&self) -> Vec<String> {
        let mut out: Vec<String> = self.clipboard_entries.keys().cloned().collect();
        if self.clipboard_entries.keys().any(|m| is_plain_text_mime(m)) {
            for alias in TEXT_CLIPBOARD_MIMES {
                if !out.iter().any(|m| m == alias) {
                    out.push((*alias).to_string());
                }
            }
        }
        out.truncate(MAX_CLIPBOARD_MIMES);
        out
    }

    pub fn clipboard_mimes(&self) -> (Vec<String>, &'static str) {
        if self.client_owns_clipboard {
            (self.client_clipboard_mimes.clone(), "wayland")
        } else if self.x11_owns_clipboard {
            (self.client_clipboard_mimes.clone(), "x11")
        } else if !self.clipboard_entries.is_empty() {
            (self.advertised_compositor_mimes(), "compositor")
        } else {
            (Vec::new(), "empty")
        }
    }

    pub fn lookup_compositor_clipboard(
        &self,
        requested_mime: Option<&str>,
    ) -> Option<(String, &[u8])> {
        if let Some(req) = requested_mime {
            if let Some(bytes) = self.clipboard_entries.get(req) {
                return Some((req.to_string(), bytes.as_slice()));
            }
            if is_plain_text_mime(req) {
                for alias in TEXT_CLIPBOARD_MIMES {
                    if let Some(bytes) = self.clipboard_entries.get(*alias) {
                        return Some(((*alias).to_string(), bytes.as_slice()));
                    }
                }
                if let Some((k, v)) = self
                    .clipboard_entries
                    .iter()
                    .find(|(k, _)| is_plain_text_mime(k))
                {
                    return Some((k.clone(), v.as_slice()));
                }
            }
            return None;
        }
        for alias in TEXT_CLIPBOARD_MIMES {
            if let Some(bytes) = self.clipboard_entries.get(*alias) {
                return Some(((*alias).to_string(), bytes.as_slice()));
            }
        }
        self.clipboard_entries
            .iter()
            .next()
            .map(|(k, v)| (k.clone(), v.as_slice()))
    }

    pub fn reap_children(&mut self) {
        self.bg_children
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }

    pub fn kill_all_children(&mut self) {
        for child in &mut self.bg_children {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.bg_children.clear();
    }
}

fn toplevel_meta(window: &Window) -> (String, String) {
    if let Some(toplevel) = window.toplevel() {
        return with_states(toplevel.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .map(|data| {
                    let guard = data.lock().unwrap();
                    (
                        guard.app_id.clone().unwrap_or_default(),
                        guard.title.clone().unwrap_or_default(),
                    )
                })
                .unwrap_or_default()
        });
    }
    if let Some(x11) = window.x11_surface() {
        let class = x11.class();
        let app_id = if class.is_empty() {
            x11.instance()
        } else {
            class
        };
        return (app_id, x11.title());
    }
    (String::new(), String::new())
}

impl BufferHandler for UnboxCompositor {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl CompositorHandler for UnboxCompositor {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(state) = client.get_data::<ClientState>() {
            return &state.compositor_state;
        }
        if let Some(state) = client.get_data::<XWaylandClientData>() {
            return &state.compositor_state;
        }
        panic!("client state missing")
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.popups.commit(surface);
        for mw in &self.windows {
            if mw.window.wl_surface().as_deref() == Some(surface) {
                mw.window.on_commit();
            }
        }
        for ov in &self.x11_override_redirect {
            if ov.wl_surface().as_deref() == Some(surface) {
                ov.on_commit();
            }
        }
        self.last_commit_at = Instant::now();
        self.bump_frame_gen();
        if let Some(pointer) = self.seat.get_pointer() {
            self.maybe_activate_pointer_constraint(surface, &pointer);
        }
    }
}

impl ShmHandler for UnboxCompositor {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl DmabufHandler for UnboxCompositor {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        match &mut self.renderer {
            UnboxRenderer::Gles(gles) => {
                if gles.import_dmabuf(&dmabuf, None).is_ok() {
                    let _ = notifier.successful::<Self>();
                } else {
                    notifier.failed();
                }
            }
            UnboxRenderer::Pixman(_) => notifier.failed(),
        }
    }
}

fn device_rdev(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.rdev())
}

fn find_host_binary(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

impl XdgShellHandler for UnboxCompositor {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let id = self.next_window_id;
        self.next_window_id += 1;

        let pid = surface
            .wl_surface()
            .client()
            .and_then(|client| client.get_credentials(&self.dh).ok())
            .map(|creds| creds.pid as u32);

        // Give new windows a sensible default position cascaded slightly if multiple exist.
        let offset = ((self.windows.len() as i32) % 8) * 32;
        let loc = (offset, offset);

        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Activated);
        });
        surface.send_configure();

        let window = Window::new_wayland_window(surface.clone());
        self.space.map_element(window.clone(), loc, true);
        self.windows.push(ManagedWindow {
            id,
            window,
            pid,
            maximized: false,
        });
        self.bump_frame_gen();
        let _ = self.focus_window_by_id(id);
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        let kind = PopupKind::Xdg(surface.clone());
        if let Ok(root) = find_popup_root_surface(&kind)
            && let Some(win_loc) = self
                .windows
                .iter()
                .find(|mw| {
                    mw.window
                        .toplevel()
                        .is_some_and(|t| t.wl_surface() == &root)
                })
                .and_then(|mw| self.space.element_location(&mw.window))
        {
            let mut target = Rectangle::from_size(
                (self.resolution.width as i32, self.resolution.height as i32).into(),
            );
            target.loc -= win_loc + get_popup_toplevel_coords(&kind);
            surface.with_pending_state(|state| {
                state.geometry = positioner.get_unconstrained_geometry(target);
            });
        }
        let _ = self.popups.track_popup(kind);
        let _ = surface.send_configure();
        self.bump_frame_gen();
    }

    fn grab(&mut self, surface: PopupSurface, _seat: wl_seat::WlSeat, serial: Serial) {
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let seat = self.seat.clone();
        if let Ok(mut grab) =
            self.popups
                .grab_popup(KeyboardFocusTarget::Wayland(root), kind, &seat, serial)
        {
            if let Some(keyboard) = seat.get_keyboard() {
                if keyboard.is_grabbed()
                    && !(keyboard.has_grab(serial)
                        || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
                {
                    grab.ungrab(PopupUngrabStrategy::All);
                    return;
                }
                keyboard.set_focus(self, grab.current_grab(), serial);
                keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
            }
            if let Some(pointer) = seat.get_pointer() {
                pointer.set_grab(
                    self,
                    PopupPointerGrab::new(&grab),
                    serial,
                    PointerFocus::Keep,
                );
            }
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        surface.send_repositioned(token);
        self.bump_frame_gen();
    }

    fn toplevel_destroyed(&mut self, _surface: ToplevelSurface) {
        self.prune_dead_windows();
        self.bump_frame_gen();
    }

    fn popup_destroyed(&mut self, _surface: PopupSurface) {
        self.popups.cleanup();
        self.bump_frame_gen();
    }
}

impl XdgDecorationHandler for UnboxCompositor {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        toplevel.send_configure();
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: zxdg_toplevel_decoration_v1::Mode) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(mode);
        });
        toplevel.send_configure();
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        toplevel.send_configure();
    }
}

impl SeatHandler for UnboxCompositor {
    type KeyboardFocus = KeyboardFocusTarget;
    type PointerFocus = KeyboardFocusTarget;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, _seat: &Seat<Self>, _focused: Option<&KeyboardFocusTarget>) {}
    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        _image: smithay::input::pointer::CursorImageStatus,
    ) {
    }
}

impl SelectionHandler for UnboxCompositor {
    type SelectionUserData = ();

    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        if ty == SelectionTarget::Clipboard {
            match source {
                Some(src) => {
                    let mut mimes = src.mime_types();
                    mimes.truncate(MAX_CLIPBOARD_MIMES);
                    self.client_owns_clipboard = true;
                    self.x11_owns_clipboard = false;
                    self.client_clipboard_mimes = mimes.clone();
                    // Drop any prior compositor-owned clipboard buffer to free RAM.
                    self.clipboard_entries.clear();
                    if let Some(ref mut wm) = self.x11_wm {
                        let _ = wm.new_selection(SelectionTarget::Clipboard, Some(mimes));
                    }
                }
                None => {
                    let was_client = self.client_owns_clipboard;
                    self.client_owns_clipboard = false;
                    if !self.x11_owns_clipboard {
                        self.client_clipboard_mimes.clear();
                        if was_client
                            && self.clipboard_entries.is_empty()
                            && let Some(ref mut wm) = self.x11_wm
                        {
                            let _ = wm.new_selection(SelectionTarget::Clipboard, None);
                        }
                    }
                }
            }
        }
    }

    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        _user_data: &Self::SelectionUserData,
    ) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        if self.x11_owns_clipboard {
            if let (Some(wm), Some(handle)) = (self.x11_wm.as_mut(), self.xwayland_handle.as_ref())
            {
                let _ =
                    wm.send_selection(SelectionTarget::Clipboard, mime_type, fd, handle.clone());
            }
        } else if let Some((_, bytes)) = self.lookup_compositor_clipboard(Some(&mime_type)) {
            spawn_clipboard_pipe_writer(fd, bytes.to_vec());
        }
    }
}

impl XWaylandShellHandler for UnboxCompositor {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, _wl_surface: WlSurface, surface: X11Surface) {
        self.bump_frame_gen();
        if let Some(fid) = self.focused_window_id
            && self.windows.iter().any(|mw| {
                mw.id == fid
                    && mw
                        .window
                        .x11_surface()
                        .is_some_and(|s| s.window_id() == surface.window_id())
            })
            && let Some(keyboard) = self.seat.get_keyboard()
        {
            // Bounce focus so `KeyboardTarget::enter` delivers `wl_keyboard.enter`
            // to the newly associated Xwayland wl_surface (map_window_request
            // often fires before surface_associated, when wl_surface was None).
            let s1 = SERIAL_COUNTER.next_serial();
            keyboard.set_focus(self, None, s1);
            let s2 = SERIAL_COUNTER.next_serial();
            keyboard.set_focus(self, Some(KeyboardFocusTarget::X11(surface)), s2);
        }
    }
}

impl XwmHandler for UnboxCompositor {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.x11_wm.as_mut().expect("X11Wm missing")
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let res_w = self.resolution.width as i32;
        let res_h = self.resolution.height as i32;
        let mut geom = window.geometry();
        if geom.size.w <= 0 {
            geom.size.w = res_w.min(800);
        }
        if geom.size.h <= 0 {
            geom.size.h = res_h.min(600);
        }
        geom.size.w = geom.size.w.min(res_w);
        geom.size.h = geom.size.h.min(res_h);
        if geom.loc.x < 0 || geom.loc.y < 0 || geom.loc.x >= res_w || geom.loc.y >= res_h {
            let offset = ((self.windows.len() as i32) % 8) * 32;
            geom.loc = (
                offset.min((res_w - geom.size.w).max(0)),
                offset.min((res_h - geom.size.h).max(0)),
            )
                .into();
        }
        let _ = window.configure(geom);
        let _ = window.set_mapped(true);

        if let Some(existing_id) = self
            .windows
            .iter()
            .find(|mw| {
                mw.window
                    .x11_surface()
                    .is_some_and(|s| s.window_id() == window.window_id())
            })
            .map(|mw| mw.id)
        {
            if let Some(win) = self
                .windows
                .iter()
                .find(|mw| mw.id == existing_id)
                .map(|mw| mw.window.clone())
            {
                self.space.map_element(win, geom.loc, true);
            }
            let _ = self.focus_window_by_id(existing_id);
            return;
        }

        let id = self.next_window_id;
        self.next_window_id += 1;
        let pid = window.pid().filter(|&p| p > 0);
        let win = Window::new_x11_window(window.clone());
        self.space.map_element(win.clone(), geom.loc, true);
        self.windows.push(ManagedWindow {
            id,
            window: win,
            pid,
            maximized: window.is_maximized(),
        });
        self.bump_frame_gen();
        let _ = self.focus_window_by_id(id);
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let loc = window.geometry().loc;
        let win = Window::new_x11_window(window);
        self.space.map_element(win.clone(), loc, true);
        self.x11_override_redirect.push(win);
        self.bump_frame_gen();
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let xid = window.window_id();
        self.windows.retain(|mw| {
            let matches = mw
                .window
                .x11_surface()
                .is_some_and(|s| s.window_id() == xid);
            if matches {
                self.space.unmap_elem(&mw.window);
            }
            !matches
        });
        self.x11_override_redirect.retain(|w| {
            let matches = w.x11_surface().is_some_and(|s| s.window_id() == xid);
            if matches {
                self.space.unmap_elem(w);
            }
            !matches
        });
        if !window.is_override_redirect() {
            let _ = window.set_mapped(false);
        }
        if let Some(fid) = self.focused_window_id
            && !self.windows.iter().any(|w| w.id == fid)
        {
            self.focused_window_id = self.windows.last().map(|w| w.id);
            if let Some(new_id) = self.focused_window_id {
                let _ = self.focus_window_by_id(new_id);
            } else {
                self.clear_focus_when_no_windows();
            }
        } else if self.windows.is_empty() {
            self.clear_focus_when_no_windows();
        }
        self.bump_frame_gen();
    }

    fn destroyed_window(&mut self, xwm: XwmId, window: X11Surface) {
        self.unmapped_window(xwm, window);
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        reorder: Option<Reorder>,
    ) {
        let mut geom = window.geometry();
        if let Some(nx) = x {
            geom.loc.x = nx;
        }
        if let Some(ny) = y {
            geom.loc.y = ny;
        }
        if let Some(nw) = w {
            geom.size.w = (nw as i32).clamp(1, self.resolution.width.max(4096) as i32);
        }
        if let Some(nh) = h {
            geom.size.h = (nh as i32).clamp(1, self.resolution.height.max(4096) as i32);
        }
        let _ = window.configure(geom);
        if let Some(win) = self
            .windows
            .iter()
            .find(|mw| {
                mw.window
                    .x11_surface()
                    .is_some_and(|s| s.window_id() == window.window_id())
            })
            .map(|mw| mw.window.clone())
        {
            let raise = matches!(reorder, Some(Reorder::Top));
            self.space.map_element(win, geom.loc, raise);
        }
        self.bump_frame_gen();
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<X11Window>,
    ) {
        let xid = window.window_id();
        if let Some(win) = self
            .windows
            .iter()
            .map(|mw| &mw.window)
            .chain(self.x11_override_redirect.iter())
            .find(|w| w.x11_surface().is_some_and(|s| s.window_id() == xid))
            .cloned()
        {
            self.space.map_element(win, geometry.loc, false);
        }
        self.bump_frame_gen();
    }

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(id) = self
            .windows
            .iter()
            .find(|mw| {
                mw.window
                    .x11_surface()
                    .is_some_and(|s| s.window_id() == window.window_id())
            })
            .map(|mw| mw.id)
        {
            let _ = self.maximize_window_by_id(id);
        } else {
            let _ = window.set_maximized(true);
            let _ = window.configure(Rectangle::new(
                (0, 0).into(),
                (self.resolution.width as i32, self.resolution.height as i32).into(),
            ));
        }
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(mw) = self.windows.iter_mut().find(|mw| {
            mw.window
                .x11_surface()
                .is_some_and(|s| s.window_id() == window.window_id())
        }) {
            mw.maximized = false;
        }
        let _ = window.set_maximized(false);
        self.bump_frame_gen();
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let _ = window.set_fullscreen(true);
        let geom = Rectangle::new(
            (0, 0).into(),
            (self.resolution.width as i32, self.resolution.height as i32).into(),
        );
        let _ = window.configure(geom);
        if let Some(win) = self
            .windows
            .iter()
            .find(|mw| {
                mw.window
                    .x11_surface()
                    .is_some_and(|s| s.window_id() == window.window_id())
            })
            .map(|mw| mw.window.clone())
        {
            self.space.map_element(win, (0, 0), true);
        }
        self.bump_frame_gen();
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let _ = window.set_fullscreen(false);
        self.bump_frame_gen();
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _button: u32,
        _resize_edge: ResizeEdge,
    ) {
    }

    fn move_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32) {}

    fn allow_selection_access(&mut self, _xwm: XwmId, selection: SelectionTarget) -> bool {
        selection == SelectionTarget::Clipboard
    }

    fn send_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
    ) {
        if selection != SelectionTarget::Clipboard {
            return;
        }
        if self.client_owns_clipboard {
            let _ = request_data_device_client_selection(&self.seat, mime_type, fd);
        } else if let Some((_, bytes)) = self.lookup_compositor_clipboard(Some(&mime_type)) {
            spawn_clipboard_pipe_writer(fd, bytes.to_vec());
        }
    }

    fn new_selection(
        &mut self,
        _xwm: XwmId,
        selection: SelectionTarget,
        mut mime_types: Vec<String>,
    ) {
        if selection == SelectionTarget::Clipboard {
            mime_types.truncate(MAX_CLIPBOARD_MIMES);
            self.x11_owns_clipboard = true;
            self.client_owns_clipboard = false;
            self.client_clipboard_mimes = mime_types.clone();
            self.clipboard_entries.clear();
            let dh = self.dh.clone();
            let seat = self.seat.clone();
            if mime_types.is_empty() {
                clear_data_device_selection(&dh, &seat);
            } else {
                set_data_device_selection(&dh, &seat, mime_types, ());
            }
        }
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        if selection == SelectionTarget::Clipboard {
            let was_x11 = self.x11_owns_clipboard;
            self.x11_owns_clipboard = false;
            if !self.client_owns_clipboard {
                self.client_clipboard_mimes.clear();
                if was_x11 && self.clipboard_entries.is_empty() {
                    let dh = self.dh.clone();
                    let seat = self.seat.clone();
                    clear_data_device_selection(&dh, &seat);
                }
            }
        }
    }

    fn disconnected(&mut self, _xwm: XwmId) {
        self.x11_wm = None;
        self.xwayland_ready = false;
    }
}

impl DataDeviceHandler for UnboxCompositor {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl ClientDndGrabHandler for UnboxCompositor {}
impl ServerDndGrabHandler for UnboxCompositor {
    fn send(&mut self, _mime_type: String, _fd: OwnedFd, _seat: Seat<Self>) {}
}

impl OutputHandler for UnboxCompositor {}

impl PointerConstraintsHandler for UnboxCompositor {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        self.maybe_activate_pointer_constraint(surface, pointer);
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        let active = with_pointer_constraint(surface, pointer, |constraint| {
            constraint.is_some_and(|c| c.is_active())
        });
        if !active {
            return;
        }
        if let Some((origin, _)) = self.surface_bounds(surface) {
            let hinted = self.clamp_to_output(origin + location);
            self.pointer_pos = hinted;
            pointer.set_location(hinted);
        }
    }
}

delegate_compositor!(UnboxCompositor);
delegate_shm!(UnboxCompositor);
delegate_dmabuf!(UnboxCompositor);
delegate_xdg_shell!(UnboxCompositor);
delegate_xdg_decoration!(UnboxCompositor);
delegate_seat!(UnboxCompositor);
delegate_data_device!(UnboxCompositor);
delegate_output!(UnboxCompositor);
delegate_viewporter!(UnboxCompositor);
delegate_relative_pointer!(UnboxCompositor);
delegate_pointer_constraints!(UnboxCompositor);
delegate_virtual_keyboard_manager!(UnboxCompositor);
delegate_xwayland_shell!(UnboxCompositor);

const MAX_CLIPBOARD_WRITERS: usize = 8;
const CLIPBOARD_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
static ACTIVE_CLIPBOARD_WRITERS: AtomicUsize = AtomicUsize::new(0);

struct ClipboardWriterGuard;

impl Drop for ClipboardWriterGuard {
    fn drop(&mut self) {
        ACTIVE_CLIPBOARD_WRITERS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn spawn_clipboard_pipe_writer(fd: OwnedFd, bytes: Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    let mut cur = ACTIVE_CLIPBOARD_WRITERS.load(Ordering::Acquire);
    loop {
        if cur >= MAX_CLIPBOARD_WRITERS {
            return;
        }
        match ACTIVE_CLIPBOARD_WRITERS.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(observed) => cur = observed,
        }
    }
    let guard = ClipboardWriterGuard;
    if let Ok(flags) = fcntl_getfl(&fd) {
        let _ = fcntl_setfl(&fd, flags | OFlags::NONBLOCK);
    }
    let _ = thread::Builder::new()
        .name("unbox-clip-write".into())
        .spawn(move || {
            let _guard = guard;
            let mut file = std::fs::File::from(fd);
            let deadline = Instant::now() + CLIPBOARD_WRITE_TIMEOUT;
            let mut written = 0usize;
            while written < bytes.len() {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                match file.write(&bytes[written..]) {
                    Ok(0) => break,
                    Ok(n) => written += n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        let ts = Timespec {
                            tv_sec: rem.as_secs() as _,
                            tv_nsec: rem.subsec_nanos() as _,
                        };
                        let mut fds = [PollFd::new(&file, PollFlags::OUT)];
                        match poll(&mut fds, Some(&ts)) {
                            Ok(0) => break,
                            Ok(_) => {
                                let rev = fds[0].revents();
                                if rev.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                                {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    Err(_) => break,
                }
            }
        });
}

pub fn new_client_data() -> Arc<ClientState> {
    Arc::new(ClientState::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::wayland_server::Display;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    fn wl_msg(obj_id: u32, opcode: u16, payload: &[u32]) -> Vec<u8> {
        let size = (8 + payload.len() * 4) as u32;
        let mut buf = Vec::with_capacity(size as usize);
        buf.extend_from_slice(&obj_id.to_le_bytes());
        buf.extend_from_slice(&((size << 16) | u32::from(opcode)).to_le_bytes());
        for word in payload {
            buf.extend_from_slice(&word.to_le_bytes());
        }
        buf
    }

    fn wl_str_words(s: &str) -> Vec<u32> {
        let mut bytes = s.as_bytes().to_vec();
        bytes.push(0);
        let len = bytes.len() as u32;
        while !bytes.len().is_multiple_of(4) {
            bytes.push(0);
        }
        let mut words = Vec::with_capacity(1 + bytes.len() / 4);
        words.push(len);
        for &chunk in bytes.as_chunks::<4>().0 {
            words.push(u32::from_le_bytes(chunk));
        }
        words
    }

    fn pump_display(display: &mut Display<UnboxCompositor>, state: &mut UnboxCompositor) {
        display.dispatch_clients(state).unwrap();
        display.flush_clients().unwrap();
    }

    fn drain_events(sock: &mut UnixStream) -> Vec<(u32, u16, Vec<u8>)> {
        let mut raw = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match sock.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => break,
                Err(e) => panic!("read client socket failed: {e}"),
            }
        }
        let mut out = Vec::new();
        let mut off = 0usize;
        while off + 8 <= raw.len() {
            let obj = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
            let hdr = u32::from_le_bytes(raw[off + 4..off + 8].try_into().unwrap());
            let size = (hdr >> 16) as usize;
            let op = (hdr & 0xffff) as u16;
            assert!(size >= 8 && off + size <= raw.len());
            out.push((obj, op, raw[off + 8..off + size].to_vec()));
            off += size;
        }
        out
    }

    fn parse_wl_global(payload: &[u8]) -> (u32, String, u32) {
        let name = u32::from_le_bytes(payload[0..4].try_into().unwrap());
        let slen = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
        let iface = String::from_utf8(payload[8..8 + slen - 1].to_vec()).unwrap();
        let padded = (slen + 3) & !3;
        let ver_off = 8 + padded;
        let version = u32::from_le_bytes(payload[ver_off..ver_off + 4].try_into().unwrap());
        (name, iface, version)
    }

    fn bind_global(
        sock: &mut UnixStream,
        registry_id: u32,
        global_name: u32,
        iface: &str,
        version: u32,
        new_id: u32,
    ) {
        let mut payload = vec![global_name];
        payload.extend(wl_str_words(iface));
        payload.push(version);
        payload.push(new_id);
        // wl_registry.bind is opcode 0
        sock.write_all(&wl_msg(registry_id, 0, &payload)).unwrap();
    }

    #[test]
    fn relative_pointer_and_pointer_constraints_emit_deltas_and_lock_pointer() {
        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let mut dh = display.handle();
        let mut state =
            UnboxCompositor::new(dh.clone(), Resolution::new(800, 600).unwrap(), false).unwrap();

        let (server_sock, mut client_sock) = UnixStream::pair().unwrap();
        client_sock
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        client_sock.set_nonblocking(true).unwrap();
        dh.insert_client(server_sock, new_client_data()).unwrap();

        // Request wl_registry (id 2)
        client_sock.write_all(&wl_msg(1, 1, &[2])).unwrap();
        pump_display(&mut display, &mut state);

        let mut globals = std::collections::HashMap::new();
        for (obj, op, payload) in drain_events(&mut client_sock) {
            if obj == 2 && op == 0 {
                let (name, iface, ver) = parse_wl_global(&payload);
                globals.insert(iface, (name, ver));
            }
        }

        let (comp_name, _) = *globals
            .get("wl_compositor")
            .expect("wl_compositor advertised");
        let (seat_name, _) = *globals.get("wl_seat").expect("wl_seat advertised");
        let (xdg_name, _) = *globals.get("xdg_wm_base").expect("xdg_wm_base advertised");
        let (rel_name, _) = *globals
            .get("zwp_relative_pointer_manager_v1")
            .expect("zwp_relative_pointer_manager_v1 advertised");
        let (con_name, _) = *globals
            .get("zwp_pointer_constraints_v1")
            .expect("zwp_pointer_constraints_v1 advertised");

        // Bind globals with strictly sequential Wayland client object IDs (3..=7)
        bind_global(&mut client_sock, 2, comp_name, "wl_compositor", 4, 3);
        bind_global(&mut client_sock, 2, seat_name, "wl_seat", 7, 4);
        bind_global(&mut client_sock, 2, xdg_name, "xdg_wm_base", 2, 5);
        bind_global(
            &mut client_sock,
            2,
            rel_name,
            "zwp_relative_pointer_manager_v1",
            1,
            6,
        );
        bind_global(
            &mut client_sock,
            2,
            con_name,
            "zwp_pointer_constraints_v1",
            1,
            7,
        );

        // Create wl_surface (8), xdg_surface (9), xdg_toplevel (10), wl_pointer (11),
        // zwp_relative_pointer_v1 (12)
        client_sock.write_all(&wl_msg(3, 0, &[8])).unwrap(); // wl_compositor.create_surface
        client_sock.write_all(&wl_msg(5, 2, &[9, 8])).unwrap(); // xdg_wm_base.get_xdg_surface
        client_sock.write_all(&wl_msg(9, 1, &[10])).unwrap(); // xdg_surface.get_toplevel
        client_sock.write_all(&wl_msg(8, 6, &[])).unwrap(); // wl_surface.commit
        client_sock.write_all(&wl_msg(4, 0, &[11])).unwrap(); // wl_seat.get_pointer
        client_sock.write_all(&wl_msg(6, 1, &[12, 11])).unwrap(); // get_relative_pointer
        pump_display(&mut display, &mut state);
        let _ = drain_events(&mut client_sock);

        // Focus pointer onto the new surface at (200, 150)
        let surf = state.windows[0]
            .window
            .toplevel()
            .unwrap()
            .wl_surface()
            .clone();
        let start_pos = Point::from((200.0, 150.0));
        state.pointer_pos = start_pos;
        let serial = SERIAL_COUNTER.next_serial();
        let time = state.now_ms();
        let pointer = state.seat.get_pointer().unwrap();
        pointer.motion(
            &mut state,
            Some((
                KeyboardFocusTarget::Wayland(surf.clone()),
                (0.0, 0.0).into(),
            )),
            &MotionEvent {
                location: start_pos,
                serial,
                time,
            },
        );
        pointer.frame(&mut state);
        pump_display(&mut display, &mut state);
        let _ = drain_events(&mut client_sock);

        // Lock pointer on surface 8: zwp_pointer_constraints_v1.lock_pointer (op 1)
        // args: id=13, surface=8, pointer=11, region=0 (null), lifetime=2 (persistent)
        client_sock
            .write_all(&wl_msg(7, 1, &[13, 8, 11, 0, 2]))
            .unwrap();
        pump_display(&mut display, &mut state);

        let lock_events = drain_events(&mut client_sock);
        assert!(
            lock_events
                .iter()
                .any(|(obj, op, _)| *obj == 13 && *op == 0),
            "expected zwp_locked_pointer_v1.locked event, got {lock_events:?}"
        );
        assert_eq!(state.pointer_constraint_kind(), Some("locked"));

        // Relative motion while locked must emit exact deltas without drifting pointer_pos
        let locked_pos = state.pointer_pos;
        state.pointer_move_relative(42.5, -18.25);
        pump_display(&mut display, &mut state);
        assert_eq!(state.pointer_pos, locked_pos);

        let rel_events = drain_events(&mut client_sock);
        let (_, _, rel_payload) = rel_events
            .iter()
            .find(|(obj, op, _)| *obj == 12 && *op == 0)
            .expect("expected zwp_relative_pointer_v1.relative_motion event");
        // payload: utime_hi (u32), utime_lo (u32), dx (fixed), dy (fixed), dx_unaccel (fixed), dy_unaccel (fixed)
        assert_eq!(rel_payload.len(), 24);
        let dx_fixed = i32::from_le_bytes(rel_payload[8..12].try_into().unwrap());
        let dy_fixed = i32::from_le_bytes(rel_payload[12..16].try_into().unwrap());
        let dx_unaccel = i32::from_le_bytes(rel_payload[16..20].try_into().unwrap());
        let dy_unaccel = i32::from_le_bytes(rel_payload[20..24].try_into().unwrap());
        assert_eq!(dx_fixed, (42.5 * 256.0) as i32);
        assert_eq!(dy_fixed, (-18.25 * 256.0) as i32);
        assert_eq!(dx_unaccel, dx_fixed);
        assert_eq!(dy_unaccel, dy_fixed);

        // Absolute pointer_move while locked also emits relative delta without moving pointer_pos
        state.pointer_move(210.0, 140.0);
        pump_display(&mut display, &mut state);
        assert_eq!(state.pointer_pos, locked_pos);
        let abs_rel_events = drain_events(&mut client_sock);
        let (_, _, abs_payload) = abs_rel_events
            .iter()
            .find(|(obj, op, _)| *obj == 12 && *op == 0)
            .expect("expected relative_motion from pointer_move while locked");
        let abs_dx = i32::from_le_bytes(abs_payload[8..12].try_into().unwrap());
        let abs_dy = i32::from_le_bytes(abs_payload[12..16].try_into().unwrap());
        assert_eq!(abs_dx, 10 * 256);
        assert_eq!(abs_dy, -10 * 256);

        // Destroy locked pointer (op 0) and confirm unlocked relative motion updates pointer_pos
        client_sock.write_all(&wl_msg(13, 0, &[])).unwrap();
        pump_display(&mut display, &mut state);
        assert_eq!(state.pointer_constraint_kind(), None);

        state.pointer_move_relative(15.0, -5.0);
        assert_eq!(state.pointer_pos, Point::from((215.0, 145.0)));
    }

    #[test]
    fn clipboard_enforces_byte_cap_frees_on_overwrite_and_clear_and_releases_buttons() {
        let display: Display<UnboxCompositor> = Display::new().unwrap();
        let dh = display.handle();
        let res = Resolution::new(320, 240).unwrap();
        let mut state = UnboxCompositor::new(dh, res, false).unwrap();

        // Multi-MIME write advertises HTML + text aliases and stores exact payloads.
        let mimes = state
            .set_clipboard_entries(vec![
                ("text/html".into(), b"<b>hi</b>".to_vec()),
                ("text/plain;charset=utf-8".into(), b"hi".to_vec()),
            ])
            .unwrap();
        assert!(mimes.iter().any(|m| m == "text/html"));
        assert!(mimes.iter().any(|m| m == "UTF8_STRING"));
        assert_eq!(
            state
                .lookup_compositor_clipboard(Some("text/html"))
                .unwrap()
                .1,
            b"<b>hi</b>"
        );
        assert_eq!(
            state
                .lookup_compositor_clipboard(Some("UTF8_STRING"))
                .unwrap()
                .1,
            b"hi"
        );

        // Overwriting replaces old entries immediately (no unbounded history growth).
        state
            .set_clipboard_entries(vec![("image/png".into(), vec![1, 2, 3, 4])])
            .unwrap();
        assert_eq!(state.clipboard_entries.len(), 1);
        assert!(
            state
                .lookup_compositor_clipboard(Some("text/html"))
                .is_none()
        );

        // Exceeding MAX_CLIPBOARD_BYTES is rejected cleanly without mutating state.
        let oversized = vec![0u8; MAX_CLIPBOARD_BYTES + 1];
        assert!(
            state
                .set_clipboard_entries(vec![("application/octet-stream".into(), oversized)])
                .is_err()
        );
        assert_eq!(state.clipboard_entries.len(), 1);

        // Clear frees all stored bytes and resets owner to empty.
        state.clear_clipboard();
        assert!(state.clipboard_entries.is_empty());
        assert_eq!(state.clipboard_mimes().1, "empty");

        // Interactive WatchInput::ReleaseAll clears both pressed keys and mouse buttons.
        state.apply_watch_input(unbox_core::WatchInput::PointerButton {
            button: 1,
            pressed: true,
        });
        state.apply_watch_input(unbox_core::WatchInput::Key {
            key: "Shift_L".into(),
            pressed: true,
        });
        assert!(!state.pressed_buttons.is_empty());
        assert!(!state.pressed_evdev.is_empty());
        state.apply_watch_input(unbox_core::WatchInput::ReleaseAll);
        assert!(state.pressed_buttons.is_empty());
        assert!(state.pressed_evdev.is_empty());

        // Interactive WatchInput::Combo sends ctrl+c without leaving modifiers stuck.
        state.apply_watch_input(unbox_core::WatchInput::Combo {
            combo: "ctrl+c".into(),
        });
        assert!(state.pressed_evdev.is_empty());

        // Interactive drag sequence moves pointer while button is held and releases cleanly.
        state.apply_watch_input(unbox_core::WatchInput::PointerMove { x: 40, y: 50 });
        state.apply_watch_input(unbox_core::WatchInput::PointerButton {
            button: 1,
            pressed: true,
        });
        assert_eq!(state.pressed_buttons.len(), 1);
        state.apply_watch_input(unbox_core::WatchInput::PointerMove { x: 180, y: 120 });
        assert_eq!(state.pointer_xy(), [180, 120]);
        state.apply_watch_input(unbox_core::WatchInput::PointerButton {
            button: 1,
            pressed: false,
        });
        assert!(state.pressed_buttons.is_empty());

        // Interactive PointerRelative updates pointer cleanly.
        state.apply_watch_input(unbox_core::WatchInput::PointerRelative {
            dx: -30.0,
            dy: 20.0,
        });
        assert_eq!(state.pointer_xy(), [150, 140]);

        // Out-of-range WatchInput::PointerButton must not truncate 257 -> 1 (BTN_LEFT).
        state.apply_watch_input(unbox_core::WatchInput::PointerButton {
            button: 257,
            pressed: true,
        });
        assert!(state.pressed_buttons.is_empty());

        // WatchInput::Combo with RightShift already held must not double-press LeftShift.
        state.send_evdev(crate::keys::EVDEV_RIGHTSHIFT, true);
        state.apply_watch_input(unbox_core::WatchInput::Combo { combo: "A".into() });
        assert_eq!(state.pressed_evdev, vec![crate::keys::EVDEV_RIGHTSHIFT]);
        state.release_all_keys();
    }

    #[test]
    fn async_clipboard_pipe_writer_does_not_block_and_delivers_large_payload() {
        let (read_fd, write_fd) = rustix::pipe::pipe().unwrap();
        // 256 KiB exceeds the 64 KiB Linux pipe buffer, so a synchronous write
        // would deadlock if called before the reader drains the pipe.
        let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        let started = Instant::now();
        spawn_clipboard_pipe_writer(write_fd, payload.clone());
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "spawn_clipboard_pipe_writer must return immediately without blocking"
        );

        let mut reader = std::fs::File::from(read_fd);
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        assert_eq!(received, payload);
    }

    #[test]
    fn virtual_keyboard_is_not_exposed_and_pointer_move_clamps_and_marks_input() {
        let mut display: Display<UnboxCompositor> = Display::new().unwrap();
        let mut dh = display.handle();
        let mut state =
            UnboxCompositor::new(dh.clone(), Resolution::new(640, 480).unwrap(), false).unwrap();

        let (server_sock, mut client_sock) = UnixStream::pair().unwrap();
        client_sock
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        client_sock.set_nonblocking(true).unwrap();
        dh.insert_client(server_sock, new_client_data()).unwrap();

        client_sock.write_all(&wl_msg(1, 1, &[2])).unwrap();
        pump_display(&mut display, &mut state);
        let globals: Vec<String> = drain_events(&mut client_sock)
            .into_iter()
            .filter(|(obj, op, _)| *obj == 2 && *op == 0)
            .map(|(_, _, payload)| parse_wl_global(&payload).1)
            .collect();
        assert!(
            !globals
                .iter()
                .any(|g| g == "zwp_virtual_keyboard_manager_v1"),
            "virtual keyboard global must not be exposed to untrusted clients"
        );

        // pointer_move marks input and clamps coordinates to output bounds.
        assert!(!state.input_since_last_shot);
        state.pointer_move(-50.0, 9999.0);
        assert!(state.input_since_last_shot);
        assert_eq!(state.pointer_xy(), [0, 479]);
    }
}
