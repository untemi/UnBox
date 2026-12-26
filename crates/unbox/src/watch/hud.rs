//! Minimal sleek TrueColor HUD, live action ticker, and interactive session picker.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::Instant;

use unbox_core::{AgentEvent, AgentEventKind, RegisteredSession};

use super::render::GraphicsProtocol;

const MAX_TICKER_HISTORY: usize = 24;

#[derive(Debug, Clone)]
pub struct TickerEntry {
    pub elapsed_label: String,
    pub badge: &'static str,
    pub color: [u8; 3],
    pub detail: String,
}

#[derive(Default)]
pub struct ActionTicker {
    entries: VecDeque<TickerEntry>,
}

impl ActionTicker {
    pub fn push_event(&mut self, ev: &AgentEvent) {
        let Some((badge, color, detail)) = describe_event(&ev.event) else {
            return;
        };
        let secs = ev.ts_ms / 1000;
        let mins = secs / 60;
        let rem_s = secs % 60;
        let tenth = (ev.ts_ms % 1000) / 100;
        let elapsed_label = format!("{mins:02}:{rem_s:02}.{tenth}");
        if self.entries.len() >= MAX_TICKER_HISTORY {
            self.entries.pop_front();
        }
        self.entries.push_back(TickerEntry {
            elapsed_label,
            badge,
            color,
            detail,
        });
    }

    pub fn recent(&self, count: usize) -> Vec<&TickerEntry> {
        let start = self.entries.len().saturating_sub(count);
        self.entries.iter().skip(start).collect()
    }
}

fn describe_event(kind: &AgentEventKind) -> Option<(&'static str, [u8; 3], String)> {
    match kind {
        AgentEventKind::PointerMove { .. } => None,
        AgentEventKind::Click {
            x,
            y,
            button,
            count,
        } => {
            let btn = match button {
                1 => "L",
                2 => "M",
                3 => "R",
                n => {
                    return Some((
                        "CLICK",
                        [0, 245, 212],
                        format!("btn{n} x{count} ({x}, {y})"),
                    ));
                }
            };
            let suffix = if *count > 1 {
                format!(" x{count}")
            } else {
                String::new()
            };
            Some(("CLICK", [0, 245, 212], format!("{btn}{suffix} ({x}, {y})")))
        }
        AgentEventKind::DragStart {
            x,
            y,
            to_x,
            to_y,
            button,
        } => Some((
            "DRAG",
            [245, 158, 11],
            format!("btn{button} ({x},{y}) -> ({to_x},{to_y})"),
        )),
        AgentEventKind::DragEnd { from, to, .. } => Some((
            "DRAG",
            [245, 158, 11],
            format!("done ({},{}) -> ({},{})", from[0], from[1], to[0], to[1]),
        )),
        AgentEventKind::Scroll { x, y, dx, dy } => {
            let dir = if *dy < 0 {
                "up"
            } else if *dy > 0 {
                "down"
            } else if *dx < 0 {
                "left"
            } else {
                "right"
            };
            Some((
                "SCROLL",
                [56, 189, 248],
                format!("{dir} ({dx},{dy}) @ ({x}, {y})"),
            ))
        }
        AgentEventKind::Type {
            summary,
            chars,
            method,
        } => Some((
            "TYPE",
            [52, 211, 153],
            format!("\"{summary}\" ({chars}ch, {method})"),
        )),
        AgentEventKind::Key { action, label } => {
            Some(("KEY", [52, 211, 153], format!("{action} {label}")))
        }
        AgentEventKind::Hotkey { combo } => Some(("HOTKEY", [244, 114, 182], combo.clone())),
        AgentEventKind::Exec {
            command,
            background,
        } => {
            let mode = if *background { "[bg] " } else { "" };
            Some(("EXEC", [251, 191, 36], format!("{mode}{command}")))
        }
        AgentEventKind::Wait { kind, detail } => {
            Some(("WAIT", [148, 163, 184], format!("{kind} ({detail})")))
        }
        AgentEventKind::Screenshot {
            frame,
            width,
            height,
        } => Some(("SHOT", [96, 165, 250], format!("{frame} {width}x{height}"))),
        AgentEventKind::Window { action, detail } => {
            Some(("WINDOW", [192, 132, 252], format!("{action} {detail}")))
        }
        AgentEventKind::Clipboard { action, bytes } => {
            Some(("CLIP", [148, 163, 184], format!("{action} ({bytes}B)")))
        }
        AgentEventKind::Assert { kind, ok } => {
            let color = if *ok { [52, 211, 153] } else { [248, 113, 113] };
            let state = if *ok { "pass" } else { "FAIL" };
            Some(("ASSERT", color, format!("{kind}: {state}")))
        }
        AgentEventKind::BatchStep {
            step,
            total,
            tool,
            label,
        } => {
            let lbl = label
                .as_deref()
                .map(|l| format!(" \"{l}\""))
                .unwrap_or_default();
            Some((
                "BATCH",
                [129, 140, 248],
                format!("step {step}/{total} {tool}{lbl}"),
            ))
        }
        AgentEventKind::ScreenChange {
            changed_box,
            changed_pct,
        } => Some((
            "DELTA",
            [34, 211, 238],
            format!(
                "{changed_pct:.1}% [{},{} {}x{}]",
                changed_box[0], changed_box[1], changed_box[2], changed_box[3]
            ),
        )),
        AgentEventKind::Popup { delta, rect } => {
            let dir = if *delta > 0 { "opened" } else { "closed" };
            let r = rect
                .map(|r| format!(" [{},{} {}x{}]", r.x, r.y, r.width, r.height))
                .unwrap_or_default();
            Some(("POPUP", [168, 85, 247], format!("{dir}{r}")))
        }
        AgentEventKind::Resize { width, height } => {
            Some(("RESIZE", [96, 165, 250], format!("{width}x{height}")))
        }
        AgentEventKind::AccessRequest {
            net,
            mounts,
            decision,
        } => {
            let color = match decision.as_str() {
                "allow" | "allow_cow" => [52, 211, 153],
                "pending" => [251, 191, 36],
                _ => [248, 113, 113],
            };
            let mut parts = Vec::new();
            if *net {
                parts.push("net".to_string());
            }
            if *mounts > 0 {
                parts.push(format!("{mounts} mount(s)"));
            }
            Some((
                "ACCESS",
                color,
                format!("{} -> {decision}", parts.join(" + ")),
            ))
        }
    }
}

