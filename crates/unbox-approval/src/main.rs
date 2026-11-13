#![forbid(unsafe_code)]

//! Graphical approval dialog for UnBox access requests.
//!
//! This is a small, self-contained GTK4 app. The grant helper spawns it only
//! after validating the request. It prints nothing and communicates the user's
//! decision through the exit code:
//!
//! 0 = approved, 1 = denied, 5 = timed out, 2 = dialog error.

use std::cell::{Cell, RefCell};
use std::env;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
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
  min-height: 3px;
}
.accent-read { background-color: #2ecc71; }
.accent-write { background-color: #e5484d; }
.accent-tmpfs { background-color: #f5a623; }
.icon-read { color: #2ecc71; }
.icon-write { color: #e5484d; }
.icon-tmpfs { color: #f5a623; }
.eyebrow {
  font-size: 9px;
  font-weight: 700;
  letter-spacing: 0.8px;
  color: alpha(@theme_fg_color, 0.55);
}
.title {
  font-size: 18px;
  font-weight: 700;
}
.subtitle {
  font-size: 12px;
  color: alpha(@theme_fg_color, 0.65);
}
.card {
  background-color: @theme_base_color;
  border: 1px solid alpha(@theme_fg_color, 0.10);
  border-radius: 8px;
  padding: 10px;
}
/* GTK4 does not paint per-side border colors on these cards, so the
   severity stripe is a background gradient with a hard stop at 4px. */
.card.severity-read {
  background-image: linear-gradient(to right, #2ecc71 0, #2ecc71 4px, @theme_base_color 4px);
}
.card.severity-tmpfs {
  background-image: linear-gradient(to right, #f5a623 0, #f5a623 4px, @theme_base_color 4px);
}
.card.severity-write {
  background-image: linear-gradient(to right, #e5484d 0, #e5484d 4px, @theme_base_color 4px);
}
.path {
  font-family: monospace;
  font-size: 12px;
}
.reason {
  font-size: 12px;
}
.scope {
  font-size: 12px;
  color: alpha(@theme_fg_color, 0.75);
}
.warning {
  color: #f5a623;
  font-weight: 600;
  font-size: 11px;
}
.danger {
  color: #e5484d;
  font-weight: 600;
  font-size: 11px;
}
button {
  min-height: 32px;
  padding: 4px 14px;
  border-radius: 6px;
  font-weight: 600;
  font-size: 13px;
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
            Self::Read => "The agent wants to read a folder. Only you can approve.",
            Self::Write => "The agent wants to change real files. Only you can approve.",
            Self::Tmpfs => "The agent wants a temporary view. Only you can approve.",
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

    fn severity(self) -> &'static str {
        match self {
            Self::Read => "severity-read",
            Self::Write => "severity-write",
            Self::Tmpfs => "severity-tmpfs",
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
    tmpfs_size_mb: Option<u64>,
}

fn main() {
    if let Some((path, timeout, selection_file)) = batch_args() {
        let requests = match read_batch(&path) {
            Ok(requests) => requests,
            Err(error) => {
                eprintln!("unbox-approval: {error}");
                process::exit(2);
            }
        };
        if requests.is_empty() {
            eprintln!("unbox-approval: no access requests");
            process::exit(2);
        }
        run_batch(requests, timeout, selection_file);
        return;
    }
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
        .default_width(480)
        .resizable(false)
        .build();
    window.set_modal(true);

    let decision = Rc::new(Cell::new(1));
    let main_loop = glib::MainLoop::new(None, false);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let accent = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    accent.set_height_request(3);
    accent.add_css_class("accent");
    accent.add_css_class(args.mode.accent());
    root.append(&accent);

    let deny_reason = Rc::new(RefCell::new(None::<String>));

    let main_content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    main_content.set_vexpand(true);
    main_content.set_margin_top(16);
    main_content.set_margin_bottom(16);
    main_content.set_margin_start(20);
    main_content.set_margin_end(20);

    // Header
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let icon = gtk::Image::from_icon_name(args.mode.icon());
    icon.set_pixel_size(34);
    icon.add_css_class(args.mode.icon_class());
    icon.set_valign(gtk::Align::Start);
    header.append(&icon);

    let titles = gtk::Box::new(gtk::Orientation::Vertical, 2);
    titles.set_hexpand(true);
    let title = label(args.mode.heading(), "title");
    let subtitle = label(args.mode.subtitle(), "subtitle");
    titles.append(&title);
    titles.append(&subtitle);
    header.append(&titles);
    main_content.append(&header);

    // Path card
    let path_card = card();
    path_card.add_css_class(args.mode.severity());
    path_card.append(&label("FOLDER", "eyebrow"));
    let path = label(&args.path, "path");
    path.set_selectable(false);
    path.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    path_card.append(&path);
    let scope = label(args.mode.scope(), "scope");
    path_card.append(&scope);
    if let Some(size) = args.tmpfs_size_mb {
        let size = label(&format!("Temporary space: up to {size} MiB."), "scope");
        path_card.append(&size);
    }
    main_content.append(&path_card);

    // Reason card
    let reason_card = card();
    reason_card.append(&label("WHY", "eyebrow"));
    let reason = label(&args.reason, "reason");
    reason.set_selectable(false);
    reason_card.append(&reason);
    main_content.append(&reason_card);

    if let Some(warning) = args.mode.warning() {
        let warning = label(warning, args.mode.warning_class());
        main_content.append(&warning);
    }
    if let Some(warning) = sensitive_warning(&args.path) {
        let warning = label(warning, "danger");
        main_content.append(&warning);
    }

    // Main buttons
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let deny = gtk::Button::with_label("Deny");
    deny.set_size_request(84, 34);
    deny.add_css_class("deny");
    let allow = gtk::Button::with_label(args.mode.allow_label());
    allow.set_size_request(168, 34);
    allow.add_css_class(match args.mode {
        Mode::Write => "destructive-action",
        Mode::Read | Mode::Tmpfs => "suggested-action",
    });
    buttons.append(&deny);
    buttons.append(&allow);
    main_content.append(&buttons);

    // Deny page
    let deny_page = gtk::Box::new(gtk::Orientation::Vertical, 10);
    deny_page.set_margin_top(16);
    deny_page.set_margin_bottom(16);
    deny_page.set_margin_start(20);
    deny_page.set_margin_end(20);

    let deny_header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let deny_icon = gtk::Image::from_icon_name("process-stop-symbolic");
    deny_icon.set_pixel_size(34);
    deny_icon.add_css_class("icon-write");
    deny_icon.set_valign(gtk::Align::Start);
    deny_header.append(&deny_icon);
    let deny_titles = gtk::Box::new(gtk::Orientation::Vertical, 2);
    deny_titles.set_hexpand(true);
    deny_titles.append(&label("Deny this request", "title"));
    deny_titles.append(&label(
        "The agent will see your reason if you add one.",
        "subtitle",
    ));
    deny_header.append(&deny_titles);
    deny_page.append(&deny_header);

    let deny_card = card();
    deny_card.append(&label("REASON", "eyebrow"));
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some("Optional reason"));
    entry.set_max_length(240);
    entry.set_hexpand(true);
    deny_card.append(&entry);
    let no_reason = gtk::CheckButton::with_label("Don't share a reason");
    no_reason.add_css_class("checkbox");
    deny_card.append(&no_reason);
    deny_page.append(&deny_card);

    let deny_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    deny_buttons.set_halign(gtk::Align::End);
    let back = gtk::Button::with_label("Back");
    back.set_size_request(84, 34);
    let deny_final = gtk::Button::with_label("Deny request");
    deny_final.set_size_request(140, 34);
    deny_final.add_css_class("destructive-action");
    deny_buttons.append(&back);
    deny_buttons.append(&deny_final);
    deny_page.append(&deny_buttons);

    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(120);
    stack.set_vhomogeneous(false);
    stack.add_named(&main_content, Some("main"));
    stack.add_named(&deny_page, Some("deny"));
    root.append(&stack);

    window.set_child(Some(&root));

    {
        let stack = stack.clone();
        let entry = entry.clone();
        let no_reason = no_reason.clone();
        deny.connect_clicked(move |_| {
            stack.set_visible_child_name("deny");
            if !no_reason.is_active() {
                entry.grab_focus();
            }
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
        let stack = stack.clone();
        let deny = deny.clone();
        back.connect_clicked(move |_| {
            stack.set_visible_child_name("main");
            deny.grab_focus();
        });
    }
    {
        let reason = deny_reason.clone();
        let decision = decision.clone();
        let main_loop = main_loop.clone();
        let entry = entry.clone();
        let no_reason = no_reason.clone();
        deny_final.connect_clicked(move |_| {
            let text = entry.text().trim().to_string();
            *reason.borrow_mut() = if no_reason.is_active() || text.is_empty() {
                None
            } else {
                Some(text)
            };
            decision.set(1);
            main_loop.quit();
        });
    }
    {
        let deny_final = deny_final.clone();
        entry.connect_activate(move |_| deny_final.emit_clicked());
    }
    {
        let entry = entry.clone();
        let deny_final = deny_final.clone();
        no_reason.connect_toggled(move |checkbox| {
            entry.set_sensitive(!checkbox.is_active());
            if checkbox.is_active() {
                deny_final.grab_focus();
            } else {
                entry.grab_focus();
            }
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
        let stack = stack.clone();
        let entry = entry.clone();
        let deny_final = deny_final.clone();
        let decision = decision.clone();
        let main_loop = main_loop.clone();
        let controller = gtk::EventControllerKey::new();
        controller.connect_key_pressed(move |_, keyval, _, _| match keyval {
            gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter => {
                if stack.visible_child_name().as_deref() == Some("deny") {
                    deny_final.emit_clicked();
                } else {
                    stack.set_visible_child_name("deny");
                    entry.grab_focus();
                }
                glib::Propagation::Stop
            }
            gtk::gdk::Key::Escape => {
                if stack.visible_child_name().as_deref() == Some("deny") {
                    stack.set_visible_child_name("main");
                } else {
                    decision.set(1);
                    main_loop.quit();
                }
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        });
        window.add_controller(controller);
    }

    configure_overlay(&window);
    window.present();
    {
        let deny = deny.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(200), move || {
            deny.grab_focus();
        });
    }
    main_loop.run();
    if decision.get() == 1
        && let Some(reason) = deny_reason.borrow().as_deref()
    {
        println!("{reason}");
    }
    process::exit(decision.get());
}

#[derive(Clone, serde::Deserialize)]
struct BatchRequest {
    #[serde(default)]
    id: String,
    path: String,
    mode: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    tmpfs_size_mb: Option<u64>,
}

fn batch_args() -> Option<(String, u32, Option<String>)> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut file = None;
    let mut timeout = 300u32;
    let mut selection_file = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--requests-file" => {
                file = args.get(index + 1).cloned();
                index += 2;
            }
            "--selection-file" => {
                selection_file = args.get(index + 1).cloned();
                index += 2;
            }
            "--timeout" => {
                timeout = args
                    .get(index + 1)
                    .and_then(|value| value.parse::<u32>().ok())
                    .unwrap_or(300);
                index += 2;
            }
            _ => index += 1,
        }
    }
    file.map(|file| (file, timeout.clamp(5, 3600), selection_file))
}

fn read_batch(path: &str) -> Result<Vec<BatchRequest>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("could not read {path}: {error}"))?;
    let requests: Vec<BatchRequest> =
        serde_json::from_str(&text).map_err(|error| format!("invalid request file: {error}"))?;
    for request in &requests {
        if Mode::parse(&request.mode).is_none() {
            return Err(format!("invalid mode in request file: {}", request.mode));
        }
    }
    Ok(requests)
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Read => "read",
        Mode::Write => "write",
        Mode::Tmpfs => "tmpfs",
    }
}

fn run_batch(requests: Vec<BatchRequest>, timeout: u32, selection_file: Option<String>) {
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

    let aggregate = if requests.iter().any(|request| request.mode == "write") {
        Mode::Write
    } else if requests.iter().any(|request| request.mode == "tmpfs") {
        Mode::Tmpfs
    } else {
        Mode::Read
    };
    let count = requests.len();

    let window = gtk::Window::builder()
        .title("UnBox Access Requests")
        .default_width(580)
        .default_height(640)
        .resizable(false)
        .build();
    window.set_modal(true);

    let decision = Rc::new(Cell::new(1));
    let main_loop = glib::MainLoop::new(None, false);
    let deny_reason = Rc::new(RefCell::new(None::<String>));

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let accent = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    accent.set_height_request(3);
    accent.add_css_class("accent");
    accent.add_css_class(aggregate.accent());
    root.append(&accent);

    let main_content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    main_content.set_vexpand(true);
    main_content.set_margin_top(16);
    main_content.set_margin_bottom(16);
    main_content.set_margin_start(20);
    main_content.set_margin_end(20);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let icon = gtk::Image::from_icon_name(aggregate.icon());
    icon.set_pixel_size(34);
    icon.add_css_class(aggregate.icon_class());
    icon.set_valign(gtk::Align::Start);
    header.append(&icon);
    let titles = gtk::Box::new(gtk::Orientation::Vertical, 2);
    titles.set_hexpand(true);
    titles.append(&label(&format!("{count} access requests"), "title"));
    titles.append(&label(
        &format!("The agent wants access to {count} folders. Only you can approve."),
        "subtitle",
    ));
    header.append(&titles);
    main_content.append(&header);

    let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let mut checks = Vec::with_capacity(requests.len());
    for request in &requests {
        let mode = Mode::parse(&request.mode).unwrap_or(aggregate);
        let card = card();
        card.add_css_class(mode.severity());
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let badge = label(
            &format!("{} ACCESS", mode_name(mode).to_uppercase()),
            "eyebrow",
        );
        badge.set_hexpand(true);
        top.append(&badge);
        let check = gtk::CheckButton::with_label("Approve");
        check.set_active(true);
        check.set_tooltip_text(Some("Include this path in the approval"));
        top.append(&check);
        checks.push(check);
        card.append(&top);
        card.append(&label(&request.path, "path"));
        if !request.reason.trim().is_empty() {
            card.append(&label(&request.reason, "reason"));
        }
        if let Some(size) = request.tmpfs_size_mb {
            card.append(&label(
                &format!("Temporary space: up to {size} MiB."),
                "scope",
            ));
        }
        list.append(&card);
    }
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .min_content_height(460)
        .max_content_height(480)
        .child(&list)
        .build();
    scroll.set_vexpand(true);
    main_content.append(&scroll);

    if let Some(warning) = requests
        .iter()
        .find_map(|request| sensitive_warning(&request.path))
    {
        main_content.append(&label(warning, "danger"));
    }

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let deny = gtk::Button::with_label("Deny");
    deny.set_size_request(84, 34);
    let allow = gtk::Button::with_label(&format!("Allow all {count}"));
    allow.set_size_request(168, 34);
    allow.add_css_class(match aggregate {
        Mode::Write => "destructive-action",
        Mode::Read | Mode::Tmpfs => "suggested-action",
    });
    buttons.append(&deny);
    buttons.append(&allow);
    main_content.append(&buttons);

    let checks = Rc::new(checks);
    let update_allow: Rc<dyn Fn()> = {
        let allow = allow.clone();
        let checks = checks.clone();
        Rc::new(move || {
            let selected = checks.iter().filter(|check| check.is_active()).count();
            if selected == 0 {
                allow.set_sensitive(false);
                allow.set_label("Select a path");
            } else if selected == checks.len() {
                allow.set_sensitive(true);
                allow.set_label(&format!("Allow all {}", checks.len()));
            } else {
                allow.set_sensitive(true);
                allow.set_label(&format!("Allow selected ({selected})"));
            }
        })
    };
    for check in checks.iter() {
        let update_allow = update_allow.clone();
        check.connect_toggled(move |_| update_allow());
    }
    update_allow();

    let deny_page = gtk::Box::new(gtk::Orientation::Vertical, 10);
    deny_page.set_margin_top(16);
    deny_page.set_margin_bottom(16);
    deny_page.set_margin_start(20);
    deny_page.set_margin_end(20);
    let deny_header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let deny_icon = gtk::Image::from_icon_name("process-stop-symbolic");
    deny_icon.set_pixel_size(34);
    deny_icon.add_css_class("icon-write");
    deny_icon.set_valign(gtk::Align::Start);
    deny_header.append(&deny_icon);
    let deny_titles = gtk::Box::new(gtk::Orientation::Vertical, 2);
    deny_titles.set_hexpand(true);
    deny_titles.append(&label("Deny these requests", "title"));
    deny_titles.append(&label(
        "The agent will see your reason if you add one.",
        "subtitle",
    ));
    deny_header.append(&deny_titles);
    deny_page.append(&deny_header);
    let deny_card = card();
    deny_card.append(&label("REASON", "eyebrow"));
    let entry = gtk::Entry::new();
    entry.set_placeholder_text(Some("Optional reason"));
    entry.set_max_length(240);
    entry.set_hexpand(true);
    deny_card.append(&entry);
    let no_reason = gtk::CheckButton::with_label("Don't share a reason");
    deny_card.append(&no_reason);
    deny_page.append(&deny_card);
    let deny_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    deny_buttons.set_halign(gtk::Align::End);
    let back = gtk::Button::with_label("Back");
    back.set_size_request(84, 34);
    let deny_final = gtk::Button::with_label("Deny all");
    deny_final.set_size_request(140, 34);
    deny_final.add_css_class("destructive-action");
    deny_buttons.append(&back);
    deny_buttons.append(&deny_final);
    deny_page.append(&deny_buttons);

    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(120);
    stack.set_vhomogeneous(false);
    stack.add_named(&main_content, Some("main"));
    stack.add_named(&deny_page, Some("deny"));
    root.append(&stack);
    let selection = Rc::new(RefCell::new(Vec::<String>::new()));
    window.set_child(Some(&root));

    {
        let stack = stack.clone();
        let entry = entry.clone();
        let no_reason = no_reason.clone();
        deny.connect_clicked(move |_| {
            stack.set_visible_child_name("deny");
            if !no_reason.is_active() {
                entry.grab_focus();
            }
        });
    }
    {
        let decision = decision.clone();
        let main_loop = main_loop.clone();
        let checks = checks.clone();
        let requests = requests.clone();
        let selected_store = selection.clone();
        allow.connect_clicked(move |_| {
            let ids: Vec<String> = checks
                .iter()
                .zip(requests.iter())
                .filter(|(check, _)| check.is_active())
                .map(|(_, request)| request.id.clone())
                .filter(|id| !id.is_empty())
                .collect();
            if ids.is_empty() {
                return;
            }
            *selected_store.borrow_mut() = ids;
            decision.set(0);
            main_loop.quit();
        });
    }
    {
        let stack = stack.clone();
        let deny = deny.clone();
        back.connect_clicked(move |_| {
            stack.set_visible_child_name("main");
            deny.grab_focus();
        });
    }
    {
        let reason = deny_reason.clone();
        let decision = decision.clone();
        let main_loop = main_loop.clone();
        let entry = entry.clone();
        let no_reason = no_reason.clone();
        deny_final.connect_clicked(move |_| {
            let text = entry.text().trim().to_string();
            *reason.borrow_mut() = if no_reason.is_active() || text.is_empty() {
                None
            } else {
                Some(text)
            };
            decision.set(1);
            main_loop.quit();
        });
    }
    {
        let deny_final = deny_final.clone();
        entry.connect_activate(move |_| deny_final.emit_clicked());
    }
    {
        let entry = entry.clone();
        let deny_final = deny_final.clone();
        no_reason.connect_toggled(move |checkbox| {
            entry.set_sensitive(!checkbox.is_active());
            if checkbox.is_active() {
                deny_final.grab_focus();
            } else {
                entry.grab_focus();
            }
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
        glib::timeout_add_seconds_local(timeout, move || {
            decision.set(5);
            main_loop.quit();
            glib::ControlFlow::Break
        });
    }
    {
        let stack = stack.clone();
        let entry = entry.clone();
        let deny_final = deny_final.clone();
        let decision = decision.clone();
        let main_loop = main_loop.clone();
        let controller = gtk::EventControllerKey::new();
        controller.connect_key_pressed(move |_, keyval, _, _| match keyval {
            gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter => {
                if stack.visible_child_name().as_deref() == Some("deny") {
                    deny_final.emit_clicked();
                } else {
                    stack.set_visible_child_name("deny");
                    entry.grab_focus();
                }
                glib::Propagation::Stop
            }
            gtk::gdk::Key::Escape => {
                if stack.visible_child_name().as_deref() == Some("deny") {
                    stack.set_visible_child_name("main");
                } else {
                    decision.set(1);
                    main_loop.quit();
                }
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        });
        window.add_controller(controller);
    }

    scroll.vadjustment().set_value(0.0);
    configure_overlay(&window);
    window.present();
    {
        let deny = deny.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(200), move || {
            deny.grab_focus();
        });
    }
    main_loop.run();
    if decision.get() == 1
        && let Some(reason) = deny_reason.borrow().as_deref()
    {
        println!("{reason}");
    }
    if decision.get() == 0
        && let Some(path) = selection_file
    {
        let ids = selection.borrow().clone();
        let bytes = serde_json::to_vec(&ids).unwrap_or_default();
        let result = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut file| file.write_all(&bytes));
        if let Err(error) = result {
            eprintln!("unbox-approval: could not write selection: {error}");
            process::exit(2);
        }
    }
    process::exit(decision.get());
}

fn configure_overlay(window: &gtk::Window) {
    use gtk4_layer_shell::{KeyboardMode, Layer, LayerShell};
    window.init_layer_shell();
    window.set_namespace(Some("unbox-approval"));
    window.set_layer(Layer::Overlay);
    window.set_keyboard_mode(KeyboardMode::OnDemand);
    window.set_exclusive_zone(0);
}

fn sensitive_warning(path: &str) -> Option<&'static str> {
    let path = path.to_lowercase();
    let sensitive = [
        "/.ssh",
        "/.gnupg",
        "/.password-store",
        "/.config",
        "/.local/share/keyrings",
        "/.netrc",
        "/.git-credentials",
        "/.env",
        ".pem",
        ".key",
        "id_rsa",
        "id_ed25519",
    ];
    sensitive
        .iter()
        .any(|needle| path.contains(needle))
        .then_some("This path may contain credentials or secrets. Grant only what the task needs.")
}

fn parse_args() -> Result<Args, String> {
    parse_args_from(env::args().skip(1))
}

fn parse_args_from<I: Iterator<Item = String>>(mut args: I) -> Result<Args, String> {
    let mut path = None;
    let mut mode = None;
    let mut reason = None;
    let mut timeout = 300u32;
    let mut tmpfs_size_mb = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--path" => path = args.next(),
            "--mode" => mode = args.next().and_then(|value| Mode::parse(&value)),
            "--reason" => reason = args.next(),
            "--timeout" => {
                timeout = args
                    .next()
                    .and_then(|value| value.parse::<u32>().ok())
                    .unwrap_or(300);
            }
            "--tmpfs-size-mb" => {
                tmpfs_size_mb = args
                    .next()
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|size| *size > 0);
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
        timeout: timeout.clamp(5, 3600),
        tmpfs_size_mb,
    })
}

fn card() -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 4);
    card.add_css_class("card");
    card.set_hexpand(true);
    card
}

fn label(text: &str, class: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_focusable(false);
    label.add_css_class(class);
    label
}

#[cfg(test)]
mod tests {
    use super::{Mode, parse_args_from, read_batch};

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
    fn reads_a_batch_file() {
        let path = std::env::temp_dir().join(format!(
            "unbox-approval-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(
            &path,
            r#"[{"path":"/home/u/a","mode":"read","reason":"a"},{"path":"/home/u/b","mode":"tmpfs","reason":"b","tmpfs_size_mb":128}]"#,
        )
        .unwrap();
        let requests = read_batch(path.to_str().unwrap()).unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].mode, "tmpfs");
        assert_eq!(requests[1].tmpfs_size_mb, Some(128));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn clamps_the_timeout() {
        let parsed = args(&["--path", "/home/u/p", "--mode", "read", "--timeout", "0"]).unwrap();
        assert_eq!(parsed.timeout, 5);
    }
}
