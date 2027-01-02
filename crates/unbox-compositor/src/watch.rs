//! Non-blocking live-preview watcher hub (daemon side) and client stream
//! reader (`WatchClient`).
//!
//! Watchers upgrade a `ctl.sock` connection via `DaemonRequest::Subscribe` into
//! a non-blocking observer stream. The compositor pushes `WatchMessage::Event`
//! and delta-gated `WatchMessage::Frame` JSON lines without ever blocking or
//! starving active MCP/CLI RPC requests.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use image::ExtendedColorType;
use image::codecs::jpeg::JpegEncoder;
use unbox_core::{
    AgentEvent, AgentEventKind, DaemonRequest, DaemonResponse, Error, HumanControlAction,
    HumanRequestInfo, ImageFormat, PopupInfo, Result, WatchControl, WatchInput, WatchMessage,
};
use unbox_sys::{ShmReader, ShmWriter};

use crate::capture;

const MAX_WATCHERS: usize = 16;
const MAX_RECENT_EVENTS: usize = 64;
const REPLAY_EVENT_COUNT: usize = 12;
const MAX_PENDING_BYTES: usize = 2 * 1024 * 1024;
const MAX_EVENT_PENDING_BYTES: usize = 256 * 1024;
const STALL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_READ_BUF: usize = 32 * 1024;
const MAX_INPUTS_PER_POLL: usize = 128;
const MAX_CLIENT_WRITE_BUF: usize = 256 * 1024;
const MAX_CLIENT_CRITICAL_WRITE_BUF: usize = MAX_CLIENT_WRITE_BUF + 64 * 1024;
const SHM_SLOT_COUNT: usize = 4;
const SHM_SLOT_HEADER_BYTES: usize = 8;
const SHM_RETIRE_GRACE: Duration = Duration::from_secs(2);
const MAX_RETIRED_SHM_RINGS: usize = 2;

#[derive(Debug, Default)]
pub struct WatchPollResult {
    pub inputs: Vec<WatchInput>,
    pub human_action: Option<HumanControlAction>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FrameCacheKey {
    frame_gen: u64,
    out_w: u32,
    out_h: u32,
    quality: u8,
}

struct CachedWatchFrame {
    key: FrameCacheKey,
    data_base64: String,
}

struct WatchSubscriber {
    stream: UnixStream,
    read_buf: Vec<u8>,
    pending: Vec<u8>,
    write_offset: usize,
    stalled_since: Option<Instant>,
    min_interval: Duration,
    max_width: u32,
    max_height: u32,
    quality: u8,
    shm: bool,
    paused: bool,
    follow: bool,
    control_active: bool,
    sent_control_input: bool,
    last_sent_gen: u64,
    last_frame_at: Instant,
}

impl WatchSubscriber {
    fn new(
        stream: UnixStream,
        initial_read_buf: Vec<u8>,
        max_fps: u32,
        max_width: u32,
        max_height: u32,
        quality: u8,
        shm: bool,
    ) -> Self {
        let fps = max_fps.clamp(1, 60);
        let min_interval = Duration::from_secs_f64(1.0 / f64::from(fps));
        Self {
            stream,
            read_buf: initial_read_buf,
            pending: Vec::new(),
            write_offset: 0,
            stalled_since: None,
            min_interval,
            max_width,
            max_height,
            quality: quality.clamp(30, 95),
            shm,
            paused: false,
            follow: false,
            control_active: false,
            sent_control_input: false,
            last_sent_gen: 0,
            last_frame_at: Instant::now() - min_interval,
        }
    }

    fn pending_len(&self) -> usize {
        self.pending.len().saturating_sub(self.write_offset)
    }

    fn enqueue_line(&mut self, line: &[u8], limit: usize) -> bool {
        if self.pending_len() + line.len() > limit {
            return false;
        }
        if self.write_offset > 0 && self.write_offset == self.pending.len() {
            self.pending.clear();
            self.write_offset = 0;
        }
        self.pending.extend_from_slice(line);
        true
    }

