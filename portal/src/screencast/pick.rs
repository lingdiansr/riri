use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gtk4::gdk::Display;
use gtk4::prelude::*;
use gtk4::{
    gio, glib, Align, Application, ApplicationWindow, Box as GtkBox, CssProvider, Label, ListBox,
    Orientation, PolicyType, ScrolledWindow, SelectionMode, STYLE_PROVIDER_PRIORITY_APPLICATION,
};
#[allow(unused_imports)]
use libadwaita::prelude::*;
use libadwaita::{ActionRow, HeaderBar, ViewStack, ViewSwitcher, ViewSwitcherPolicy};

use crate::niri_ipc::{NiriOutput, NiriWindow};

const PICKER_APP_ID: &str = "io.github.niri.screenshare.picker";

#[derive(Debug, Clone)]
pub enum PickerChoice {
    Monitor(String),
    Window(u64),
    /// All displays listed by the picker at the time the user chose them.
    AllMonitors,
    /// The user approved a remote-control request.
    ApproveRemote,
}

#[derive(Clone)]
struct DisplayItem {
    name: String,
    width: i32,
    height: i32,
}

#[derive(Clone)]
struct WindowItem {
    id: u64,
    title: String,
    app_id: String,
    width: i32,
    height: i32,
}

/// Cancellation is sticky even if Close arrives before the child is spawned.
#[derive(Default)]
pub struct PickerChild {
    child: Option<std::process::Child>,
    cancelled: bool,
}

pub type PickerChildSlot = Arc<std::sync::Mutex<PickerChild>>;

pub fn show_picker_cancellable(
    outputs: &[NiriOutput],
    windows: &[NiriWindow],
    multiple: bool,
    child_slot: PickerChildSlot,
) -> Option<PickerChoice> {
    let displays: Vec<DisplayItem> = outputs.iter().map(DisplayItem::from).collect();
    let wins: Vec<WindowItem> = windows.iter().map(WindowItem::from).collect();

    if displays.is_empty() && wins.is_empty() {
        return None;
    }

    // Serialize spawning with cancellation so a closed request cannot leave a
    // newly spawned chooser behind. Release the lock before writing its input.
    let (stdin, stdout) = {
        let mut slot = child_slot.lock().ok()?;
        if slot.cancelled {
            return None;
        }
        // Even one possible target still requires explicit user consent.
        let bin = picker_bin();
        let mut child = match Command::new(&bin)
            .arg("--picker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                tracing::error!("failed to spawn picker {}: {e}", bin.display());
                return None;
            }
        };
        let pipes = (child.stdin.take(), child.stdout.take());
        slot.child = Some(child);
        pipes
    };

    if let Some(mut stdin) = stdin {
        if let Err(e) = write_picker_targets(&mut stdin, &displays, &wins, multiple) {
            tracing::error!("failed to write picker targets: {e}");
            kill_slotted_picker(&child_slot);
            return None;
        }
    }

    let status = loop {
        let finished = {
            let mut slot = child_slot.lock().ok()?;
            let child = slot.child.as_mut()?;
            match child.try_wait() {
                Ok(Some(status)) => {
                    slot.child.take();
                    Some(Ok(status))
                }
                Ok(None) => None,
                Err(e) => Some(Err(e)),
            }
        };
        match finished {
            Some(result) => break result,
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };

    let status = match status {
        Ok(status) => status,
        Err(e) => {
            tracing::info!("picker wait ended: {e}");
            kill_slotted_picker(&child_slot);
            return None;
        }
    };

    if !status.success() || child_slot.lock().ok()?.cancelled {
        tracing::info!("picker exited with {status}");
        return None;
    }

    let stdout = stdout?;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let line = line.trim();
        if let Some(name) = line.strip_prefix("M:") {
            return Some(PickerChoice::Monitor(name.to_string()));
        }
        if let Some(id) = line.strip_prefix("W:") {
            if let Ok(id) = id.parse::<u64>() {
                return Some(PickerChoice::Window(id));
            }
        }
        if line == "ALL" {
            return Some(PickerChoice::AllMonitors);
        }
    }
    None
}

