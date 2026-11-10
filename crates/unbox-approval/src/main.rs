//! Graphical approval dialog for UnBox access requests.
//!
//! This is a small, self-contained GTK4 app. The grant helper spawns it only
//! after validating the request. It prints nothing and communicates the user's
//! decision through the exit code:
//!
//! 0 = approved, 1 = denied, 5 = timed out, 2 = dialog error.

use std::cell::Cell;
use std::env;
use std::process;
use std::rc::Rc;

use gtk::prelude::*;
use gtk4 as gtk;

const CSS: &str = r#"
window {
  background-color: @theme_bg_color;
  color: @theme_fg_color;
}
.accent {
  min-height: 4px;
}
.accent-read { background-color: @theme_selected_bg_color; }
.accent-write { background-color: #e5484d; }
.accent-tmpfs { background-color: #f5a623; }
.icon-read { color: @theme_selected_bg_color; }
.icon-write { color: #e5484d; }
.icon-tmpfs { color: #f5a623; }
.eyebrow {
  font-size: 10px;
  font-weight: 700;
  letter-spacing: 1px;
  color: alpha(@theme_fg_color, 0.55);
}
.title {
  font-size: 22px;
  font-weight: 700;
}
.subtitle {
  font-size: 13px;
  color: alpha(@theme_fg_color, 0.65);
}
.card {
  background-color: @theme_base_color;
  border: 1px solid alpha(@theme_fg_color, 0.10);
  border-radius: 12px;
  padding: 14px;
}
.path {
  font-family: monospace;
  font-size: 13px;
}
.reason {
  font-size: 14px;
}
.scope {
  font-size: 13px;
  color: alpha(@theme_fg_color, 0.75);
}
.warning {
  color: #f5a623;
  font-weight: 600;
  font-size: 13px;
}
.danger {
  color: #e5484d;
  font-weight: 600;
  font-size: 13px;
}
.footer {
  font-size: 11px;
  color: alpha(@theme_fg_color, 0.55);
}
button {
  min-height: 42px;
  border-radius: 8px;
  font-weight: 600;
}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Read,
    Write,
    Tmpfs,
}

impl Mode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "tmpfs" => Some(Self::Tmpfs),
            _ => None,
        }
    }

    fn heading(self) -> &'static str {
        match self {
            Self::Read => "Read access requested",
            Self::Write => "Write access requested",
            Self::Tmpfs => "Temporary write access requested",
        }
    }

    fn subtitle(self) -> &'static str {
        match self {
            Self::Read => "The agent wants to read a folder on your computer.",
            Self::Write => "The agent wants to change real files on your computer.",
            Self::Tmpfs => "The agent wants a temporary view of a folder.",
        }
    }

    fn scope(self) -> &'static str {
        match self {
            Self::Read => "The agent can read this folder and everything under it.",
            Self::Write => {
                "The agent can modify or delete real files here. Changes persist after the sandbox stops."
            }
            Self::Tmpfs => {
                "The agent can write here, but the real files are not changed. Changes disappear when the sandbox stops."
            }
        }
    }

    fn warning(self) -> Option<&'static str> {
        match self {
            Self::Read => None,
            Self::Write => Some(
                "This is the strongest access. Only approve it if you trust the agent with these files.",
            ),
            Self::Tmpfs => Some("The host files stay unchanged. Writes live inside the sandbox."),
        }
    }

    fn allow_label(self) -> &'static str {
        match self {
            Self::Read => "Allow read access",
            Self::Write => "Allow write access",
            Self::Tmpfs => "Allow temporary access",
        }
    }

    fn accent(self) -> &'static str {
        match self {
            Self::Read => "accent-read",
            Self::Write => "accent-write",
            Self::Tmpfs => "accent-tmpfs",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Read => "security-high-symbolic",
            Self::Write => "dialog-warning-symbolic",
            Self::Tmpfs => "dialog-information-symbolic",
        }
    }

    fn icon_class(self) -> &'static str {
        match self {
            Self::Read => "icon-read",
            Self::Write => "icon-write",
            Self::Tmpfs => "icon-tmpfs",
        }
    }

    fn warning_class(self) -> &'static str {
        match self {
            Self::Read => "warning",
            Self::Write => "danger",
            Self::Tmpfs => "warning",
        }
    }
}

struct Args {
    path: String,
    mode: Mode,
    reason: String,
    timeout: u32,
}

fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("unbox-approval: {error}");
            process::exit(2);
        }
    };

    if gtk::init().is_err() {
        eprintln!("unbox-approval: could not initialize GTK");
        process::exit(2);
    }
    let Some(display) = gtk::gdk::Display::default() else {
        eprintln!("unbox-approval: no display");
        process::exit(2);
    };

    let provider = gtk::CssProvider::new();
    provider.load_from_data(CSS);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let window = gtk::Window::builder()
        .title("UnBox Access Request")
        .default_width(560)
        .resizable(false)
        .build();
    window.set_modal(true);

    let decision = Rc::new(Cell::new(1));
    let main_loop = glib::MainLoop::new(None, false);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let accent = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    accent.set_height_request(4);
    accent.add_css_class("accent");
    accent.add_css_class(args.mode.accent());
    root.append(&accent);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 16);
    content.set_margin_top(20);
    content.set_margin_bottom(20);
    content.set_margin_start(24);
    content.set_margin_end(24);
    root.append(&content);

    // Header
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    let icon = gtk::Image::from_icon_name(args.mode.icon());
    icon.set_pixel_size(44);
    icon.add_css_class(args.mode.icon_class());
    icon.set_valign(gtk::Align::Start);
    header.append(&icon);

    let titles = gtk::Box::new(gtk::Orientation::Vertical, 4);
    titles.set_hexpand(true);
    let eyebrow = label("ACCESS REQUEST", "eyebrow");
    let title = label(args.mode.heading(), "title");
    let subtitle = label(args.mode.subtitle(), "subtitle");
    titles.append(&eyebrow);
    titles.append(&title);
    titles.append(&subtitle);
    header.append(&titles);
    content.append(&header);

    // Path card
    let path_card = card();
    path_card.append(&label("FOLDER", "eyebrow"));
    let path = label(&args.path, "path");
    path.set_selectable(false);
    path.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    path_card.append(&path);
    let scope = label(args.mode.scope(), "scope");
    path_card.append(&scope);
    content.append(&path_card);

    // Reason card
    let reason_card = card();
    reason_card.append(&label("WHY", "eyebrow"));
    let reason = label(&args.reason, "reason");
    reason.set_selectable(false);
    reason_card.append(&reason);
    content.append(&reason_card);

    if let Some(warning) = args.mode.warning() {
        let warning = label(warning, args.mode.warning_class());
        content.append(&warning);
    }

    let footer = label(
        "Only you can approve this request. The agent cannot.",
        "footer",
    );
    content.append(&footer);

    // Buttons
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    buttons.set_homogeneous(true);
    buttons.set_margin_top(4);
    let deny = gtk::Button::with_label("Deny");
    deny.set_hexpand(true);
    deny.add_css_class("deny");
    let allow = gtk::Button::with_label(args.mode.allow_label());
    allow.set_hexpand(true);
    allow.add_css_class(match args.mode {
        Mode::Write => "destructive-action",
        Mode::Read | Mode::Tmpfs => "suggested-action",
    });
    buttons.append(&deny);
    buttons.append(&allow);
    content.append(&buttons);

    window.set_child(Some(&root));

    {
        let decision = decision.clone();
        let main_loop = main_loop.clone();
        deny.connect_clicked(move |_| {
            decision.set(1);
            main_loop.quit();
        });
    }
    {
        let decision = decision.clone();
        let main_loop = main_loop.clone();
        allow.connect_clicked(move |_| {
            decision.set(0);
            main_loop.quit();
        });
    }
    {
        let decision = decision.clone();
        let main_loop = main_loop.clone();
        window.connect_close_request(move |_| {
            decision.set(1);
            main_loop.quit();
            glib::Propagation::Stop
        });
    }
    {
        let decision = decision.clone();
        let main_loop = main_loop.clone();
        glib::timeout_add_seconds_local(args.timeout, move || {
            decision.set(5);
            main_loop.quit();
            glib::ControlFlow::Break
        });
    }

    {
        let deny = deny.clone();
        glib::idle_add_local_once(move || {
            deny.grab_focus();
        });
    }

    window.present();
    main_loop.run();
    process::exit(decision.get());
}

fn parse_args() -> Result<Args, String> {
    parse_args_from(env::args().skip(1))
}

fn parse_args_from<I: Iterator<Item = String>>(mut args: I) -> Result<Args, String> {
    let mut path = None;
    let mut mode = None;
    let mut reason = None;
    let mut timeout = 180u32;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--path" => path = args.next(),
            "--mode" => mode = args.next().and_then(|value| Mode::parse(&value)),
            "--reason" => reason = args.next(),
            "--timeout" => {
                timeout = args
                    .next()
                    .and_then(|value| value.parse::<u32>().ok())
                    .unwrap_or(180);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let path = path.ok_or_else(|| "missing --path".to_string())?;
    let mode = mode.ok_or_else(|| "missing or invalid --mode".to_string())?;
    let reason = reason.unwrap_or_else(|| "No reason given.".into());
    Ok(Args {
        path,
        mode,
        reason,
        timeout: timeout.clamp(1, 3600),
    })
}

fn card() -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
    card.add_css_class("card");
    card.set_hexpand(true);
    card
}

fn label(text: &str, class: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.add_css_class(class);
    label
}

#[cfg(test)]
mod tests {
    use super::{Mode, parse_args_from};

    fn args(values: &[&str]) -> Result<super::Args, String> {
        parse_args_from(values.iter().map(|value| value.to_string()))
    }

    #[test]
    fn parses_each_mode() {
        for (text, mode) in [
            ("read", Mode::Read),
            ("write", Mode::Write),
            ("tmpfs", Mode::Tmpfs),
        ] {
            let parsed = args(&["--path", "/home/u/p", "--mode", text]).unwrap();
            assert_eq!(parsed.mode, mode);
        }
    }

    #[test]
    fn rejects_a_missing_path_or_mode() {
        assert!(args(&["--mode", "read"]).is_err());
        assert!(args(&["--path", "/home/u/p"]).is_err());
        assert!(args(&["--path", "/home/u/p", "--mode", "root"]).is_err());
    }

    #[test]
    fn clamps_the_timeout() {
        let parsed = args(&["--path", "/home/u/p", "--mode", "read", "--timeout", "0"]).unwrap();
        assert_eq!(parsed.timeout, 1);
    }
}