    /// Attempt to flush pending bytes without blocking. Returns `false` if the
    /// subscriber disconnected or stalled past `STALL_TIMEOUT`.
    fn flush_nonblocking(&mut self) -> bool {
        while self.write_offset < self.pending.len() {
            match self.stream.write(&self.pending[self.write_offset..]) {
                Ok(0) => return false,
                Ok(n) => {
                    self.write_offset += n;
                    self.stalled_since = None;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    let since = self.stalled_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= STALL_TIMEOUT {
                        return false;
                    }
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        if self.write_offset == self.pending.len() {
            self.pending.clear();
            if self.pending.capacity() > 64 * 1024 {
                self.pending.shrink_to(64 * 1024);
            }
            self.write_offset = 0;
            self.stalled_since = None;
        } else if self.write_offset >= 64 * 1024 {
            self.pending.drain(..self.write_offset);
            self.write_offset = 0;
        }
        true
    }

    /// Read optional client control lines without blocking. Returns `false` if
    /// the peer closed the connection or errored. Always drains any complete
    /// buffered lines before returning `false` on EOF.
    fn poll_controls(&mut self, out: &mut WatchPollResult) -> bool {
        let mut closed = false;
        let mut overflowed = false;
        let mut chunk = [0u8; 4096];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(n) => {
                    if self.read_buf.len() + n > MAX_READ_BUF {
                        self.read_buf.clear();
                        overflowed = true;
                        break;
                    }
                    self.read_buf.extend_from_slice(&chunk[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }
        if overflowed {
            return false;
        }

        while let Some(pos) = self.read_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.read_buf.drain(..=pos).collect();
            if let Ok(ctrl) = serde_json::from_slice::<WatchControl>(&line) {
                self.apply_control(ctrl, out);
            }
        }
        !closed
    }

    fn apply_control(&mut self, ctrl: WatchControl, out: &mut WatchPollResult) {
        let mut needs_frame = false;
        if let Some(fps) = ctrl.max_fps {
            let fps = fps.clamp(1, 60);
            self.min_interval = Duration::from_secs_f64(1.0 / f64::from(fps));
        }
        if let Some(w) = ctrl.max_width
            && w != self.max_width
        {
            self.max_width = w;
            needs_frame = true;
        }
        if let Some(h) = ctrl.max_height
            && h != self.max_height
        {
            self.max_height = h;
            needs_frame = true;
        }
        if let Some(q) = ctrl.quality {
            let q = q.clamp(30, 95);
            if q != self.quality {
                self.quality = q;
                needs_frame = true;
            }
        }
        if let Some(paused) = ctrl.paused {
            if self.paused && !paused {
                needs_frame = true;
            }
            self.paused = paused;
        }
        if let Some(follow) = ctrl.follow {
            self.follow = follow;
        }
        if let Some(active) = ctrl.control_active {
            self.control_active = active;
        }
        if let Some(input) = ctrl.input {
            let is_release = matches!(
                input,
                WatchInput::ReleaseAll
                    | WatchInput::Key { pressed: false, .. }
                    | WatchInput::PointerButton { pressed: false, .. }
            );
            if let WatchInput::PointerMove { x, y } = input
                && let Some(WatchInput::PointerMove {
                    x: last_x,
                    y: last_y,
                }) = out.inputs.last_mut()
            {
                *last_x = x;
                *last_y = y;
                self.sent_control_input = true;
            } else if out.inputs.len() < MAX_INPUTS_PER_POLL || is_release {
                self.sent_control_input = !matches!(input, WatchInput::ReleaseAll);
                out.inputs.push(input);
            }
        }
        if let Some(action) = ctrl.human_action {
            out.human_action = Some(action);
        }
        if needs_frame {
            self.last_sent_gen = 0;
        }
    }

    fn is_due_for_frame(&self, frame_gen: u64) -> bool {
        !self.paused
            && self.pending_len() == 0
            && self.last_sent_gen != frame_gen
            && self.last_frame_at.elapsed() >= self.min_interval
    }
}

struct ShmFrameRing {
    path: PathBuf,
    writer: ShmWriter,
    slot_stride: usize,
    next_slot: usize,
    slot_seqs: [u64; SHM_SLOT_COUNT],
}

impl Drop for ShmFrameRing {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Manages active live-preview subscribers and recent agent event history.
#[derive(Default)]
pub struct WatchHub {
    subscribers: Vec<WatchSubscriber>,
    recent_events: VecDeque<AgentEvent>,
    next_event_seq: u64,
    last_pointer_xy: Option<[i32; 2]>,
    last_watch_rgba: Vec<u8>,
    last_watch_dims: (u32, u32),
    last_watch_gen: u64,
    last_changed_box: Option<[u32; 4]>,
    encoded_cache: Option<CachedWatchFrame>,
    shm_dir: Option<PathBuf>,
    shm_seq: u64,
    shm_ring: Option<ShmFrameRing>,
    retired_shm_rings: VecDeque<(ShmFrameRing, Instant)>,
    pending_release_all: bool,
}

impl WatchHub {
    pub fn set_shm_dir(&mut self, dir: PathBuf) {
        self.shm_dir = Some(dir);
    }

    pub fn has_subscribers(&self) -> bool {
        !self.subscribers.is_empty()
    }

    pub fn has_pending_release(&self) -> bool {
        self.pending_release_all
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }

    pub fn subscriber_fds(&self) -> Vec<BorrowedFd<'_>> {
        self.subscribers.iter().map(|s| s.stream.as_fd()).collect()
    }

    pub fn has_active_controller(&self) -> bool {
        self.subscribers.iter().any(|s| s.control_active)
    }

    pub fn has_pending_writes(&self) -> bool {
        self.subscribers.iter().any(|s| s.pending_len() > 0)
    }

    pub fn current_event_seq(&self) -> u64 {
        self.next_event_seq
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_subscriber(
        &mut self,
        stream: UnixStream,
        initial_read_buf: Vec<u8>,
        max_fps: u32,
        max_width: u32,
        max_height: u32,
        quality: u8,
        shm: bool,
        session_id: String,
        width: u32,
        height: u32,
        renderer: String,
        windows: usize,
        pointer: [i32; 2],
        frame_gen: u64,
        popups: Vec<PopupInfo>,
        pointer_constraint: Option<String>,
        human_request: Option<HumanRequestInfo>,
    ) -> Result<()> {
        if self.subscribers.len() >= MAX_WATCHERS {
            return Err(Error::Protocol(format!(
                "too many concurrent watchers (max {MAX_WATCHERS})"
            )));
        }
        stream
            .set_nonblocking(true)
            .map_err(|err| Error::Protocol(format!("watch set_nonblocking failed: {err}")))?;

        let use_shm = shm && self.shm_dir.is_some();
        let mut sub = WatchSubscriber::new(
            stream,
            initial_read_buf,
            max_fps,
            max_width,
            max_height,
            quality,
            use_shm,
        );

        let hello = WatchMessage::Hello {
            session_id,
            width,
            height,
            renderer,
            windows,
            pointer,
            frame_gen,
            event_seq: self.next_event_seq,
            popups: popups.clone(),
            pointer_constraint,
            human_request,
        };
        if let Some(line) = encode_watch_msg(&hello) {
            let _ = sub.enqueue_line(&line, MAX_PENDING_BYTES);
        }

        let start = self.recent_events.len().saturating_sub(REPLAY_EVENT_COUNT);
        for ev in self.recent_events.iter().skip(start) {
            let msg = WatchMessage::Event {
                event: ev.clone(),
                pointer,
                windows,
                popups: popups.clone(),
            };
            if let Some(line) = encode_watch_msg(&msg) {
                let _ = sub.enqueue_line(&line, MAX_PENDING_BYTES);
            }
        }

        // Always register the subscriber even if the initial flush fails (e.g.
        // EPIPE when a short-lived client already sent a control like `Resume`
        // and closed its socket), so `poll_and_drain` drains any buffered
        // control lines before evicting the closed peer.
        let _ = sub.flush_nonblocking();
        self.subscribers.push(sub);
        Ok(())
    }

    pub fn record_event(
        &mut self,
        ts_ms: u64,
        kind: AgentEventKind,
        pointer: [i32; 2],
        windows: usize,
        popups: &[PopupInfo],
    ) {
        if let AgentEventKind::PointerMove { x, y } = kind {
            if self.last_pointer_xy == Some([x, y]) {
                return;
            }
            self.last_pointer_xy = Some([x, y]);
        }

        self.next_event_seq = self.next_event_seq.wrapping_add(1).max(1);
        let is_motion = matches!(kind, AgentEventKind::PointerMove { .. });
        let event = AgentEvent {
            seq: self.next_event_seq,
            ts_ms,
            event: kind,
        };

        if !is_motion {
            if self.recent_events.len() >= MAX_RECENT_EVENTS {
                self.recent_events.pop_front();
            }
            self.recent_events.push_back(event.clone());
        }

        if self.subscribers.is_empty() {
            return;
        }

        let msg = WatchMessage::Event {
            event,
            pointer,
            windows,
            popups: popups.to_vec(),
        };
        let Some(line) = encode_watch_msg(&msg) else {
            return;
        };

        let mut need_release = false;
        self.subscribers.retain_mut(|sub| {
            if !sub.paused {
                let _ = sub.enqueue_line(&line, MAX_EVENT_PENDING_BYTES);
            }
            let alive = sub.flush_nonblocking();
            if !alive && (sub.sent_control_input || sub.control_active) {
                need_release = true;
            }
            alive
        });
        if need_release {
            self.pending_release_all = true;
        }
        self.cleanup_after_subscriber_change();
    }

    /// Process incoming watcher controls and flush pending writes.
    /// Returns any bounded `[CONTROL]` input events and `request_human` actions;
    /// automatically emits `WatchInput::ReleaseAll` if an interactive watcher disconnects.
    pub fn poll_and_drain(&mut self) -> WatchPollResult {
        let mut out = WatchPollResult::default();
        self.prune_retired_shm_rings();
        let mut need_release = std::mem::take(&mut self.pending_release_all);
        if !self.subscribers.is_empty() {
            self.subscribers.retain_mut(|sub| {
                let alive = sub.poll_controls(&mut out) && sub.flush_nonblocking();
                if !alive && (sub.sent_control_input || sub.control_active) {
                    need_release = true;
                }
                alive
            });
            self.cleanup_after_subscriber_change();
        }
        if need_release {
            out.inputs.push(WatchInput::ReleaseAll);
        }
        out
    }

    pub fn broadcast_human_request(
        &mut self,
        active: bool,
        reason: Option<String>,
        timeout_ms: Option<u64>,
    ) {
        if self.subscribers.is_empty() {
            return;
        }
        let msg = WatchMessage::HumanRequest {
            active,
            reason,
            timeout_ms,
        };
        let Some(line) = encode_watch_msg(&msg) else {
            return;
        };
        let mut need_release = false;
        self.subscribers.retain_mut(|sub| {
            let _ = sub.enqueue_line(&line, MAX_EVENT_PENDING_BYTES);
            let alive = sub.flush_nonblocking();
            if !alive && (sub.sent_control_input || sub.control_active) {
                need_release = true;
            }
            alive
        });
        if need_release {
            self.pending_release_all = true;
        }
        self.cleanup_after_subscriber_change();
    }

    pub fn broadcast_pointer_constraint(&mut self, constraint: Option<String>) {
        if self.subscribers.is_empty() {
            return;
        }
        let msg = WatchMessage::PointerConstraint { constraint };
        let Some(line) = encode_watch_msg(&msg) else {
            return;
        };
        let mut need_release = false;
        self.subscribers.retain_mut(|sub| {
            let _ = sub.enqueue_line(&line, MAX_EVENT_PENDING_BYTES);
            let alive = sub.flush_nonblocking();
            if !alive && (sub.sent_control_input || sub.control_active) {
                need_release = true;
            }
            alive
        });
        if need_release {
            self.pending_release_all = true;
        }
        self.cleanup_after_subscriber_change();
    }

    fn cleanup_after_subscriber_change(&mut self) {
        if self.subscribers.is_empty() {
            self.cleanup_idle_buffers();
        } else if !self.subscribers.iter().any(|s| s.shm) {
            self.shm_ring = None;
            self.retired_shm_rings.clear();
        }
    }

    fn prune_retired_shm_rings(&mut self) {
        while let Some((_, retired_at)) = self.retired_shm_rings.front() {
            if retired_at.elapsed() >= SHM_RETIRE_GRACE {
                self.retired_shm_rings.pop_front();
            } else {
                break;
            }
        }
    }

    fn cleanup_idle_buffers(&mut self) {
        self.shm_ring = None;
        self.retired_shm_rings.clear();
        self.encoded_cache = None;
        self.last_watch_rgba = Vec::new();
        self.last_watch_dims = (0, 0);
        self.last_watch_gen = 0;
        self.last_changed_box = None;
    }

    /// Returns `true` if at least one active subscriber needs a frame for `frame_gen`.
    pub fn any_due_for_frame(&self, frame_gen: u64) -> bool {
        self.subscribers
            .iter()
            .any(|sub| sub.is_due_for_frame(frame_gen))
    }

    /// Push encoded frames to every due subscriber using the already-rendered
    /// RGBA screen buffer. Performs zero work when no subscriber is due.
    #[allow(clippy::too_many_arguments)]
    pub fn push_frames(
        &mut self,
        rgba: &[u8],
        src_w: u32,
        src_h: u32,
        frame_gen: u64,
        pointer: [i32; 2],
        windows: usize,
        renderer: &str,
        popups: &[PopupInfo],
        pointer_constraint: Option<&str>,
    ) {
        if !self.any_due_for_frame(frame_gen) {
            return;
        }

        // Only compute the 3.7 MB full-frame pixel diff when at least one due
        // subscriber has Skydive follow-cam enabled, avoiding ~110 MB/s of
        // wasted RAM bandwidth during high-FPS video playback.
        let need_diff = self
            .subscribers
            .iter()
            .any(|s| s.follow && s.is_due_for_frame(frame_gen));
        if need_diff && self.last_watch_gen != frame_gen {
            let changed = if self.last_watch_dims == (src_w, src_h)
                && self.last_watch_rgba.len() == rgba.len()
            {
                capture::diff_rgba_bbox(&self.last_watch_rgba, rgba, src_w, src_h)
            } else {
                None
            };
            self.last_watch_rgba.clear();
            self.last_watch_rgba.extend_from_slice(rgba);
            self.last_watch_dims = (src_w, src_h);
            self.last_watch_gen = frame_gen;
            self.last_changed_box = changed;
        } else if !need_diff {
            self.last_changed_box = None;
            if !self.subscribers.iter().any(|s| s.follow) && !self.last_watch_rgba.is_empty() {
                self.last_watch_rgba = Vec::new();
                self.last_watch_dims = (0, 0);
                self.last_watch_gen = 0;
            }
        }

        let changed_box = if need_diff {
            self.last_changed_box
        } else {
            None
        };
        let now = Instant::now();

        // Write raw RGBA once into our double-buffered host-only SHM ring when
        // any due subscriber opted into zero-copy SHM streaming (zero JPEG/base64).
        let need_shm = self
            .subscribers
            .iter()
            .any(|s| s.shm && s.is_due_for_frame(frame_gen));
        let shm_published = if need_shm {
            self.publish_shm_slot(rgba)
        } else {
            None
        };

        let mut dead = Vec::new();
        for (idx, sub) in self.subscribers.iter_mut().enumerate() {
            if !sub.is_due_for_frame(frame_gen) {
                continue;
            }
            if sub.shm
                && let Some((ref shm_path, slot_offset, byte_len)) = shm_published
            {
                let msg = WatchMessage::ShmFrame {
                    frame_gen,
                    width: src_w,
                    height: src_h,
                    src_width: src_w,
                    src_height: src_h,
                    pointer,
                    windows,
                    renderer: renderer.to_string(),
                    popups: popups.to_vec(),
                    changed_box,
                    pointer_constraint: pointer_constraint.map(str::to_string),
                    shm_path: shm_path.clone(),
                    slot_offset,
                    byte_len,
                };
                if let Some(line) = encode_watch_msg(&msg) {
                    if sub.enqueue_line(&line, MAX_PENDING_BYTES)
                        || (sub.pending_len() == 0 && line.len() > MAX_PENDING_BYTES)
                    {
                        sub.last_sent_gen = frame_gen;
                        sub.last_frame_at = now;
                    }
                    if !sub.flush_nonblocking() {
                        dead.push(idx);
                    }
                }
                continue;
            }

            let (out_w, out_h) = fit_dimensions(src_w, src_h, sub.max_width, sub.max_height);
            let cache_key = FrameCacheKey {
                frame_gen,
                out_w,
                out_h,
                quality: sub.quality,
            };

            let data_base64 = if let Some(ref cached) = self.encoded_cache
                && cached.key == cache_key
            {
                cached.data_base64.clone()
            } else {
                let Ok(b64) = encode_watch_jpeg_b64(rgba, src_w, src_h, out_w, out_h, sub.quality)
                else {
                    continue;
                };
                self.encoded_cache = Some(CachedWatchFrame {
                    key: cache_key,
                    data_base64: b64.clone(),
                });
                b64
            };

            let msg = WatchMessage::Frame {
                frame_gen,
                width: out_w,
                height: out_h,
                src_width: src_w,
                src_height: src_h,
                pointer,
                windows,
                renderer: renderer.to_string(),
                popups: popups.to_vec(),
                changed_box,
                pointer_constraint: pointer_constraint.map(str::to_string),
                format: ImageFormat::Jpeg,
                data_base64,
            };
            if let Some(line) = encode_watch_msg(&msg) {
                if sub.enqueue_line(&line, MAX_PENDING_BYTES)
                    || (sub.pending_len() == 0 && line.len() > MAX_PENDING_BYTES)
                {
                    sub.last_sent_gen = frame_gen;
                    sub.last_frame_at = now;
                }
                if !sub.flush_nonblocking() {
                    dead.push(idx);
                }
            }
        }
        for idx in dead.into_iter().rev() {
            let sub = self.subscribers.remove(idx);
            if sub.sent_control_input || sub.control_active {
                self.pending_release_all = true;
            }
        }
        self.cleanup_after_subscriber_change();
    }

    fn publish_shm_slot(&mut self, rgba: &[u8]) -> Option<(String, usize, usize)> {
        self.prune_retired_shm_rings();
        let dir = self.shm_dir.as_ref()?;
        let byte_len = rgba.len();
        if byte_len == 0 {
            return None;
        }
        // Reserve an 8-byte atomic seqlock header at the start of each page-aligned
        // slot so readers verify generation consistency before and after copying.
        let needed_stride = byte_len
            .checked_add(SHM_SLOT_HEADER_BYTES)?
            .div_ceil(4096)
            .checked_mul(4096)?;
        let need_new_ring = self
            .shm_ring
            .as_ref()
            .is_none_or(|r| r.slot_stride < needed_stride);
        if need_new_ring {
            self.shm_seq = self.shm_seq.wrapping_add(1);
            let path = dir.join(format!("watch-fb-{}.shm", self.shm_seq));
            let total_len = needed_stride.checked_mul(SHM_SLOT_COUNT)?;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
                .ok()?;
            file.set_len(total_len as u64).ok()?;
            let writer = ShmWriter::map(&file, total_len).ok()?;
            let new_ring = ShmFrameRing {
                path,
                writer,
                slot_stride: needed_stride,
                next_slot: 0,
                slot_seqs: [0; SHM_SLOT_COUNT],
            };
            if let Some(old_ring) = self.shm_ring.replace(new_ring) {
                while self.retired_shm_rings.len() >= MAX_RETIRED_SHM_RINGS {
                    self.retired_shm_rings.pop_front();
                }
                self.retired_shm_rings.push_back((old_ring, Instant::now()));
            }
        }
        let ring = self.shm_ring.as_mut()?;
        let slot = ring.next_slot % SHM_SLOT_COUNT;
        let header_offset = slot.checked_mul(ring.slot_stride)?;
        let payload_offset = header_offset.checked_add(SHM_SLOT_HEADER_BYTES)?;
        let odd_seq = ring.slot_seqs[slot].wrapping_add(1) | 1;
        let even_seq = odd_seq.wrapping_add(1);
        let even_seq = if even_seq == 0 { 2 } else { even_seq };
        if !ring
            .writer
            .write_bytes(header_offset, &odd_seq.to_le_bytes())
        {
            return None;
        }
        if !ring.writer.write_bytes(payload_offset, rgba) {
            return None;
        }
        if !ring
            .writer
            .write_bytes(header_offset, &even_seq.to_le_bytes())
        {
            return None;
        }
        ring.slot_seqs[slot] = even_seq;
        ring.next_slot = (slot + 1) % SHM_SLOT_COUNT;
        Some((ring.path.display().to_string(), payload_offset, byte_len))
    }

    pub fn broadcast_shutdown(&mut self) {
        if self.subscribers.is_empty() {
            return;
        }
        if let Some(line) = encode_watch_msg(&WatchMessage::Shutdown) {
            for sub in &mut self.subscribers {
                let _ = sub.enqueue_line(&line, MAX_PENDING_BYTES);
                let _ = sub.flush_nonblocking();
            }
        }
        self.subscribers.clear();
        self.cleanup_idle_buffers();
    }
}

fn encode_watch_msg(msg: &WatchMessage) -> Option<Vec<u8>> {
    let mut bytes = serde_json::to_vec(msg).ok()?;
    bytes.push(b'\n');
    Some(bytes)
}

pub fn fit_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (src_w.max(1), src_h.max(1));
    }
    let lim_w = if max_w == 0 { src_w } else { max_w.min(src_w) };
    let lim_h = if max_h == 0 { src_h } else { max_h.min(src_h) };
    if lim_w >= src_w && lim_h >= src_h {
        return (src_w, src_h);
    }
    let sx = f64::from(lim_w) / f64::from(src_w);
    let sy = f64::from(lim_h) / f64::from(src_h);
    let scale = sx.min(sy);
    let out_w = (f64::from(src_w) * scale).round().max(1.0) as u32;
    let out_h = (f64::from(src_h) * scale).round().max(1.0) as u32;
    (out_w.min(src_w), out_h.min(src_h))
}

fn encode_watch_jpeg_b64(
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    quality: u8,
) -> Result<String> {
    let pixels = (out_w as usize)
        .checked_mul(out_h as usize)
        .ok_or_else(|| Error::Protocol("watch framebuffer size overflow".into()))?;
    let rgb_len = pixels
        .checked_mul(3)
        .ok_or_else(|| Error::Protocol("watch framebuffer size overflow".into()))?;
    let mut rgb = Vec::with_capacity(rgb_len);
    if out_w == src_w && out_h == src_h {
        let src_bytes = pixels
            .checked_mul(4)
            .ok_or_else(|| Error::Protocol("watch framebuffer size overflow".into()))?;
        if rgba.len() < src_bytes {
            return Err(Error::Protocol("watch framebuffer size mismatch".into()));
        }
        for px in rgba[..src_bytes].as_chunks::<4>().0 {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }
    } else {
        // Single-pass fixed-point 16.16 RGBA->RGB downscale (zero intermediate
        // 3.7 MB RgbaImage copy/resize allocation).
        let sw = src_w as usize;
        let sh = src_h as usize;
        let ow = out_w as usize;
        let oh = out_h as usize;
        let src_bytes = sw
            .checked_mul(sh)
            .and_then(|p| p.checked_mul(4))
            .ok_or_else(|| Error::Protocol("watch framebuffer size overflow".into()))?;
        if sw == 0 || sh == 0 || ow == 0 || oh == 0 || rgba.len() < src_bytes {
            return Err(Error::Protocol("watch framebuffer size mismatch".into()));
        }
        let step_x = ((sw as u64) << 16) / (ow as u64);
        let step_y = ((sh as u64) << 16) / (oh as u64);
        let src_stride = sw * 4;
        for y in 0..oh {
            let sy = (((y as u64) * step_y + (step_y >> 1)) >> 16).min((sh - 1) as u64) as usize;
            let row = &rgba[sy * src_stride..(sy + 1) * src_stride];
            let mut x_fp = step_x >> 1;
            for _ in 0..ow {
                let sx = (x_fp >> 16).min((sw - 1) as u64) as usize;
                let off = sx * 4;
                rgb.push(row[off]);
                rgb.push(row[off + 1]);
                rgb.push(row[off + 2]);
                x_fp += step_x;
            }
        }
    }
    let mut out = Cursor::new(Vec::with_capacity((pixels / 4).max(4096)));
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality.clamp(30, 95));
    encoder
        .encode(&rgb, out_w, out_h, ExtendedColorType::Rgb8)
        .map_err(|err| Error::Protocol(format!("watch jpeg encode failed: {err}")))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(out.into_inner()))
}

/// Non-blocking client handle for consuming a daemon `Subscribe` stream.
pub struct WatchClient {
    stream: UnixStream,
    read_buf: Vec<u8>,
    pending_write: Vec<u8>,
    write_offset: usize,
    sock: PathBuf,
    shm_cache: Option<(PathBuf, ShmReader)>,
    shm_hdr_buf: Vec<u8>,
}

impl WatchClient {
    pub fn connect(
        sock: &Path,
        max_fps: u32,
        max_width: u32,
        max_height: u32,
        quality: u8,
    ) -> Result<Self> {
        Self::connect_with_shm(sock, max_fps, max_width, max_height, quality, false)
    }