pub fn kill_slotted_picker(slot: &PickerChildSlot) {
    if let Ok(mut slot) = slot.lock() {
        slot.cancelled = true;
        if let Some(mut child) = slot.child.take() {
            tracing::info!("killing in-flight picker pid={}", child.id());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// CLI entry for `--picker` / `--debug-picker`. Targets from stdin, else niri IPC.
pub fn run_picker_process() -> Option<PickerChoice> {
    let (displays, windows, multiple) = read_targets_or_query_niri();
    run_gtk_application(displays, windows, multiple)
}

/// Everything the remote-control confirmation shows the user.
///
/// One dialog covers the whole scope: who is asking, what will be visible, which devices they get,
/// and what happens to the local screens. Splitting this across several prompts would let a user
/// approve input without ever seeing that the desktop is being hidden.
#[derive(Debug, Clone, Default)]
pub struct RemoteConfirm {
    pub app_id: String,
    pub target: String,
    /// "keyboard", "pointer", "keyboard and pointer", or "none".
    pub devices: String,
    pub private_screen: bool,
    /// Requested frame, when the session named one.
    pub width: Option<u16>,
    pub height: Option<u16>,
    /// True when the scale was chosen automatically rather than by the user.
    pub auto_scale: bool,
    /// Whether the dialog offers to remember this decision.
    pub allow_remember: bool,
}

/// Runs the remote-control confirmation in this process (`--confirm-remote`).
pub fn run_remote_confirm_process() -> Option<(PickerChoice, bool)> {
    let confirm = read_remote_confirm_from_stdin()?;
    let allow_remember = confirm.allow_remember;
    run_remote_confirmation(confirm, allow_remember)
}

fn read_remote_confirm_from_stdin() -> Option<RemoteConfirm> {
    use std::io::BufRead;

    let stdin = std::io::stdin();
    let mut confirm = RemoteConfirm::default();

    for line in stdin.lock().lines() {
        let line = line.ok()?;
        if line == "END" {
            break;
        }
        let (key, value) = line.split_once('=')?;
        match key {
            "app" => confirm.app_id = unescape_field(value),
            "target" => confirm.target = unescape_field(value),
            "devices" => confirm.devices = unescape_field(value),
            "private" => confirm.private_screen = value == "1",
            "width" => confirm.width = value.parse().ok(),
            "height" => confirm.height = value.parse().ok(),
            "auto-scale" => confirm.auto_scale = value == "1",
            "allow-remember" => confirm.allow_remember = value == "1",
            _ => (),
        }
    }

    Some(confirm)
}

/// The user's answer to the remote-control confirmation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConfirmAnswer {
    pub approved: bool,
    pub remember: bool,
}

impl ConfirmAnswer {
    pub const DENY: Self = Self {
        approved: false,
        remember: false,
    };
}

pub fn show_remote_confirm_cancellable(
    confirm: RemoteConfirm,
    allow_remember: bool,
    child_slot: PickerChildSlot,
) -> ConfirmAnswer {
    let bin = picker_bin();
    let (stdin, stdout) = {
        let mut slot = match child_slot.lock() {
            Ok(slot) => slot,
            Err(_) => return ConfirmAnswer::DENY,
        };
        if slot.cancelled {
            return ConfirmAnswer::DENY;
        }
        let mut child = match Command::new(&bin)
            .arg("--confirm-remote")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                tracing::error!("failed to spawn confirmation {}: {err}", bin.display());
                return ConfirmAnswer::DENY;
            }
        };
        let pipes = (child.stdin.take(), child.stdout.take());
        slot.child = Some(child);
        pipes
    };

    if let Some(mut stdin) = stdin {
        if let Err(err) = write_remote_confirm(&mut stdin, &confirm, allow_remember) {
            tracing::error!("failed to send the confirmation request: {err}");
            kill_slotted_picker(&child_slot);
            return ConfirmAnswer::DENY;
        }
    }

    let status = loop {
        if child_slot.lock().map(|slot| slot.cancelled).unwrap_or(true) {
            return ConfirmAnswer::DENY;
        }
        let finished = {
            let mut slot = match child_slot.lock() {
                Ok(slot) => slot,
                Err(_) => return ConfirmAnswer::DENY,
            };
            let Some(child) = slot.child.as_mut() else {
                return ConfirmAnswer::DENY;
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    slot.child.take();
                    Some(Ok(status))
                }
                Ok(None) => None,
                Err(e) => Some(Err(e)),
            }
        };
        match finished {
            Some(Ok(status)) => break status,
            Some(Err(err)) => {
                tracing::error!("confirmation process failed: {err}");
                kill_slotted_picker(&child_slot);
                return ConfirmAnswer::DENY;
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };

    if !status.success() {
        return ConfirmAnswer::DENY;
    }
    let stdout = match stdout {
        Some(stdout) => stdout,
        None => return ConfirmAnswer::DENY,
    };
    let text = BufReader::new(stdout)
        .lines()
        .map_while(Result::ok)
        .collect::<Vec<_>>()
        .join("\n");
    parse_confirm_answer(&text).unwrap_or(ConfirmAnswer::DENY)
}

fn parse_confirm_answer(stdout: &str) -> Option<ConfirmAnswer> {
    stdout.lines().find_map(|line| {
        line.trim()
            .strip_prefix("A:")
            .map(|remember| ConfirmAnswer {
                approved: true,
                remember: remember.trim() == "1",
            })
    })
}

/// Shows the remote-control confirmation and returns the user's answer and remember flag.
pub fn run_remote_confirmation(
    confirm: RemoteConfirm,
    allow_remember: bool,
) -> Option<(PickerChoice, bool)> {
    let approved: Rc<RefCell<Option<(PickerChoice, bool)>>> = Rc::new(RefCell::new(None));

    let app = Application::builder()
        .application_id(PICKER_APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let approved_activate = approved.clone();
    app.connect_activate(move |app| {
        build_remote_confirmation(
            app,
            confirm.clone(),
            allow_remember,
            approved_activate.clone(),
        );
    });

    let exit = app.run_with_args::<&str>(&[]);
    if exit != glib::ExitCode::SUCCESS {
        tracing::warn!("remote confirmation exited with {exit:?}");
    }

    let choice = approved.borrow().clone();
    choice
}

fn build_remote_confirmation(
    app: &Application,
    confirm: RemoteConfirm,
    allow_remember: bool,
    approved: Rc<RefCell<Option<(PickerChoice, bool)>>>,
) {
    let _ = libadwaita::init();

    let window = ApplicationWindow::builder()
        .application(app)
        .title("Remote Control Request")
        .default_width(480)
        .build();

    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    content.set_margin_top(18);
    content.set_margin_bottom(18);
    content.set_margin_start(18);
    content.set_margin_end(18);

    let heading = Label::new(Some("Allow remote control?"));
    heading.add_css_class("title-2");
    heading.set_halign(gtk4::Align::Start);
    content.append(&heading);

    let who = if confirm.app_id.trim().is_empty() {
        "An application with unknown identity".to_owned()
    } else {
        format!("\"{}\"", confirm.app_id)
    };
    content.append(&empty_label(&who));

    let target = if confirm.target.trim().is_empty() {
        if confirm.private_screen {
            "a private screen created for this session".to_owned()
        } else {
            "the desktop".to_owned()
        }
    } else if confirm.target.contains(", ") {
        format!("screens {}", confirm.target)
    } else {
        format!("screen {}", confirm.target)
    };
    content.append(&empty_label(&format!(
        "will see {target} and control this computer with: {}.",
        confirm.devices
    )));

    if !confirm.private_screen {
        content.append(&empty_label(
            "Your physical screens stay visible locally for the duration of the session.",
        ));
    }
    if confirm.private_screen {
        let mut detail = String::from(
            "Your physical screens will be turned off for the duration of the session. \
             They come back only after the lock screen is confirmed, and the session locks \
             when it ends.",
        );
        if let (Some(width), Some(height)) = (confirm.width, confirm.height) {
            detail.push_str(&format!(" The private screen is {width}x{height}."));
        }
        if confirm.auto_scale {
            detail.push_str(" Its scale is estimated from the requested size.");
        }
        content.append(&empty_label(&detail));
    }

    let scope = if confirm.devices.contains("keyboard") {
        "This grants the remote side your keyboard, including shortcuts. \
         Only allow it for a person you would let sit at this machine."
    } else {
        "This grants the remote side pointer control over the desktop."
    };
    let warning = empty_label(scope);
    warning.add_css_class("dim-label");
    content.append(&warning);

    let remember = gtk4::CheckButton::with_label("Remember this choice for this application");
    remember.set_active(true);
    if !allow_remember {
        remember.set_sensitive(false);
        remember.set_active(false);
        let tooltip = if confirm.private_screen {
            "A private screen always asks again because it hides your physical screens"
        } else {
            "Sharing more than one screen always asks again"
        };
        remember.set_tooltip_text(Some(tooltip));
    }
    content.append(&remember);

    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);

    let deny = gtk4::Button::with_label("Deny");
    let approve = gtk4::Button::with_label("Allow");
    approve.add_css_class("suggested-action");
    buttons.append(&deny);
    buttons.append(&approve);
    content.append(&buttons);

    // This is a plain GTK window, not a libadwaita one, so the child is set directly.
    window.set_child(Some(&content));

    let deny_window = window.clone();
    let deny_result = approved.clone();
    deny.connect_clicked(move |_| {
        // Denying leaves the slot empty, which every caller reads as "cancelled".
        deny_result.borrow_mut().take();
        deny_window.close();
    });

    let approve_window = window.clone();
    let remember_check = remember.clone();
    approve.connect_clicked(move |_| {
        let remember = allow_remember && remember_check.is_active();
        *approved.borrow_mut() = Some((PickerChoice::ApproveRemote, remember));
        approve_window.close();
    });

    window.connect_close_request(move |_| {
        // Closing the window is a refusal, never a silent approval.
        glib::Propagation::Proceed
    });

    window.present();
}

fn picker_bin() -> PathBuf {
    // Prefer argv[0] so a Nix GApps wrapper is reused when packaged.
    if let Some(arg0) = std::env::args_os().next() {
        let p = PathBuf::from(arg0);
        if p.exists() {
            return p;
        }
    }
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("niri-screenshare"))
}