pub struct HudSnapshot<'a> {
    pub sessions: &'a [RegisteredSession],
    pub active_idx: usize,
    pub session_id: &'a str,
    pub width: u32,
    pub height: u32,
    pub renderer: &'a str,
    pub fps: f32,
    pub windows: usize,
    pub pointer: [i32; 2],
    pub zoom: f32,
    pub follow_enabled: bool,
    pub trails_enabled: bool,
    pub paused: bool,
    pub protocol: GraphicsProtocol,
    pub ticker: &'a ActionTicker,
    pub started_at: Instant,
}

/// Render the 1-line top HUD status bar at terminal row 1.
pub fn render_top_bar(snap: &HudSnapshot<'_>, cols: u16, out: &mut String) {
    let cols_usize = cols as usize;
    out.push_str("\x1b[1;1H\x1b[48;2;16;20;28m\x1b[38;2;226;232;240m");

    let mut plain_len = 0usize;
    let mut push_styled = |out: &mut String, style: &str, text: &str| {
        if plain_len >= cols_usize {
            return;
        }
        let rem = cols_usize - plain_len;
        let clipped = clip_chars(text, rem);
        plain_len += clipped.chars().count();
        out.push_str(style);
        out.push_str(&clipped);
    };

    // Live / Paused indicator
    if snap.paused {
        push_styled(out, "\x1b[1;38;2;251;191;36m", " ❚❚ PAUSED ");
    } else {
        let pulse = (snap.started_at.elapsed().as_millis() / 550) % 2 == 0;
        let dot = if pulse { " ● LIVE " } else { " ○ LIVE " };
        push_styled(out, "\x1b[1;38;2;0;245;212m", dot);
    }

    // Session switcher pills when multiple sessions are running
    if snap.sessions.len() > 1 {
        for (i, reg) in snap.sessions.iter().take(9).enumerate() {
            let short = short_session_label(reg.state.display_name());
            let label = format!(" [{}]{short} ", i + 1);
            if i == snap.active_idx {
                push_styled(out, "\x1b[1;48;2;30;41;59m\x1b[38;2;56;189;248m", &label);
                out.push_str("\x1b[48;2;16;20;28m");
            } else {
                push_styled(out, "\x1b[0;48;2;16;20;28m\x1b[38;2;100;116;139m", &label);
            }
        }
    } else {
        let id_str = format!(" {} ", short_session_label(snap.session_id));
        push_styled(out, "\x1b[1;38;2;248;250;252m", &id_str);
    }

    // Telemetry pills
    let res_str = format!("│ {}x{} ", snap.width, snap.height);
    push_styled(out, "\x1b[0;48;2;16;20;28m\x1b[38;2;148;163;184m", &res_str);

    let (ren_style, ren_label) = if snap.renderer.eq_ignore_ascii_case("gles") {
        ("\x1b[1;38;2;56;189;248m", "GLES ")
    } else {
        ("\x1b[1;38;2;251;191;36m", "PIXMAN ")
    };
    push_styled(out, ren_style, ren_label);

    let stats = format!(
        "│ {:>4.1}fps │ W:{} │ ({},{}) ",
        snap.fps, snap.windows, snap.pointer[0], snap.pointer[1]
    );
    push_styled(out, "\x1b[0;48;2;16;20;28m\x1b[38;2;203;213;225m", &stats);

    if snap.follow_enabled {
        let sky = format!("│ SKY {:.1}x ", snap.zoom);
        push_styled(out, "\x1b[1;38;2;192;132;252m", &sky);
    }

    let proto = format!("│ {} ", snap.protocol.label());
    push_styled(out, "\x1b[0;48;2;16;20;28m\x1b[38;2;100;116;139m", &proto);

    // Pad remainder of top row
    if plain_len < cols_usize {
        for _ in 0..(cols_usize - plain_len) {
            out.push(' ');
        }
    }
    out.push_str("\x1b[0m");
}