    pub fn connect_with_shm(
        sock: &Path,
        max_fps: u32,
        max_width: u32,
        max_height: u32,
        quality: u8,
        shm: bool,
    ) -> Result<Self> {
        let stream = UnixStream::connect(sock).map_err(|source| Error::Io {
            path: sock.to_path_buf(),
            source,
        })?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|source| Error::Io {
                path: sock.to_path_buf(),
                source,
            })?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|source| Error::Io {
                path: sock.to_path_buf(),
                source,
            })?;

        let req = DaemonRequest::Subscribe {
            max_fps: max_fps.clamp(1, 60),
            max_width,
            max_height,
            quality: quality.clamp(30, 95),
            shm,
        };
        let mut payload = serde_json::to_vec(&req)
            .map_err(|err| Error::Protocol(format!("encode subscribe request: {err}")))?;
        payload.push(b'\n');

        let mut reader = BufReader::new(stream);
        reader
            .get_mut()
            .write_all(&payload)
            .map_err(|source| Error::Io {
                path: sock.to_path_buf(),
                source,
            })?;
        reader.get_mut().flush().map_err(|source| Error::Io {
            path: sock.to_path_buf(),
            source,
        })?;

        let mut ack_line = String::new();
        let n = reader
            .read_line(&mut ack_line)
            .map_err(|source| Error::Io {
                path: sock.to_path_buf(),
                source,
            })?;
        if n == 0 {
            return Err(Error::NoSession(
                "daemon closed watch stream before handshake".into(),
            ));
        }
        let resp: DaemonResponse = serde_json::from_str(&ack_line)
            .map_err(|err| Error::Protocol(format!("decode subscribe ack: {err}")))?;
        match resp {
            DaemonResponse::Ok { .. } => {}
            DaemonResponse::Err { code, message, .. } => {
                return Err(Error::Protocol(format!("{code}: {message}")));
            }
            _ => {
                return Err(Error::Protocol(
                    "unexpected response to subscribe request".into(),
                ));
            }
        }

