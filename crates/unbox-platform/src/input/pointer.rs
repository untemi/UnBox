//! Wayland virtual pointer.
//!
//! This is a short-lived client for the sandbox compositor. It uses the
//! `zwlr_virtual_pointer_v1` protocol, moves the pointer with absolute
//! coordinates, and sends real button and wheel events. The host pointer is
//! never touched.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

use super::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

struct State;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrVirtualPointerManagerV1,
        _: <ZwlrVirtualPointerManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrVirtualPointerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrVirtualPointerV1,
        _: <ZwlrVirtualPointerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

pub struct WaylandPointer {
    connection: Connection,
    queue: EventQueue<State>,
    pointer: ZwlrVirtualPointerV1,
    width: u32,
    height: u32,
}

impl WaylandPointer {
    pub fn connect(runtime_dir: &Path, display: &str, width: u32, height: u32) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(Error::Protocol("output size is zero".into()));
        }
        let socket = UnixStream::connect(runtime_dir.join(display))?;
        let connection =
            Connection::from_socket(socket).map_err(|error| Error::Protocol(error.to_string()))?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)
            .map_err(|error| Error::Protocol(error.to_string()))?;
        let qh = queue.handle();
        let manager: ZwlrVirtualPointerManagerV1 = globals
            .bind(&qh, 1..=2, ())
            .map_err(|error| Error::Protocol(error.to_string()))?;
        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 1..=5, ())
            .map_err(|error| Error::Protocol(error.to_string()))?;
        let pointer = manager.create_virtual_pointer(Some(&seat), &qh, ());
        queue
            .roundtrip(&mut State)
            .map_err(|error| Error::Protocol(error.to_string()))?;
        Ok(Self {
            connection,
            queue,
            pointer,
            width,
            height,
        })
    }

    fn roundtrip(&mut self) -> Result<()> {
        self.connection
            .flush()
            .map_err(|error| Error::Protocol(error.to_string()))?;
        self.queue
            .roundtrip(&mut State)
            .map(|_| ())
            .map_err(|error| Error::Protocol(error.to_string()))
    }

    pub fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        let x = x.clamp(0, self.width.saturating_sub(1) as i32) as u32;
        let y = y.clamp(0, self.height.saturating_sub(1) as i32) as u32;
        self.pointer
            .motion_absolute(now_ms(), x, y, self.width, self.height);
        self.pointer.frame();
        self.roundtrip()
    }

    pub fn click(&mut self, button: u8, hold_ms: u64) -> Result<()> {
        self.press(button)?;
        if hold_ms > 0 {
            std::thread::sleep(Duration::from_millis(hold_ms));
        }
        self.release(button)
    }

    pub fn press(&mut self, button: u8) -> Result<()> {
        self.pointer.button(
            now_ms(),
            button_code(button),
            wl_pointer::ButtonState::Pressed,
        );
        self.pointer.frame();
        self.roundtrip()
    }

    pub fn release(&mut self, button: u8) -> Result<()> {
        self.pointer.button(
            now_ms(),
            button_code(button),
            wl_pointer::ButtonState::Released,
        );
        self.pointer.frame();
        self.roundtrip()
    }

    pub fn scroll(&mut self, direction: ScrollDirection, count: u32) -> Result<()> {
        let (axis, delta) = match direction {
            ScrollDirection::Up => (wl_pointer::Axis::VerticalScroll, -15.0),
            ScrollDirection::Down => (wl_pointer::Axis::VerticalScroll, 15.0),
            ScrollDirection::Left => (wl_pointer::Axis::HorizontalScroll, -15.0),
            ScrollDirection::Right => (wl_pointer::Axis::HorizontalScroll, 15.0),
        };
        self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
        for _ in 0..count.max(1) {
            self.pointer
                .axis_discrete(now_ms(), axis, delta, delta as i32);
            self.pointer.axis(now_ms(), axis, delta);
            self.pointer.frame();
        }
        self.roundtrip()
    }

    pub fn drag(&mut self, from: (i32, i32), to: (i32, i32), button: u8) -> Result<()> {
        self.drag_for(from, to, button, 144)
    }

    pub fn drag_for(
        &mut self,
        from: (i32, i32),
        to: (i32, i32),
        button: u8,
        duration_ms: u64,
    ) -> Result<()> {
        self.move_to(from.0, from.1)?;
        let button = button_code(button);
        self.pointer
            .button(now_ms(), button, wl_pointer::ButtonState::Pressed);
        self.pointer.frame();
        self.roundtrip()?;
        let steps = (duration_ms / 8).clamp(2, 120);
        let delay = duration_ms / steps;
        for step in 1..=steps {
            let x = from.0 + (to.0 - from.0) * step as i32 / steps as i32;
            let y = from.1 + (to.1 - from.1) * step as i32 / steps as i32;
            self.move_to(x, y)?;
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
        }
        self.pointer
            .button(now_ms(), button, wl_pointer::ButtonState::Released);
        self.pointer.frame();
        self.roundtrip()
    }

    pub fn stroke(&mut self, points: &[(i32, i32)], rate_ms: u64) -> Result<()> {
        let Some((first, rest)) = points.split_first() else {
            return Err(Error::Protocol("stroke needs at least one point".into()));
        };
        self.move_to(first.0, first.1)?;
        self.pointer
            .button(now_ms(), BTN_LEFT, wl_pointer::ButtonState::Pressed);
        self.pointer.frame();
        self.roundtrip()?;
        for point in rest {
            self.move_to(point.0, point.1)?;
            if rate_ms > 0 {
                std::thread::sleep(Duration::from_millis(rate_ms));
            }
        }
        self.pointer
            .button(now_ms(), BTN_LEFT, wl_pointer::ButtonState::Released);
        self.pointer.frame();
        self.roundtrip()
    }
}

fn button_code(button: u8) -> u32 {
    match button {
        2 => BTN_MIDDLE,
        3 => BTN_RIGHT,
        _ => BTN_LEFT,
    }
}

fn now_ms() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u32)
        .unwrap_or(0)
}