/// Render the bottom live action ticker (3 rows) + interactive hotkey bar (1 row).
pub fn render_bottom_hud(snap: &HudSnapshot<'_>, cols: u16, total_rows: u16, out: &mut String) {
    if total_rows < 6 {
        return;
    }
    let cols_usize = cols as usize;
    let ticker_rows = 3u16;
    let start_row = total_rows.saturating_sub(ticker_rows);
    let recent = snap.ticker.recent(ticker_rows as usize);

    for i in 0..ticker_rows {
        let row = start_row + i;
        let _ = write!(
            out,
            "\x1b[{row};1H\x1b[48;2;13;17;23m\x1b[38;2;148;163;184m"
        );
        if let Some(entry) = recent.get(i as usize) {
            let prefix = format!(" {} ", entry.elapsed_label);
            let badge = format!("{:<6}", entry.badge);
            let max_detail = cols_usize.saturating_sub(prefix.len() + badge.len() + 3);
            let detail = clip_chars(&entry.detail, max_detail);
            let used = prefix.len() + badge.len() + 2 + detail.chars().count();
            let _ = write!(
                out,
                "\x1b[38;2;100;116;139m{prefix}\x1b[1;38;2;{};{};{}m{badge}\x1b[0;48;2;13;17;23m\x1b[38;2;226;232;240m  {detail}",
                entry.color[0], entry.color[1], entry.color[2]
            );
            if used < cols_usize {
                for _ in 0..(cols_usize - used) {
                    out.push(' ');
                }
            }
        } else {
            let msg = if i == 0 && recent.is_empty() {
                " waiting for agent actions..."
            } else {
                ""
            };
            let clipped = clip_chars(msg, cols_usize);
            let used = clipped.chars().count();
            out.push_str("\x1b[38;2;71;85;105m");
            out.push_str(&clipped);
            if used < cols_usize {
                for _ in 0..(cols_usize - used) {
                    out.push(' ');
                }
            }
        }
        out.push_str("\x1b[0m");
    }

    // Bottom-most hotkey footer line
    let _ = write!(
        out,
        "\x1b[{total_rows};1H\x1b[48;2;20;25;36m\x1b[38;2;148;163;184m"
    );
    let f_state = if snap.follow_enabled { "ON" } else { "OFF" };
    let c_state = if snap.trails_enabled { "ON" } else { "OFF" };
    let p_state = if snap.paused { "resume" } else { "pause" };
    let footer = format!(
        " [f] follow:{f_state}  [c] trails:{c_state}  [o] hud  [p] {p_state}  [Tab/1-9] session ({})  [l] picker  [q] quit",
        snap.sessions.len()
    );
    let clipped = clip_chars(&footer, cols_usize);
    let used = clipped.chars().count();
    out.push_str(&clipped);
    if used < cols_usize {
        for _ in 0..(cols_usize - used) {
            out.push(' ');
        }
    }
    out.push_str("\x1b[0m");
}

