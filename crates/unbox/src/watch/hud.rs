//! Live action ticker data model and session label helpers for `unbox watch`.

use std::collections::VecDeque;

use unbox_core::{AgentEvent, AgentEventKind};

const MAX_TICKER_HISTORY: usize = 200;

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

    pub fn entries(&self) -> impl ExactSizeIterator<Item = &TickerEntry> {
        self.entries.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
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

pub fn short_session_label(session_id: &str) -> String {
    let char_count = session_id.chars().count();
    if char_count <= 24 {
        session_id.to_string()
    } else {
        let head: String = session_id.chars().take(16).collect();
        let tail: String = session_id.chars().skip(char_count - 6).collect();
        format!("{head}..{tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_ticker_formats_events_and_skips_pointer_moves() {
        let mut ticker = ActionTicker::default();
        ticker.push_event(&AgentEvent {
            seq: 1,
            ts_ms: 100,
            event: AgentEventKind::PointerMove { x: 10, y: 20 },
        });
        assert!(ticker.is_empty());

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
        let entries: Vec<_> = ticker.entries().collect();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].badge, "BATCH");
        assert!(entries[0].detail.contains("step 2/5 click \"submit\""));
        assert_eq!(entries[1].badge, "CLICK");
        assert!(entries[1].detail.contains("L x2 (420, 210)"));
        assert_eq!(entries[2].badge, "HOTKEY");
        assert_eq!(entries[2].detail, "ctrl+s");
    }

    #[test]
    fn short_session_label_handles_multibyte_utf8_without_panicking() {
        let short = "café-browser";
        assert_eq!(short_session_label(short), short);

        // 12 CJK chars = 36 bytes (> 24 bytes, <= 24 chars): kept intact.
        let cjk_short = "日本語テストセッション名";
        assert_eq!(short_session_label(cjk_short), cjk_short);

        // 28 CJK chars (> 24 chars): truncated on char boundaries.
        let cjk_long = "日本語テストセッション名前がとても長いテスト文字列ですよ";
        let truncated = short_session_label(cjk_long);
        assert!(truncated.contains(".."));
        assert_eq!(truncated.chars().count(), 16 + 2 + 6);

        let emoji_long = "🚀🔥✨🎯💡🧪📦🔒🚀🔥✨🎯💡🧪📦🔒🚀🔥✨🎯💡🧪📦🔒🚀🔥";
        let emoji_trunc = short_session_label(emoji_long);
        assert_eq!(emoji_trunc.chars().count(), 16 + 2 + 6);
    }
}