        let read_buf = reader.buffer().to_vec();
        let stream = reader.into_inner();
        stream.set_read_timeout(None).ok();
        stream.set_write_timeout(None).ok();
        stream.set_nonblocking(true).map_err(|source| Error::Io {
            path: sock.to_path_buf(),
            source,
        })?;

        Ok(Self {
            stream,
            read_buf,
            pending_write: Vec::new(),
            write_offset: 0,
            sock: sock.to_path_buf(),
            shm_cache: None,
            shm_hdr_buf: Vec::with_capacity(SHM_SLOT_HEADER_BYTES),
        })
    }

    /// Read a zero-copy shared-memory frame slot published by `WatchHub` into
    /// a reusable RGBA byte buffer (no syscalls after initial mmap). Verifies
    /// the per-slot seqlock generation before and after copying to reject torn
    /// reads cleanly.
    pub fn read_shm_frame(
        &mut self,
        shm_path: &str,
        slot_offset: usize,
        byte_len: usize,
        dst: &mut Vec<u8>,
    ) -> bool {
        let Some(end) = slot_offset.checked_add(byte_len) else {
            return false;
        };
        let Some(header_offset) = slot_offset.checked_sub(SHM_SLOT_HEADER_BYTES) else {
            return false;
        };
        let path = Path::new(shm_path);
        let need_open = self.shm_cache.as_ref().is_none_or(|(cached_path, reader)| {
            cached_path.as_path() != path || end > reader.len()
        });
        if need_open {
            let Ok(file) = fs::File::open(path) else {
                return false;
            };
            let Ok(meta) = file.metadata() else {
                return false;
            };
            let Ok(len) = usize::try_from(meta.len()) else {
                return false;
            };
            if end > len {
                return false;
            }
            let Ok(reader) = ShmReader::map(&file, len) else {
                return false;
            };
            self.shm_cache = Some((path.to_path_buf(), reader));
        }
        let Some((_, reader)) = self.shm_cache.as_ref() else {
            return false;
        };
        for _ in 0..3 {
            if !reader.read_into(header_offset, SHM_SLOT_HEADER_BYTES, &mut self.shm_hdr_buf)
                || self.shm_hdr_buf.len() != SHM_SLOT_HEADER_BYTES
            {
                return false;
            }
            let seq_before = u64::from_le_bytes([
                self.shm_hdr_buf[0],
                self.shm_hdr_buf[1],
                self.shm_hdr_buf[2],
                self.shm_hdr_buf[3],
                self.shm_hdr_buf[4],
                self.shm_hdr_buf[5],
                self.shm_hdr_buf[6],
                self.shm_hdr_buf[7],
            ]);
            if seq_before == 0 || (seq_before & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            if !reader.read_into(slot_offset, byte_len, dst) {
                return false;
            }
            if !reader.read_into(header_offset, SHM_SLOT_HEADER_BYTES, &mut self.shm_hdr_buf)
                || self.shm_hdr_buf.len() != SHM_SLOT_HEADER_BYTES
            {
                return false;
            }
            let seq_after = u64::from_le_bytes([
                self.shm_hdr_buf[0],
                self.shm_hdr_buf[1],
                self.shm_hdr_buf[2],
                self.shm_hdr_buf[3],
                self.shm_hdr_buf[4],
                self.shm_hdr_buf[5],
                self.shm_hdr_buf[6],
                self.shm_hdr_buf[7],
            ]);
            if seq_before == seq_after {
                return true;
            }
            std::hint::spin_loop();
        }
        false
    }

    fn flush_pending_writes(&mut self) -> Result<()> {
        while self.write_offset < self.pending_write.len() {
            match self.stream.write(&self.pending_write[self.write_offset..]) {
                Ok(0) => {
                    return Err(Error::NoSession("watched session disconnected".into()));
                }
                Ok(n) => {
                    self.write_offset += n;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(Error::Io {
                        path: self.sock.clone(),
                        source,
                    });
                }
            }
        }
        if self.write_offset == self.pending_write.len() {
            self.pending_write.clear();
            self.write_offset = 0;
            if self.pending_write.capacity() > 64 * 1024 {
                self.pending_write.shrink_to(64 * 1024);
            }
        } else if self.write_offset >= 64 * 1024 {
            self.pending_write.drain(..self.write_offset);
            self.write_offset = 0;
        }
        Ok(())
    }

    pub fn send_control(&mut self, ctrl: &WatchControl) -> Result<()> {
        self.flush_pending_writes()?;
        let mut bytes = serde_json::to_vec(ctrl)
            .map_err(|err| Error::Protocol(format!("encode watch control: {err}")))?;
        bytes.push(b'\n');

        let pending = self.pending_write.len().saturating_sub(self.write_offset);
        let is_droppable_motion = ctrl.control_active.is_none()
            && ctrl.human_action.is_none()
            && ctrl.paused.is_none()
            && ctrl.follow.is_none()
            && ctrl.max_fps.is_none()
            && ctrl.max_width.is_none()
            && ctrl.max_height.is_none()
            && ctrl.quality.is_none()
            && matches!(
                ctrl.input,
                Some(WatchInput::PointerMove { .. } | WatchInput::PointerRelative { .. })
            );
        let cap = if is_droppable_motion {
            MAX_CLIENT_WRITE_BUF
        } else {
            MAX_CLIENT_CRITICAL_WRITE_BUF
        };
        if pending.saturating_add(bytes.len()) > cap {
            return Ok(());
        }
        self.pending_write.extend_from_slice(&bytes);
        self.flush_pending_writes()
    }

    /// Drain all currently available `WatchMessage` frames/events without blocking.
    /// Returns `Err(Error::NoSession(_))` when the daemon disconnects.
    pub fn drain_messages(&mut self) -> Result<Vec<WatchMessage>> {
        let _ = self.flush_pending_writes();
        let mut chunk = [0u8; 65536];
        let mut closed = false;
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(n) => {
                    self.read_buf.extend_from_slice(&chunk[..n]);
                    if self.read_buf.len() > 8 * 1024 * 1024 {
                        return Err(Error::Protocol("watch stream buffer overflow".into()));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }

        let mut out = Vec::new();
        let mut start = 0usize;
        while let Some(rel_pos) = self.read_buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel_pos;
            let line = &self.read_buf[start..end];
            start = end + 1;
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            if let Ok(msg) = serde_json::from_slice::<WatchMessage>(line) {
                out.push(msg);
            }
        }
        if start > 0 {
            self.read_buf.drain(..start);
            if self.read_buf.is_empty() && self.read_buf.capacity() > 256 * 1024 {
                self.read_buf.shrink_to(65536);
            }
        }

        if closed && out.is_empty() {
            return Err(Error::NoSession("watched session disconnected".into()));
        }
        Ok(out)
    }
}

impl AsFd for WatchClient {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_dimensions_preserves_aspect_and_never_upscales() {
        assert_eq!(fit_dimensions(1280, 720, 0, 0), (1280, 720));
        assert_eq!(fit_dimensions(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(fit_dimensions(1280, 720, 640, 640), (640, 360));
        assert_eq!(fit_dimensions(1280, 720, 1280, 360), (640, 360));
    }

    #[test]
    fn watch_hub_skips_frame_when_generation_unchanged_and_pushes_on_bump() {
        let (server, client) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();

        let mut hub = WatchHub::default();
        hub.add_subscriber(
            server,
            Vec::new(),
            60,
            320,
            240,
            75,
            false,
            "s-unit".into(),
            16,
            16,
            "pixman".into(),
            0,
            [8, 8],
            1,
            Vec::new(),
            None,
            None,
        )
        .unwrap();

        let rgba = vec![42u8; 16 * 16 * 4];
        assert!(hub.any_due_for_frame(1));
        hub.push_frames(&rgba, 16, 16, 1, [8, 8], 0, "pixman", &[], None);
        // Same generation must NOT trigger another encode/send
        assert!(!hub.any_due_for_frame(1));

        // Bumping generation marks subscriber due once min_interval passes
        std::thread::sleep(Duration::from_millis(20));
        assert!(hub.any_due_for_frame(2));

        // Verify client received Hello + Frame cleanly
        let mut buf = Vec::new();
        let mut reader = client;
        let _ = reader.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        let msgs: Vec<WatchMessage> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(matches!(msgs.first(), Some(WatchMessage::Hello { .. })));
        assert!(
            msgs.iter()
                .any(|m| matches!(m, WatchMessage::Frame { frame_gen: 1, .. }))
        );
    }

    #[test]
    fn watch_hub_shm_ring_publishes_zero_copy_frames() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("unbox-watch-shm-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        let (server, mut client_stream) = UnixStream::pair().unwrap();
        client_stream.set_nonblocking(true).unwrap();

        let mut hub = WatchHub::default();
        hub.set_shm_dir(dir.clone());
        hub.add_subscriber(
            server,
            Vec::new(),
            60,
            1280,
            720,
            70,
            true,
            "s-shm".into(),
            8,
            4,
            "gles".into(),
            1,
            [4, 2],
            1,
            Vec::new(),
            None,
            None,
        )
        .unwrap();

        let rgba: Vec<u8> = (0..(8 * 4 * 4)).map(|i| (i % 255) as u8).collect();
        hub.push_frames(&rgba, 8, 4, 1, [4, 2], 1, "gles", &[], None);

        let mut buf = Vec::new();
        let _ = client_stream.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        let shm_msg = text
            .lines()
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_str::<WatchMessage>(l).ok())
            .find_map(|m| match m {
                WatchMessage::ShmFrame {
                    shm_path,
                    slot_offset,
                    byte_len,
                    ..
                } => Some((shm_path, slot_offset, byte_len)),
                _ => None,
            })
            .expect("expected ShmFrame notification");

        let file = fs::File::open(&shm_msg.0).unwrap();
        let meta_len = file.metadata().unwrap().len() as usize;
        let reader = ShmReader::map(&file, meta_len).unwrap();
        let mut read_back = Vec::new();
        assert!(reader.read_into(shm_msg.1, shm_msg.2, &mut read_back));
        assert_eq!(read_back, rgba);

        drop(reader);
        drop(hub);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_hub_releases_shm_ring_when_last_subscriber_disconnects() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "unbox-watch-shm-cleanup-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();

        let (server, client_stream) = UnixStream::pair().unwrap();
        let mut hub = WatchHub::default();
        hub.set_shm_dir(dir.clone());
        hub.add_subscriber(
            server,
            Vec::new(),
            60,
            1280,
            720,
            70,
            true,
            "s-shm-clean".into(),
            8,
            4,
            "gles".into(),
            1,
            [4, 2],
            1,
            Vec::new(),
            None,
            None,
        )
        .unwrap();

        let rgba = vec![128u8; 8 * 4 * 4];
        hub.push_frames(&rgba, 8, 4, 1, [4, 2], 1, "gles", &[], None);
        let shm_path = hub
            .shm_ring
            .as_ref()
            .expect("shm ring created")
            .path
            .clone();
        assert!(shm_path.exists());

        // Close client end and poll hub -> subscriber drops and SHM file is unlinked.
        drop(client_stream);
        hub.poll_and_drain();
        assert!(!hub.has_subscribers());
        assert!(hub.shm_ring.is_none());
        assert!(!shm_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_hub_forwards_control_inputs_human_actions_and_releases_on_disconnect() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let mut hub = WatchHub::default();
        hub.add_subscriber(
            server,
            Vec::new(),
            30,
            640,
            360,
            70,
            false,
            "s-ctrl".into(),
            640,
            360,
            "pixman".into(),
            1,
            [10, 10],
            1,
            Vec::new(),
            None,
            Some(HumanRequestInfo {
                reason: "Solve login".into(),
                timeout_ms: 60_000,
                elapsed_ms: 100,
            }),
        )
        .unwrap();

        let ctrl1 = WatchControl {
            control_active: Some(true),
            input: Some(WatchInput::PointerMove { x: 120, y: 80 }),
            ..Default::default()
        };
        let ctrl2 = WatchControl {
            human_action: Some(HumanControlAction::Resume),
            ..Default::default()
        };
        let mut payload = serde_json::to_vec(&ctrl1).unwrap();
        payload.push(b'\n');
        payload.extend_from_slice(&serde_json::to_vec(&ctrl2).unwrap());
        payload.push(b'\n');
        client.write_all(&payload).unwrap();

        let polled = hub.poll_and_drain();
        assert!(hub.has_active_controller());
        assert_eq!(polled.inputs.len(), 1);
        assert!(matches!(
            polled.inputs[0],
            WatchInput::PointerMove { x: 120, y: 80 }
        ));
        assert_eq!(polled.human_action, Some(HumanControlAction::Resume));

        // Disconnecting an interactive subscriber clears control_active and emits ReleaseAll.
        drop(client);
        let after_drop = hub.poll_and_drain();
        assert!(!hub.has_active_controller());
        assert!(
            after_drop
                .inputs
                .iter()
                .any(|i| matches!(i, WatchInput::ReleaseAll)),
            "expected automatic ReleaseAll on interactive disconnect, got {:?}",
            after_drop.inputs
        );
    }

    #[test]
    fn interactive_disconnect_during_event_or_frame_push_still_emits_release_all() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let mut hub = WatchHub::default();
        hub.add_subscriber(
            server,
            Vec::new(),
            60,
            320,
            240,
            70,
            false,
            "s-evict".into(),
            16,
            16,
            "pixman".into(),
            1,
            [4, 4],
            1,
            Vec::new(),
            None,
            None,
        )
        .unwrap();

        let ctrl = WatchControl {
            control_active: Some(true),
            input: Some(WatchInput::Key {
                key: "w".into(),
                pressed: true,
            }),
            ..Default::default()
        };
        let mut line = serde_json::to_vec(&ctrl).unwrap();
        line.push(b'\n');
        client.write_all(&line).unwrap();
        let _ = hub.poll_and_drain();
        assert!(hub.has_active_controller());

        // Drop peer before record_event so eviction happens outside poll_and_drain.
        drop(client);
        hub.record_event(
            10,
            AgentEventKind::Key {
                action: "key".into(),
                label: "w".into(),
            },
            [4, 4],
            1,
            &[],
        );
        assert!(!hub.has_subscribers());
        assert!(hub.has_pending_release());

        let drained = hub.poll_and_drain();
        assert!(!hub.has_pending_release());
        assert!(
            drained
                .inputs
                .iter()
                .any(|i| matches!(i, WatchInput::ReleaseAll))
        );
    }