/// Writes a remote-control confirmation request to the picker child's stdin.
fn write_remote_confirm(
    out: &mut impl Write,
    confirm: &RemoteConfirm,
    allow_remember: bool,
) -> std::io::Result<()> {
    writeln!(out, "app={}", escape_field(&confirm.app_id))?;
    writeln!(out, "target={}", escape_field(&confirm.target))?;
    writeln!(out, "devices={}", escape_field(&confirm.devices))?;
    writeln!(out, "private={}", u8::from(confirm.private_screen))?;
    if let Some(width) = confirm.width {
        writeln!(out, "width={width}")?;
    }
    if let Some(height) = confirm.height {
        writeln!(out, "height={height}")?;
    }
    writeln!(out, "auto-scale={}", u8::from(confirm.auto_scale))?;
    writeln!(out, "allow-remember={}", u8::from(allow_remember))?;
    writeln!(out, "END")?;
    out.flush()
}

fn write_picker_targets(
    out: &mut impl Write,
    displays: &[DisplayItem],
    windows: &[WindowItem],
    multiple: bool,
) -> std::io::Result<()> {
    // D:name\tw\th  W:id\ttitle\tapp\tw\th  END
    for d in displays {
        writeln!(
            out,
            "D:{}\t{}\t{}",
            escape_field(&d.name),
            d.width,
            d.height
        )?;
    }
    for w in windows {
        writeln!(
            out,
            "W:{}\t{}\t{}\t{}\t{}",
            w.id,
            escape_field(&w.title),
            escape_field(&w.app_id),
            w.width,
            w.height
        )?;
    }
    if multiple {
        writeln!(out, "MULTIPLE")?;
    }
    writeln!(out, "END")?;
    out.flush()
}

