//! Embedded headless Smithay Wayland compositor state.

use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::time::Instant;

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
use smithay::desktop::{
    PopupKind, PopupManager, Space, Window, WindowSurfaceType, space::space_render_elements,
};
use smithay::input::keyboard::{FilterResult, Keycode, XkbConfig};
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel};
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
    CompositorClientState, CompositorHandler, CompositorState, with_states,
};
use smithay::wayland::dmabuf::{
    DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
    set_data_device_selection,
};
use smithay::wayland::selection::{SelectionHandler, SelectionSource, SelectionTarget};
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::viewporter::ViewporterState;
use smithay::{
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_output, delegate_seat,
    delegate_shm, delegate_viewporter, delegate_xdg_decoration, delegate_xdg_shell,
};
use unbox_core::{Error, Resolution, Result, WindowInfo};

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
    pub seat_state: SeatState<Self>,
    pub data_device_state: DataDeviceState,
    pub popups: PopupManager,
    pub space: Space<Window>,
    pub output: Output,
    pub seat: Seat<Self>,
    pub renderer: UnboxRenderer,

    pub resolution: Resolution,
    pub next_window_id: u64,
    pub windows: Vec<ManagedWindow>,
    pub focused_window_id: Option<u64>,
    pub pointer_pos: Point<f64, Logical>,
    pub last_click_pos: Option<[i32; 2]>,
    pub pressed_evdev: Vec<u32>,
    pub clipboard_text: String,
    pub client_owns_clipboard: bool,
    pub last_frame_hash: Option<String>,
    pub last_shot_gen: u64,
    pub frame_gen: u64,
    pub last_screen_gen: u64,
    pub last_screen_size: (u32, u32),
    pub last_screen_rgba: Vec<u8>,
    pub cached_gles: Option<(u32, u32, GlesTexture)>,
    pub shot_seq: u64,
    pub bg_children: Vec<Child>,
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

        let center = Point::from((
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
            seat_state,
            data_device_state,
            popups: PopupManager::default(),
            space,
            output,
            seat,
            renderer,
            resolution,
            next_window_id: 1,
            windows: Vec::new(),
            focused_window_id: None,
            pointer_pos: center,
            last_click_pos: None,
            pressed_evdev: Vec::new(),
            clipboard_text: String::new(),
            client_owns_clipboard: false,
            last_frame_hash: None,
            last_shot_gen: 0,
            frame_gen: 1,
            last_screen_gen: 0,
            last_screen_size: (0, 0),
            last_screen_rgba: Vec::new(),
            cached_gles: None,
            shot_seq: 0,
            bg_children: Vec::new(),
        })
    }

    pub fn now_ms(&self) -> u32 {
        self.start_time.elapsed().as_millis() as u32
    }

    pub fn bump_frame_gen(&mut self) {
        self.frame_gen = self.frame_gen.wrapping_add(1);
        if self.frame_gen == 0 {
            self.frame_gen = 1;
        }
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
        self.pointer_pos = Point::from((
            resolution.width as f64 / 2.0,
            resolution.height as f64 / 2.0,
        ));
        self.bump_frame_gen();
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
        if removed {
            self.bump_frame_gen();
            if let Some(fid) = self.focused_window_id
                && !self.windows.iter().any(|w| w.id == fid)
            {
                self.focused_window_id = self.windows.last().map(|w| w.id);
                if let Some(new_id) = self.focused_window_id {
                    let _ = self.focus_window_by_id(new_id);
                }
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
            let bbox = mw.window.geometry();
            let (app_id, title) = toplevel_meta(&mw.window);
            out.push(WindowInfo {
                id: mw.id,
                pid: mw.pid,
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
        let surface = {
            let mw = self
                .windows
                .iter()
                .find(|w| w.id == id)
                .ok_or_else(|| Error::WindowNotFound(format!("window id {id}")))?;
            self.space.raise_element(&mw.window, true);
            mw.window.toplevel().map(|t| t.wl_surface().clone())
        };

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
            }
        }
        self.focused_window_id = Some(id);
        self.bump_frame_gen();
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, surface, serial);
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
        }
        Ok(())
    }

    pub fn resize_window_by_id(&mut self, id: u64, width: u32, height: u32) -> Result<WindowInfo> {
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
            let surface = self
                .windows
                .iter()
                .find(|m| m.id == id)
                .and_then(|m| m.window.toplevel().map(|t| t.wl_surface().clone()))
                .ok_or_else(|| Error::WindowNotFound(format!("window id {id}")))?;

            let buf_size: Size<i32, BufferCoords> = (w as i32, h as i32).into();
            let phys_size: Size<i32, Physical> = (w as i32, h as i32).into();
            let damage = [Rectangle::from_size(phys_size)];

            let bytes = match &mut self.renderer {
                UnboxRenderer::Gles(gles) => {
                    let mut buffer: GlesTexture = gles
                        .create_buffer(format, buf_size)
                        .map_err(|err| Error::Protocol(format!("create_buffer failed: {err}")))?;
                    let elements: Vec<
                        smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement<
                            GlesRenderer,
                        >,
                    > = render_elements_from_surface_tree(
                        gles.as_mut(),
                        &surface,
                        (0, 0),
                        Scale::from(1.0),
                        1.0,
                        Kind::Unspecified,
                    );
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
                    let elements: Vec<
                        smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement<
                            PixmanRenderer,
                        >,
                    > = render_elements_from_surface_tree(
                        pix,
                        &surface,
                        (0, 0),
                        Scale::from(1.0),
                        1.0,
                        Kind::Unspecified,
                    );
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
        self.space.element_under(pos).and_then(|(window, loc)| {
            window
                .surface_under(pos - loc.to_f64(), WindowSurfaceType::ALL)
                .map(|(surface, surf_loc)| (surface, (surf_loc + loc).to_f64()))
        })
    }

    pub fn pointer_move(&mut self, x: f64, y: f64) {
        let pos = Point::from((x, y));
        self.pointer_pos = pos;
        let under = self.surface_under(pos);
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.now_ms();
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.motion(
                self,
                under,
                &MotionEvent {
                    location: pos,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
        }
    }

    pub fn pointer_button(&mut self, button_code: u32, pressed: bool) {
        if pressed {
            // Focus window under pointer on press only if not already focused,
            // avoiding redundant xdg_toplevel configure/set_focus calls that can
            // dismiss or disrupt open popup menus.
            if let Some((window, _)) = self.space.element_under(self.pointer_pos) {
                let win_id = self
                    .windows
                    .iter()
                    .find(|mw| &mw.window == window)
                    .map(|mw| mw.id);
                if let Some(id) = win_id
                    && self.focused_window_id != Some(id)
                {
                    let _ = self.focus_window_by_id(id);
                }
            }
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
        }
    }

    pub fn pointer_scroll(&mut self, dx: i32, dy: i32) {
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

    pub fn set_clipboard(&mut self, text: String) {
        self.clipboard_text = text;
        self.client_owns_clipboard = false;
        let dh = self.dh.clone();
        let seat = self.seat.clone();
        set_data_device_selection(
            &dh,
            &seat,
            vec![
                "text/plain;charset=utf-8".to_string(),
                "UTF8_STRING".to_string(),
                "text/plain".to_string(),
            ],
            (),
        );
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
    let Some(toplevel) = window.toplevel() else {
        return (String::new(), String::new());
    };
    with_states(toplevel.wl_surface(), |states| {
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
    })
}

impl BufferHandler for UnboxCompositor {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl CompositorHandler for UnboxCompositor {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("client state missing")
            .compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.popups.commit(surface);
        for mw in &self.windows {
            if mw
                .window
                .toplevel()
                .is_some_and(|t| t.wl_surface() == surface)
            {
                mw.window.on_commit();
            }
        }
        self.bump_frame_gen();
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

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        let _ = self.popups.track_popup(PopupKind::Xdg(surface.clone()));
        let _ = surface.send_configure();
        self.bump_frame_gen();
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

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
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, _seat: &Seat<Self>, _focused: Option<&WlSurface>) {}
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
            self.client_owns_clipboard = source.is_some();
        }
    }

    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        _mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        _user_data: &Self::SelectionUserData,
    ) {
        if ty == SelectionTarget::Clipboard {
            let mut file = std::fs::File::from(fd);
            let _ = file.write_all(self.clipboard_text.as_bytes());
        }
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

delegate_compositor!(UnboxCompositor);
delegate_shm!(UnboxCompositor);
delegate_dmabuf!(UnboxCompositor);
delegate_xdg_shell!(UnboxCompositor);
delegate_xdg_decoration!(UnboxCompositor);
delegate_seat!(UnboxCompositor);
delegate_data_device!(UnboxCompositor);
delegate_output!(UnboxCompositor);
delegate_viewporter!(UnboxCompositor);

pub fn new_client_data() -> Arc<ClientState> {
    Arc::new(ClientState::default())
}