    #[test]
    fn shm_seqlock_rejects_torn_writes_defers_unlink_on_resize_and_cleans_up_when_shm_leaves() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "unbox-watch-shm-seqlock-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();

        let (srv_shm, mut cli_shm) = UnixStream::pair().unwrap();
        cli_shm.set_nonblocking(true).unwrap();
        let (srv_jpeg, _cli_jpeg) = UnixStream::pair().unwrap();

        let mut hub = WatchHub::default();
        hub.set_shm_dir(dir.clone());
        hub.add_subscriber(
            srv_shm,
            Vec::new(),
            60,
            1280,
            720,
            70,
            true,
            "s-seqlock".into(),
            8,
            4,
            "gles".into(),
            1,
            [0, 0],
            1,
            Vec::new(),
            None,
            None,
        )
        .unwrap();
        hub.add_subscriber(
            srv_jpeg,
            Vec::new(),
            60,
            320,
            240,
            70,
            false,
            "s-seqlock".into(),
            8,
            4,
            "gles".into(),
            1,
            [0, 0],
            1,
            Vec::new(),
            None,
            None,
        )
        .unwrap();

        let small_rgba = vec![0x5Au8; 8 * 4 * 4];
        hub.push_frames(&small_rgba, 8, 4, 1, [0, 0], 1, "gles", &[], None);
        let first_path = hub.shm_ring.as_ref().unwrap().path.clone();