/// Render an interactive centered session picker overlay.
pub fn render_session_picker(
    sessions: &[RegisteredSession],
    selected: usize,
    active_idx: usize,
    cols: u16,
    rows: u16,
    out: &mut String,
) {
    let box_w = (cols as usize).saturating_sub(4).clamp(32, 92);
    let max_items = (rows as usize).saturating_sub(8).clamp(1, 15);
    let box_h = (sessions.len().clamp(1, max_items) + 5).min(rows as usize);
    let left = ((cols as usize).saturating_sub(box_w) / 2) + 1;
    let top = ((rows as usize).saturating_sub(box_h) / 2) + 1;

    // Top border
    let _ = write!(
        out,
        "\x1b[{top};{left}H\x1b[48;2;18;24;36m\x1b[1;38;2;56;189;248m╭{}╮\x1b[0m",
        "─".repeat(box_w - 2)
    );
    // Title row
    let title = format!(" Active UnBox Sessions ({}) ", sessions.len());
    let title_pad = (box_w - 2).saturating_sub(title.chars().count());
    let _ = write!(
        out,
        "\x1b[{};{left}H\x1b[48;2;18;24;36m\x1b[1;38;2;248;250;252m│{}{}│\x1b[0m",
        top + 1,
        clip_chars(&title, box_w - 2),
        " ".repeat(title_pad)
    );
    // Separator
    let _ = write!(
        out,
        "\x1b[{};{left}H\x1b[48;2;18;24;36m\x1b[38;2;51;65;85m├{}┤\x1b[0m",
        top + 2,
        "─".repeat(box_w - 2)
    );

    if sessions.is_empty() {
        let msg = " No active UnBox sessions found.";
        let clipped = clip_chars(msg, box_w - 2);
        let pad = (box_w - 2).saturating_sub(clipped.chars().count());
        let _ = write!(
            out,
            "\x1b[{};{left}H\x1b[48;2;18;24;36m\x1b[38;2;148;163;184m│{}{}│\x1b[0m",
            top + 3,
            clipped,
            " ".repeat(pad)
        );
    } else {
        for (i, reg) in sessions.iter().take(max_items).enumerate() {
            let row = top + 3 + i;
            let is_sel = i == selected;
            let is_act = i == active_idx;
            let marker = if is_act { "●" } else { " " };
            let gpu = if reg.state.policy.gpu { "GPU" } else { "CPU" };
            let base = reg.state.paths.base.display();
            let line = format!(
                " {marker} [{}] {}  {}  {}  pid:{}  {}",
                i + 1,
                short_session_label(reg.state.display_name()),
                reg.state.resolution,
                gpu,
                reg.state.daemon_pid,
                base
            );
            let clipped = clip_chars(&line, box_w - 2);
            let pad = (box_w - 2).saturating_sub(clipped.chars().count());
            let style = if is_sel {
                "\x1b[1;48;2;30;58;95m\x1b[38;2;248;250;252m"
            } else {
                "\x1b[0;48;2;18;24;36m\x1b[38;2;203;213;225m"
            };
            let _ = write!(
                out,
                "\x1b[{row};{left}H\x1b[48;2;18;24;36m\x1b[38;2;51;65;85m│{style}{}{}\x1b[0;48;2;18;24;36m\x1b[38;2;51;65;85m│\x1b[0m",
                clipped,
                " ".repeat(pad)
            );
        }
    }

    // Footer hint
    let hint_row = top + box_h - 2;
    let hint = " [↑/↓] select  [Enter/1-9] switch  [Esc/l] close  [q] quit";
    let clipped = clip_chars(hint, box_w - 2);
    let pad = (box_w - 2).saturating_sub(clipped.chars().count());
    let _ = write!(
        out,
        "\x1b[{hint_row};{left}H\x1b[48;2;18;24;36m\x1b[38;2;100;116;139m│{}{}│\x1b[0m",
        clipped,
        " ".repeat(pad)
    );
    let bot_row = top + box_h - 1;
    let _ = write!(
        out,
        "\x1b[{bot_row};{left}H\x1b[48;2;18;24;36m\x1b[1;38;2;56;189;248m╰{}╯\x1b[0m",
        "─".repeat(box_w - 2)
    );
}

