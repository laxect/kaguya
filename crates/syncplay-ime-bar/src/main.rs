mod protocol;

use std::cell::RefCell;
use std::io::{self, BufRead, Write};
use std::rc::Rc;

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Application, ApplicationWindow, Box as GtkBox, CssProvider, Entry, EventControllerKey, Label,
    Orientation,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use protocol::{BarCommand, BarEvent};

const CSS: &str = r#"
window.syncplay-ime-window {
    background-color: transparent;
}
.ime-capsule {
    background-color: rgba(18, 18, 22, 0.90);
    border: 1px solid rgba(255, 255, 255, 0.18);
    border-radius: 12px;
    padding: 8px 14px;
    box-shadow: 0 8px 24px rgba(0, 0, 0, 0.55);
}
.ime-prompt {
    color: #9cdcfe;
    font-weight: 600;
    font-size: 13px;
    margin-right: 10px;
}
.ime-entry {
    background: transparent;
    color: #f4f4f6;
    caret-color: #9cdcfe;
    border: none;
    box-shadow: none;
    font-size: 14px;
    min-width: 460px;
}
.ime-entry:focus {
    outline: none;
    box-shadow: none;
}
"#;

struct UiState {
    app: Application,
    window: ApplicationWindow,
    prompt_label: Label,
    entry: Entry,
    active_mode: String,
}

thread_local! {
    static UI: RefCell<Option<Rc<RefCell<UiState>>>> = const { RefCell::new(None) };
}

fn emit_event(event: &BarEvent) {
    if let Ok(line) = serde_json::to_string(event) {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn hide_window(state: &mut UiState) {
    state.window.set_keyboard_mode(KeyboardMode::None);
    state.window.set_visible(false);
    state.entry.set_text("");
}

fn handle_command(cmd: BarCommand) {
    UI.with(|cell| {
        let Some(rc) = cell.borrow().clone() else {
            return;
        };
        let mut state = rc.borrow_mut();
        match cmd {
            BarCommand::Show {
                mode,
                prompt,
                initial,
            } => {
                let keep_existing =
                    state.window.is_visible() && state.active_mode == mode && initial.is_empty();
                state.active_mode = mode.clone();
                state.prompt_label.set_text(&prompt);
                state.entry.set_visibility(mode != "operator_auth");
                if !keep_existing {
                    state.entry.set_text(&initial);
                }
                state.window.set_keyboard_mode(KeyboardMode::Exclusive);
                state.window.set_visible(true);
                state.window.present();
                state.entry.grab_focus();
                if !keep_existing {
                    state.entry.set_position(-1);
                }
            }
            BarCommand::Hide => {
                hide_window(&mut state);
            }
            BarCommand::Quit => {
                hide_window(&mut state);
                state.app.quit();
            }
        }
    });
}

fn main() {
    if std::env::args().any(|arg| arg == "--check-protocol") {
        println!("syncplay-ime-bar protocol ok");
        return;
    }

    let app = Application::builder()
        .application_id("com.syncplay_mpv.ImeBar")
        .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    // Keep application alive even while the layer-shell window is hidden.
    let hold_guard = Rc::new(RefCell::new(None::<gtk4::gio::ApplicationHoldGuard>));
    let hold_for_activate = Rc::clone(&hold_guard);

    app.connect_activate(move |app| {
        let already_built = UI.with(|cell| cell.borrow().is_some());
        if already_built {
            return;
        }

        *hold_for_activate.borrow_mut() = Some(app.hold());

        let provider = CssProvider::new();
        provider.load_from_data(CSS);
        if let Some(display) = gdk::Display::default() {
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }

        let window = ApplicationWindow::builder()
            .application(app)
            .decorated(false)
            .resizable(false)
            .visible(false)
            .build();
        window.add_css_class("syncplay-ime-window");

        window.init_layer_shell();
        window.set_namespace("syncplay-ime-bar");
        window.set_layer(Layer::Overlay);
        window.set_anchor(Edge::Bottom, true);
        window.set_anchor(Edge::Left, false);
        window.set_anchor(Edge::Right, false);
        window.set_anchor(Edge::Top, false);
        window.set_margin(Edge::Bottom, 48);
        window.set_exclusive_zone(-1);
        window.set_keyboard_mode(KeyboardMode::None);

        let container = GtkBox::new(Orientation::Horizontal, 6);
        container.add_css_class("ime-capsule");

        let prompt_label = Label::new(Some("Chat:"));
        prompt_label.add_css_class("ime-prompt");

        let entry = Entry::new();
        entry.add_css_class("ime-entry");
        entry.set_hexpand(true);
        entry.set_placeholder_text(Some("Type message... (Enter to send, Esc to cancel)"));

        container.append(&prompt_label);
        container.append(&entry);
        window.set_child(Some(&container));

        let ui_state = Rc::new(RefCell::new(UiState {
            app: app.clone(),
            window: window.clone(),
            prompt_label,
            entry: entry.clone(),
            active_mode: "chat".to_string(),
        }));

        UI.with(|cell| {
            *cell.borrow_mut() = Some(Rc::clone(&ui_state));
        });

        let ui_for_activate = Rc::clone(&ui_state);
        entry.connect_activate(move |entry| {
            let text = entry.text().to_string();
            let mut state = ui_for_activate.borrow_mut();
            let mode = state.active_mode.clone();
            hide_window(&mut state);
            emit_event(&BarEvent::Submit { mode, text });
        });

        let key_ctrl = EventControllerKey::new();
        let ui_for_key = Rc::clone(&ui_state);
        key_ctrl.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                let mut state = ui_for_key.borrow_mut();
                let mode = state.active_mode.clone();
                hide_window(&mut state);
                emit_event(&BarEvent::Cancel { mode });
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(key_ctrl);

        emit_event(&BarEvent::Ready);

        std::thread::spawn(move || {
            let stdin = io::stdin();
            let mut lines = stdin.lock().lines();
            while let Some(Ok(line)) = lines.next() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(cmd) = serde_json::from_str::<BarCommand>(trimmed) {
                    glib::idle_add_once(move || handle_command(cmd));
                }
            }
            glib::idle_add_once(|| handle_command(BarCommand::Quit));
        });
    });

    app.run();
}