        // Trigger resize requiring a larger stride (> 4096 bytes).
        std::thread::sleep(Duration::from_millis(20));
        let large_rgba = vec![0xA5u8; 64 * 32 * 4];
        hub.push_frames(&large_rgba, 64, 32, 2, [0, 0], 1, "gles", &[], None);
        let second_path = hub.shm_ring.as_ref().unwrap().path.clone();
        assert_ne!(first_path, second_path);
        // Old ring file must remain openable during the grace window for in-flight messages.
        assert!(first_path.exists());

        // Read both frames via WatchClient::read_shm_frame.
        let mut raw = Vec::new();
        let _ = cli_shm.read_to_end(&mut raw);
        let msgs: Vec<WatchMessage> = String::from_utf8_lossy(&raw)
            .lines()
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let shm_frames: Vec<_> = msgs
            .iter()
            .filter_map(|m| match m {
                WatchMessage::ShmFrame {
                    shm_path,
                    slot_offset,
                    byte_len,
                    ..
                } => Some((shm_path.clone(), *slot_offset, *byte_len)),
                _ => None,
            })
            .collect();
        assert_eq!(shm_frames.len(), 2);

        let (dummy_a, _dummy_b) = UnixStream::pair().unwrap();
        let mut wclient = WatchClient {
            stream: dummy_a,
            read_buf: Vec::new(),
            pending_write: Vec::new(),
            write_offset: 0,
            sock: PathBuf::new(),
            shm_cache: None,
            shm_hdr_buf: Vec::new(),
        };
        let mut out = Vec::new();
        assert!(wclient.read_shm_frame(
            &shm_frames[0].0,
            shm_frames[0].1,
            shm_frames[0].2,
            &mut out
        ));
        assert_eq!(out, small_rgba);
        assert!(wclient.read_shm_frame(
            &shm_frames[1].0,
            shm_frames[1].1,
            shm_frames[1].2,
            &mut out
        ));
        assert_eq!(out, large_rgba);