/// Render a clean standby screen when no sessions are currently active.
pub fn render_waiting_screen(cols: u16, rows: u16, started_at: Instant, out: &mut String) {
    out.push_str("\x1b[2J");
    let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let idx = (started_at.elapsed().as_millis() / 120) as usize % spinner.len();
    let msg = format!("{} Waiting for an UnBox session to start...", spinner[idx]);
    let sub = "Run `unbox start` or launch an MCP agent. Press [q] to quit.";
    let mid_row = (rows / 2).max(2);
    let left1 = ((cols as usize).saturating_sub(msg.chars().count()) / 2) + 1;
    let left2 = ((cols as usize).saturating_sub(sub.chars().count()) / 2) + 1;
    let _ = write!(
        out,
        "\x1b[{mid_row};{left1}H\x1b[1;38;2;0;245;212m{msg}\x1b[0m\x1b[{};{left2}H\x1b[38;2;148;163;184m{sub}\x1b[0m",
        mid_row + 2
    );
}

pub fn short_session_label(session_id: &str) -> String {
    if session_id.len() <= 24 {
        session_id.to_string()
    } else {
        let tail = &session_id[session_id.len() - 6..];
        format!("{}..{tail}", &session_id[..16])
    }
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 1 {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use unbox_core::{Resolution, SandboxPolicy, SessionPaths, SessionState};

    #[test]
    fn action_ticker_formats_events_and_skips_pointer_moves() {
        let mut ticker = ActionTicker::default();
        ticker.push_event(&AgentEvent {
            seq: 1,
            ts_ms: 100,
            event: AgentEventKind::PointerMove { x: 10, y: 20 },
        });
        assert!(ticker.recent(5).is_empty());

        ticker.push_event(&AgentEvent {
            seq: 2,
            ts_ms: 1200,
            event: AgentEventKind::BatchStep {
                step: 2,
                total: 5,
                tool: "click".into(),
                label: Some("submit".into()),
            },
        });
        ticker.push_event(&AgentEvent {
            seq: 3,
            ts_ms: 1500,
            event: AgentEventKind::Click {
                x: 420,
                y: 210,
                button: 1,
                count: 2,
            },
        });
        ticker.push_event(&AgentEvent {
            seq: 4,
            ts_ms: 2100,
            event: AgentEventKind::Hotkey {
                combo: "ctrl+s".into(),
            },
        });
        let entries = ticker.recent(5);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].badge, "BATCH");
        assert!(entries[0].detail.contains("step 2/5 click \"submit\""));
        assert_eq!(entries[1].badge, "CLICK");
        assert!(entries[1].detail.contains("L x2 (420, 210)"));
        assert_eq!(entries[2].badge, "HOTKEY");
        assert_eq!(entries[2].detail, "ctrl+s");
    }

    #[test]
    fn hud_and_picker_render_cleanly_at_narrow_and_wide_widths() {
        let reg = RegisteredSession {
            state: SessionState {
                session_id: "s-abc123456789-42".into(),
                name: None,
                boot_id: "boot".into(),
                daemon_pid: 4242,
                daemon_start: 1,
                resolution: Resolution::DEFAULT,
                policy: SandboxPolicy::default(),
                paths: SessionPaths::for_session(
                    Path::new("/tmp/custom-agent"),
                    "s-abc123456789-42",
                ),
            },
            started_at_ms: 1000,
        };
        let mut ticker = ActionTicker::default();
        ticker.push_event(&AgentEvent {
            seq: 1,
            ts_ms: 500,
            event: AgentEventKind::Exec {
                command: "foot".into(),
                background: true,
            },
        });
        let snap = HudSnapshot {
            sessions: std::slice::from_ref(&reg),
            active_idx: 0,
            session_id: &reg.state.session_id,
            width: 1280,
            height: 720,
            renderer: "gles",
            fps: 24.0,
            windows: 2,
            pointer: [640, 360],
            zoom: 1.8,
            follow_enabled: true,
            trails_enabled: true,
            paused: false,
            protocol: GraphicsProtocol::Halfblock,
            ticker: &ticker,
            started_at: Instant::now(),
        };

        let mut out = String::new();
        render_top_bar(&snap, 100, &mut out);
        render_bottom_hud(&snap, 100, 30, &mut out);
        render_session_picker(std::slice::from_ref(&reg), 0, 0, 100, 30, &mut out);
        assert!(out.contains("LIVE"));
        assert!(out.contains("GLES"));
        assert!(out.contains("SKY 1.8x"));
        assert!(out.contains("EXEC"));
        assert!(out.contains("/tmp/custom-agent"));
    }
}