fn escape_field(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
}

fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn read_targets_or_query_niri() -> (Vec<DisplayItem>, Vec<WindowItem>, bool) {
    if let Some(targets) = read_targets_from_stdin() {
        return targets;
    }
    let displays = crate::niri_ipc::list_outputs()
        .unwrap_or_default()
        .iter()
        .map(DisplayItem::from)
        .collect();
    let windows = crate::niri_ipc::list_windows()
        .unwrap_or_default()
        .iter()
        .map(WindowItem::from)
        .collect();
    (displays, windows, false)
}

fn read_targets_from_stdin() -> Option<(Vec<DisplayItem>, Vec<WindowItem>, bool)> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return None;
    }
    let stdin = std::io::stdin();
    let lines = stdin.lock().lines().map_while(Result::ok);
    parse_targets(lines)
}

fn parse_targets(
    lines: impl Iterator<Item = String>,
) -> Option<(Vec<DisplayItem>, Vec<WindowItem>, bool)> {
    let mut displays = Vec::new();
    let mut windows = Vec::new();
    let mut multiple = false;
    for line in lines {
        let line = line.trim_end().to_string();
        if line == "MULTIPLE" {
            multiple = true;
            continue;
        }
        if line == "END" {
            if displays.is_empty() && windows.is_empty() {
                return None;
            }
            return Some((displays, windows, multiple));
        }
        if let Some(rest) = line.strip_prefix("D:") {
            let parts: Vec<&str> = rest.split('\t').collect();
            if parts.len() >= 3 {
                displays.push(DisplayItem {
                    name: unescape_field(parts[0]),
                    width: parts[1].parse().unwrap_or(0),
                    height: parts[2].parse().unwrap_or(0),
                });
            }
        } else if let Some(rest) = line.strip_prefix("W:") {
            let parts: Vec<&str> = rest.split('\t').collect();
            if parts.len() >= 5 {
                if let Ok(id) = parts[0].parse::<u64>() {
                    windows.push(WindowItem {
                        id,
                        title: unescape_field(parts[1]),
                        app_id: unescape_field(parts[2]),
                        width: parts[3].parse().unwrap_or(0),
                        height: parts[4].parse().unwrap_or(0),
                    });
                }
            }
        }
    }
    None
}