        // Simulate an in-progress torn write (odd seqlock) and verify read_shm_frame rejects it.
        let ring = hub.shm_ring.as_ref().unwrap();
        let hdr_off = shm_frames[1].1 - SHM_SLOT_HEADER_BYTES;
        assert!(ring.writer.write_bytes(hdr_off, &3u64.to_le_bytes()));
        assert!(!wclient.read_shm_frame(
            &shm_frames[1].0,
            shm_frames[1].1,
            shm_frames[1].2,
            &mut out
        ));

        // Dropping the last SHM subscriber releases shm_ring even while JPEG subscriber remains.
        drop(cli_shm);
        let _ = hub.poll_and_drain();
        assert_eq!(hub.subscriber_count(), 1);
        assert!(hub.shm_ring.is_none());
        assert!(!first_path.exists());
        assert!(!second_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_controls_drains_eof_lines_and_preserves_releases_past_cap() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let mut hub = WatchHub::default();
        hub.add_subscriber(
            server,
            Vec::new(),
            30,
            320,
            240,
            70,
            false,
            "s-eof".into(),
            320,
            240,
            "pixman".into(),
            1,
            [0, 0],
            1,
            Vec::new(),
            None,
            None,
        )
        .unwrap();

        // Send > MAX_INPUTS_PER_POLL distinct key presses followed by a key release
        // and human_action, then immediately close the socket.
        let mut payload = Vec::new();
        for _ in 0..(MAX_INPUTS_PER_POLL + 10) {
            let c = WatchControl {
                input: Some(WatchInput::Key {
                    key: "a".into(),
                    pressed: true,
                }),
                ..Default::default()
            };
            payload.extend_from_slice(&serde_json::to_vec(&c).unwrap());
            payload.push(b'\n');
        }
        let rel = WatchControl {
            input: Some(WatchInput::Key {
                key: "a".into(),
                pressed: false,
            }),
            human_action: Some(HumanControlAction::Resume),
            ..Default::default()
        };
        payload.extend_from_slice(&serde_json::to_vec(&rel).unwrap());
        payload.push(b'\n');
        client.write_all(&payload).unwrap();
        drop(client);

        let polled = hub.poll_and_drain();
        assert_eq!(polled.human_action, Some(HumanControlAction::Resume));
        assert!(
            polled
                .inputs
                .iter()
                .any(|i| matches!(i, WatchInput::Key { pressed: false, .. }))
        );
    }

    #[test]
    fn watch_client_send_control_buffers_cleanly_without_partial_line_corruption() {
        let (server, client) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        client.set_nonblocking(true).unwrap();

        let mut wclient = WatchClient {
            stream: client,
            read_buf: Vec::new(),
            pending_write: Vec::new(),
            write_offset: 0,
            sock: PathBuf::new(),
            shm_cache: None,
            shm_hdr_buf: Vec::new(),
        };

        // Flood until the Unix socket send buffer triggers WouldBlock and queues
        // bytes in pending_write, then append a critical ReleaseAll + human_action.
        let mut sent = 0usize;
        for i in 0..8000 {
            let ctrl = WatchControl {
                input: Some(WatchInput::PointerMove { x: i, y: i }),
                ..Default::default()
            };
            wclient.send_control(&ctrl).unwrap();
            sent += 1;
            if wclient.pending_write.len() > wclient.write_offset {
                break;
            }
        }
        assert!(sent > 0);
        wclient
            .send_control(&WatchControl {
                control_active: Some(false),
                input: Some(WatchInput::ReleaseAll),
                human_action: Some(HumanControlAction::Resume),
                ..Default::default()
            })
            .unwrap();

        // Drain on the server side while flushing client pending_write until empty.
        let mut received = Vec::new();
        let mut srv = server;
        let mut tmp = [0u8; 8192];
        for _ in 0..200 {
            let _ = wclient.flush_pending_writes();
            loop {
                match srv.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => received.extend_from_slice(&tmp[..n]),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => panic!("server read failed: {err}"),
                }
            }
            if wclient.pending_write.is_empty() {
                break;
            }
        }
        assert!(wclient.pending_write.is_empty());

        // Every single line received must parse as valid JSON (no partial-line corruption),
        // and the final critical control must arrive intact.
        let text = String::from_utf8(received).unwrap();
        let parsed: Vec<WatchControl> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str::<WatchControl>(l).expect("valid JSON line"))
            .collect();
        let last = parsed.last().expect("at least one control");
        assert_eq!(last.control_active, Some(false));
        assert_eq!(last.human_action, Some(HumanControlAction::Resume));
        assert!(matches!(last.input, Some(WatchInput::ReleaseAll)));
    }

    #[test]
    fn add_subscriber_retains_closed_peer_until_poll_drains_buffered_controls() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let ctrl = WatchControl {
            control_active: Some(true),
            human_action: Some(HumanControlAction::Resume),
            ..Default::default()
        };
        let mut line = serde_json::to_vec(&ctrl).unwrap();
        line.push(b'\n');
        client.write_all(&line).unwrap();
        // Close client before add_subscriber so the initial Hello flush hits EPIPE.
        drop(client);

        let mut hub = WatchHub::default();
        hub.add_subscriber(
            server,
            Vec::new(),
            30,
            320,
            240,
            70,
            false,
            "s-short".into(),
            320,
            240,
            "pixman".into(),
            1,
            [0, 0],
            1,
            Vec::new(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(hub.subscriber_count(), 1);

        let polled = hub.poll_and_drain();
        assert_eq!(polled.human_action, Some(HumanControlAction::Resume));
        assert!(
            polled
                .inputs
                .iter()
                .any(|i| matches!(i, WatchInput::ReleaseAll))
        );
        assert!(!hub.has_subscribers());
    }
}