fn run_gtk_application(
    displays: Vec<DisplayItem>,
    windows: Vec<WindowItem>,
    multiple: bool,
) -> Option<PickerChoice> {
    let result: Rc<RefCell<Option<PickerChoice>>> = Rc::new(RefCell::new(None));

    let app = Application::builder()
        .application_id(PICKER_APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let result_activate = result.clone();
    app.connect_activate(move |app| {
        build_and_present(
            app,
            displays.clone(),
            windows.clone(),
            multiple,
            result_activate.clone(),
        );
    });

    let exit = app.run_with_args::<&str>(&[]);
    if exit != glib::ExitCode::SUCCESS {
        tracing::warn!("picker gtk application exited with {exit:?}");
    }

    let choice = result.borrow().clone();
    choice
}

fn build_and_present(
    app: &Application,
    displays: Vec<DisplayItem>,
    windows: Vec<WindowItem>,
    multiple: bool,
    result: Rc<RefCell<Option<PickerChoice>>>,
) {
    let _ = libadwaita::init();

    let selection: Rc<RefCell<Option<PickerChoice>>> = Rc::new(RefCell::new(None));

    let window = ApplicationWindow::builder()
        .application(app)
        .title("Screen Sharing")
        .default_width(520)
        .default_height(480)
        .build();

    let header = HeaderBar::new();

    let stack = ViewStack::new();
    stack.set_vexpand(true);

    let switcher = ViewSwitcher::builder()
        .stack(&stack)
        .policy(ViewSwitcherPolicy::Wide)
        .build();
    header.set_title_widget(Some(&switcher));

    let display_list = build_display_list(&displays, &selection, multiple);
    let display_scroll = ScrolledWindow::builder()
        .child(&display_list)
        .hscrollbar_policy(PolicyType::Never)
        .vexpand(true)
        .build();
    let displays_page = stack.add_titled(&display_scroll, Some("displays"), "Displays");
    displays_page.set_icon_name(Some("video-display-symbolic"));

    let window_list = build_window_list(&windows, &selection);
    let window_scroll = ScrolledWindow::builder()
        .child(&window_list)
        .hscrollbar_policy(PolicyType::Never)
        .vexpand(true)
        .build();
    let windows_page = stack.add_titled(&window_scroll, Some("windows"), "Windows");
    windows_page.set_icon_name(Some("window-symbolic"));

    stack.set_visible_child_name(initial_page(!displays.is_empty(), !windows.is_empty()));

    let cancel = gtk4::Button::with_label("Cancel");
    cancel.add_css_class("pill");
    let share = gtk4::Button::with_label("Share");
    share.add_css_class("pill");
    share.add_css_class("suggested-action");
    share.set_sensitive(false);

    let share_btn = share.clone();
    let selection_watch = selection.clone();
    glib::timeout_add_local(Duration::from_millis(100), move || {
        share_btn.set_sensitive(selection_watch.borrow().is_some());
        glib::ControlFlow::Continue
    });

    let button_row = GtkBox::new(Orientation::Horizontal, 12);
    button_row.set_halign(Align::End);
    button_row.set_margin_top(6);
    button_row.set_margin_bottom(12);
    button_row.set_margin_start(12);
    button_row.set_margin_end(12);
    button_row.append(&cancel);
    button_row.append(&share);

    let content = GtkBox::new(Orientation::Vertical, 0);
    content.append(&header);
    content.append(&stack);
    content.append(&button_row);
    window.set_child(Some(&content));

    let finish = Rc::new({
        let result = result.clone();
        let selection = selection.clone();
        let window = window.clone();
        move |accepted: bool| {
            if accepted {
                *result.borrow_mut() = selection.borrow().clone();
            }
            window.close();
        }
    });

    cancel.connect_clicked({
        let finish = finish.clone();
        move |_| finish(false)
    });
    share.connect_clicked({
        let finish = finish.clone();
        let selection = selection.clone();
        move |_| {
            if selection.borrow().is_some() {
                finish(true);
            }
        }
    });

    display_list.connect_row_activated({
        let finish = finish.clone();
        let selection = selection.clone();
        move |_, _| {
            if selection.borrow().is_some() {
                finish(true);
            }
        }
    });
    window_list.connect_row_activated({
        let finish = finish.clone();
        let selection = selection.clone();
        move |_, _| {
            if selection.borrow().is_some() {
                finish(true);
            }
        }
    });

    if let Some(display) = Display::default() {
        let provider = CssProvider::new();
        provider.load_from_data("headerbar { min-height: 48px; }");
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    // niri floats fixed-size windows at map time, so opening non-resizable makes
    // the picker come up floating instead of being tiled and moved afterwards.
    // Resizability is handed back once it is mapped; the floating state sticks.
    window.set_resizable(false);
    window.connect_map(|window| {
        let window = window.clone();
        glib::timeout_add_local_once(Duration::from_millis(150), move || {
            window.set_resizable(true);
        });
    });
    window.present();
}

/// Opens the picker on a tab with available targets. SelectSources filters
/// the lists to the requested source types, so an empty side is either
/// unrequested or has no currently available targets.
fn initial_page(has_displays: bool, has_windows: bool) -> &'static str {
    if !has_displays && has_windows {
        "windows"
    } else {
        "displays"
    }
}

fn build_display_list(
    displays: &[DisplayItem],
    selection: &Rc<RefCell<Option<PickerChoice>>>,
    multiple: bool,
) -> ListBox {
    let list = ListBox::new();
    list.set_selection_mode(SelectionMode::Single);
    list.add_css_class("boxed-list");
    list.set_margin_top(12);
    list.set_margin_bottom(12);
    list.set_margin_start(12);
    list.set_margin_end(12);

    if displays.is_empty() {
        list.append(&empty_label("No displays found"));
        return list;
    }

    for d in displays {
        let row = ActionRow::builder()
            .title(&d.name)
            .subtitle(format!("{}×{}", d.width, d.height))
            .activatable(true)
            .selectable(true)
            .build();
        list.append(&row);
    }
    let allow_all = multiple && displays.len() >= 2;
    if allow_all {
        let names = displays
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let row = ActionRow::builder()
            .title("All displays")
            .subtitle(names)
            .activatable(true)
            .selectable(true)
            .build();
        list.append(&row);
    }

    let items = displays.to_vec();
    let selection = selection.clone();
    list.connect_row_selected(move |_, row| {
        let Some(row) = row else { return };
        let index = row.index() as usize;
        if allow_all && index == items.len() {
            *selection.borrow_mut() = Some(PickerChoice::AllMonitors);
            return;
        }
        if let Some(d) = items.get(index) {
            *selection.borrow_mut() = Some(PickerChoice::Monitor(d.name.clone()));
        }
    });

    list
}

fn build_window_list(
    windows: &[WindowItem],
    selection: &Rc<RefCell<Option<PickerChoice>>>,
) -> ListBox {
    let list = ListBox::new();
    list.set_selection_mode(SelectionMode::Single);
    list.add_css_class("boxed-list");
    list.set_margin_top(12);
    list.set_margin_bottom(12);
    list.set_margin_start(12);
    list.set_margin_end(12);

    if windows.is_empty() {
        list.append(&empty_label("No windows found"));
        return list;
    }

    for w in windows {
        let title = if w.title.is_empty() {
            w.app_id.clone()
        } else {
            w.title.clone()
        };
        let subtitle = if w.app_id.is_empty() || w.app_id == title {
            format!("{}×{}", w.width, w.height)
        } else {
            format!("{} · {}×{}", w.app_id, w.width, w.height)
        };
        let row = ActionRow::builder()
            .title(&title)
            .subtitle(subtitle)
            .activatable(true)
            .selectable(true)
            .build();
        list.append(&row);
    }

    let items = windows.to_vec();
    let selection = selection.clone();
    list.connect_row_selected(move |_, row| {
        let Some(row) = row else { return };
        if let Some(w) = items.get(row.index() as usize) {
            *selection.borrow_mut() = Some(PickerChoice::Window(w.id));
        }
    });

    list
}

fn empty_label(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("dim-label");
    label.set_margin_top(24);
    label.set_margin_bottom(24);
    label.set_halign(Align::Center);
    label
}

impl From<&NiriOutput> for DisplayItem {
    fn from(o: &NiriOutput) -> Self {
        Self {
            name: o.name.clone(),
            width: o.logical.width,
            height: o.logical.height,
        }
    }
}

impl From<&NiriWindow> for WindowItem {
    fn from(w: &NiriWindow) -> Self {
        Self {
            id: w.id,
            title: w.title.clone(),
            app_id: w.app_id.clone(),
            width: w.size.width,
            height: w.size.height,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_roundtrip_plain() {
        assert_eq!(unescape_field(&escape_field("hello")), "hello");
    }

    #[test]
    fn escape_roundtrip_special_chars() {
        let original = "tab\there\nnewline\\backslash";
        assert_eq!(unescape_field(&escape_field(original)), original);
    }

    #[test]
    fn escape_produces_tab_safe_output() {
        let escaped = escape_field("a\tb");
        assert!(!escaped.contains('\t'));
    }

    #[test]
    fn unescape_handles_trailing_backslash() {
        assert_eq!(unescape_field("end\\"), "end\\");
    }

    #[test]
    fn initial_page_prefers_windows_when_no_displays() {
        assert_eq!(initial_page(false, true), "windows");
    }

    #[test]
    fn initial_page_stays_on_displays_when_present() {
        assert_eq!(initial_page(true, true), "displays");
        assert_eq!(initial_page(true, false), "displays");
    }

    #[test]
    fn initial_page_falls_back_to_displays_when_empty() {
        assert_eq!(initial_page(false, false), "displays");
    }

    #[test]
    fn unescape_handles_unknown_escape() {
        assert_eq!(unescape_field("a\\xb"), "a\\xb");
    }

    #[test]
    fn confirm_answer_requires_explicit_allow_line() {
        assert_eq!(
            parse_confirm_answer("A:1\n"),
            Some(ConfirmAnswer {
                approved: true,
                remember: true
            })
        );
        assert_eq!(
            parse_confirm_answer("A:\n"),
            Some(ConfirmAnswer {
                approved: true,
                remember: false
            })
        );
        assert_eq!(
            parse_confirm_answer("A:0\n"),
            Some(ConfirmAnswer {
                approved: true,
                remember: false
            })
        );
        assert_eq!(parse_confirm_answer("noise\n"), None);
    }

    #[test]
    fn picker_targets_emit_multiple_before_end_and_parse_back() {
        let displays = vec![DisplayItem {
            name: "A".into(),
            width: 1920,
            height: 1080,
        }];
        let windows: Vec<WindowItem> = vec![];
        let mut out = Vec::new();
        write_picker_targets(&mut out, &displays, &windows, true).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.last(), Some(&"END"));
        assert_eq!(lines[lines.len() - 2], "MULTIPLE");

        let mut out = Vec::new();
        write_picker_targets(&mut out, &displays, &windows, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("MULTIPLE"));

        // Parser accepts both shapes.
        let parsed = parse_targets(
            "D:A\t1920\t1080\nMULTIPLE\nEND\n"
                .lines()
                .map(str::to_owned),
        );
        assert!(parsed.unwrap().2);
        let parsed = parse_targets("D:A\t1920\t1080\nEND\n".lines().map(str::to_owned));
        assert!(!parsed.unwrap().2);
    }

    #[test]
    fn remember_line_roundtrips_to_the_child() {
        let mut confirm = RemoteConfirm::default();
        confirm.allow_remember = true;
        let mut out = Vec::new();
        write_remote_confirm(&mut out, &confirm, true).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("allow-remember=1\n"));
        assert!(text.ends_with("END\n"));
    }
}
