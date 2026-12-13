mod config_protocol;
#[allow(dead_code)]
mod launcher_protocol;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::rc::Rc;

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, CssProvider,
    DropDown, Entry, EventControllerKey, Grid, Label, Notebook, Orientation, PasswordEntry,
    ScrolledWindow, SpinButton, StringList, TextView,
};

use config_protocol::{
    parse_lines, validate_config_payload, ConfigDefaultSection, ConfigPanelRequest,
    ConfigPanelResponse, ConfigPayload, ConfigPrivacyMode, ConfigServerProfile, ConfigSyncSection,
    ConfigUiSection,
};
use launcher_protocol::{parse_host_port, PUBLIC_SERVERS};

const CSS: &str = r#"
.config-title {
    font-size: 18px;
    font-weight: 700;
}
.config-subtitle {
    font-size: 12px;
    opacity: 0.78;
}
.config-error {
    color: #ff6b6b;
    font-size: 12px;
    font-weight: 600;
}
"#;

fn read_request_from_stdin() -> ConfigPanelRequest {
    let mut input = String::new();
    if io::stdin().read_to_string(&mut input).is_ok() {
        let trimmed = input.trim();
        if !trimmed.is_empty() {
            if let Ok(req) = serde_json::from_str::<ConfigPanelRequest>(trimmed) {
                return req;
            }
        }
    }
    ConfigPanelRequest::default()
}

fn emit_once(emitted: &Cell<bool>, response: &ConfigPanelResponse) {
    if emitted.replace(true) {
        return;
    }
    if let Ok(line) = serde_json::to_string(response) {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn make_right_label(text: &str) -> Label {
    let lbl = Label::new(Some(text));
    lbl.set_halign(Align::End);
    lbl
}

fn make_grid() -> Grid {
    let grid = Grid::new();
    grid.set_row_spacing(10);
    grid.set_column_spacing(12);
    grid.set_margin_top(14);
    grid.set_margin_bottom(14);
    grid.set_margin_start(14);
    grid.set_margin_end(14);
    grid
}

fn make_tab_box() -> GtkBox {
    let bx = GtkBox::new(Orientation::Vertical, 10);
    bx.set_margin_top(14);
    bx.set_margin_bottom(14);
    bx.set_margin_start(14);
    bx.set_margin_end(14);
    bx
}

fn make_spin(min: f64, max: f64, step: f64, digits: u32, value: f64) -> SpinButton {
    let spin = SpinButton::with_range(min, max, step);
    spin.set_digits(digits);
    spin.set_value(value);
    spin.set_hexpand(true);
    spin
}

fn make_privacy_dropdown(selected: ConfigPrivacyMode) -> DropDown {
    let labels: Vec<&str> = ConfigPrivacyMode::ALL.iter().map(|m| m.label()).collect();
    let dd = DropDown::from_strings(&labels);
    dd.set_selected(selected.to_index());
    dd.set_hexpand(true);
    dd
}

fn make_scrolled_textview(lines: &[String]) -> (ScrolledWindow, TextView) {
    let tv = TextView::new();
    tv.set_monospace(true);
    tv.set_top_margin(6);
    tv.set_bottom_margin(6);
    tv.set_left_margin(8);
    tv.set_right_margin(8);
    tv.buffer().set_text(&lines.join("\n"));

    let sw = ScrolledWindow::new();
    sw.set_has_frame(true);
    sw.set_vexpand(true);
    sw.set_min_content_height(110);
    sw.set_child(Some(&tv));
    (sw, tv)
}

fn read_textview(tv: &TextView) -> String {
    let buf = tv.buffer();
    buf.text(&buf.start_iter(), &buf.end_iter(), false)
        .to_string()
}

fn is_bare_modifier_key(key: gdk::Key) -> bool {
    matches!(
        key,
        gdk::Key::Shift_L
            | gdk::Key::Shift_R
            | gdk::Key::Control_L
            | gdk::Key::Control_R
            | gdk::Key::Alt_L
            | gdk::Key::Alt_R
            | gdk::Key::Meta_L
            | gdk::Key::Meta_R
            | gdk::Key::Super_L
            | gdk::Key::Super_R
            | gdk::Key::Hyper_L
            | gdk::Key::Hyper_R
            | gdk::Key::ISO_Level3_Shift
    )
}

fn format_gdk_shortcut(mods: gdk::ModifierType, key: gdk::Key) -> Option<String> {
    let key_part = if let Some(ch) = key.to_unicode().filter(|c| c.is_ascii_alphanumeric()) {
        ch.to_ascii_lowercase().to_string()
    } else {
        match key {
            gdk::Key::space => "Space".to_string(),
            gdk::Key::Return | gdk::Key::KP_Enter => "Return".to_string(),
            gdk::Key::Tab | gdk::Key::ISO_Left_Tab => "Tab".to_string(),
            gdk::Key::BackSpace => "BackSpace".to_string(),
            gdk::Key::Escape => "Escape".to_string(),
            gdk::Key::comma => "comma".to_string(),
            gdk::Key::period => "period".to_string(),
            gdk::Key::slash => "slash".to_string(),
            gdk::Key::minus => "minus".to_string(),
            gdk::Key::equal => "equal".to_string(),
            gdk::Key::plus => "plus".to_string(),
            _ => key
                .name()
                .map(|s| s.to_string())
                .filter(|s| s.chars().all(|c| c.is_ascii_graphic()))?,
        }
    };

    let mut parts = Vec::new();
    if mods.contains(gdk::ModifierType::CONTROL_MASK) {
        parts.push("Ctrl".to_string());
    }
    if mods.contains(gdk::ModifierType::ALT_MASK) {
        parts.push("Alt".to_string());
    }
    if mods.contains(gdk::ModifierType::SHIFT_MASK) {
        parts.push("Shift".to_string());
    }
    if mods.intersects(gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK) {
        parts.push("Super".to_string());
    }
    parts.push(key_part);
    Some(parts.join("+"))
}

fn main() {
    if std::env::args().any(|arg| arg == "--check-protocol") {
        println!("syncplay-config protocol ok");
        return;
    }

    let request = read_request_from_stdin();

    let app = Application::builder()
        .application_id("com.syncplay_mpv.Config")
        .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let emitted = Rc::new(Cell::new(false));
    let req_rc = Rc::new(request);

    let emitted_for_activate = Rc::clone(&emitted);
    let req_for_activate = Rc::clone(&req_rc);

    app.connect_activate(move |app| {
        if let Some(existing) = app.active_window() {
            existing.present();
            return;
        }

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
            .title("Syncplay-mpv — Settings")
            .default_width(580)
            .default_height(540)
            .resizable(true)
            .build();

        let root = GtkBox::new(Orientation::Vertical, 10);
        root.set_margin_top(14);
        root.set_margin_bottom(14);
        root.set_margin_start(16);
        root.set_margin_end(16);

        let title = Label::new(Some("Syncplay-mpv Settings"));
        title.add_css_class("config-title");
        title.set_halign(Align::Start);
        root.append(&title);

        let cfg = &req_for_activate.config;
        let profiles_state: Rc<RefCell<BTreeMap<String, ConfigServerProfile>>> =
            Rc::new(RefCell::new(cfg.profiles.clone()));
        let profile_names_state: Rc<RefCell<Vec<String>>> =
            Rc::new(RefCell::new(cfg.profiles.keys().cloned().collect()));
        let suppress_sync = Rc::new(Cell::new(false));

        let notebook = Notebook::new();
        notebook.set_vexpand(true);

        // --- Tab 1: General ---
        let general_grid = make_grid();
        let default_profile_dropdown =
            DropDown::new(Option::<StringList>::None, gtk4::Expression::NONE);
        default_profile_dropdown.set_hexpand(true);

        let require_tls_check = CheckButton::with_label("Require TLS (STARTTLS)");
        require_tls_check.set_active(cfg.default.require_tls);

        let auto_ready_check = CheckButton::with_label("Auto-ready on media load");
        auto_ready_check.set_active(cfg.default.auto_ready_on_load);

        let auto_play_ready_check = CheckButton::with_label("Auto-play when all users are ready");
        auto_play_ready_check.set_active(cfg.default.auto_play_when_all_ready);

        let ready_countdown_spin =
            make_spin(0.0, 60.0, 1.0, 0, cfg.default.ready_countdown_secs as f64);

        let pause_on_leave_check = CheckButton::with_label("Pause playback when a peer leaves");
        pause_on_leave_check.set_active(cfg.default.pause_on_leave);

        let show_launcher_check = CheckButton::with_label("Show startup launcher dialog");
        show_launcher_check.set_active(cfg.ui.show_launcher_on_start);

        let filename_privacy_dd = make_privacy_dropdown(cfg.default.filename_privacy);
        let filesize_privacy_dd = make_privacy_dropdown(cfg.default.filesize_privacy);

        general_grid.attach(&make_right_label("Default profile:"), 0, 0, 1, 1);
        general_grid.attach(&default_profile_dropdown, 1, 0, 1, 1);
        general_grid.attach(&make_right_label("Filename privacy:"), 0, 1, 1, 1);
        general_grid.attach(&filename_privacy_dd, 1, 1, 1, 1);
        general_grid.attach(&make_right_label("Filesize privacy:"), 0, 2, 1, 1);
        general_grid.attach(&filesize_privacy_dd, 1, 2, 1, 1);
        general_grid.attach(&make_right_label("Ready countdown (s):"), 0, 3, 1, 1);
        general_grid.attach(&ready_countdown_spin, 1, 3, 1, 1);

        let general_checks = GtkBox::new(Orientation::Vertical, 6);
        general_checks.set_margin_top(6);
        general_checks.append(&require_tls_check);
        general_checks.append(&auto_ready_check);
        general_checks.append(&auto_play_ready_check);
        general_checks.append(&pause_on_leave_check);
        general_checks.append(&show_launcher_check);
        general_grid.attach(&general_checks, 0, 4, 2, 1);

        notebook.append_page(&general_grid, Some(&Label::new(Some("General"))));

        // --- Tab 2: UI & Danmaku ---
        let ui_grid = make_grid();

        let show_hud_check = CheckButton::with_label("Show top-right HUD on start");
        show_hud_check.set_active(cfg.ui.show_hud_on_start);

        let autohide_hud_check =
            CheckButton::with_label("Auto-hide top-right HUD while video is playing");
        autohide_hud_check.set_active(cfg.ui.autohide_hud_on_play);

        let use_ime_check = CheckButton::with_label("Use Wayland IME bar for chat");
        use_ime_check.set_active(cfg.ui.use_ime_bar_for_chat);

        let danmaku_chat_check = CheckButton::with_label("Enable danmaku scrolling chat");
        danmaku_chat_check.set_active(cfg.ui.danmaku_chat);

        let chat_fade_spin = make_spin(1.0, 300.0, 1.0, 0, cfg.ui.chat_fade_seconds as f64);
        let chat_max_spin = make_spin(1.0, 50.0, 1.0, 0, cfg.ui.chat_max_visible as f64);
        let danmaku_duration_spin = make_spin(2.0, 30.0, 0.5, 1, cfg.ui.danmaku_duration_secs);
        let danmaku_font_spin = make_spin(12.0, 72.0, 1.0, 0, cfg.ui.danmaku_font_size as f64);
        let danmaku_lanes_spin = make_spin(1.0, 30.0, 1.0, 0, cfg.ui.danmaku_lanes as f64);

        let chat_shortcut_entry = Entry::new();
        chat_shortcut_entry.set_hexpand(true);
        chat_shortcut_entry.set_text(&cfg.ui.chat_shortcut);
        chat_shortcut_entry.set_placeholder_text(Some("Super+c (empty to disable)"));
        let capture_shortcut_btn = Button::with_label("Capture");
        let capturing_shortcut = Rc::new(Cell::new(false));
        {
            let capturing_shortcut = Rc::clone(&capturing_shortcut);
            let capture_shortcut_btn_inner = capture_shortcut_btn.clone();
            capture_shortcut_btn.connect_clicked(move |_| {
                let next = !capturing_shortcut.get();
                capturing_shortcut.set(next);
                if next {
                    capture_shortcut_btn_inner.set_label("Press keys...");
                } else {
                    capture_shortcut_btn_inner.set_label("Capture");
                }
            });
        }
        let shortcut_row = GtkBox::new(Orientation::Horizontal, 6);
        shortcut_row.append(&chat_shortcut_entry);
        shortcut_row.append(&capture_shortcut_btn);

        let ui_checks = GtkBox::new(Orientation::Vertical, 6);
        ui_checks.append(&show_hud_check);
        ui_checks.append(&autohide_hud_check);
        ui_checks.append(&use_ime_check);
        ui_checks.append(&danmaku_chat_check);
        ui_grid.attach(&ui_checks, 0, 0, 2, 1);

        ui_grid.attach(&make_right_label("Chat notice fade (s):"), 0, 1, 1, 1);
        ui_grid.attach(&chat_fade_spin, 1, 1, 1, 1);
        ui_grid.attach(&make_right_label("Max visible chat lines:"), 0, 2, 1, 1);
        ui_grid.attach(&chat_max_spin, 1, 2, 1, 1);
        ui_grid.attach(&make_right_label("Danmaku duration (s):"), 0, 3, 1, 1);
        ui_grid.attach(&danmaku_duration_spin, 1, 3, 1, 1);
        ui_grid.attach(&make_right_label("Danmaku font size (px):"), 0, 4, 1, 1);
        ui_grid.attach(&danmaku_font_spin, 1, 4, 1, 1);
        ui_grid.attach(&make_right_label("Danmaku lanes:"), 0, 5, 1, 1);
        ui_grid.attach(&danmaku_lanes_spin, 1, 5, 1, 1);
        ui_grid.attach(&make_right_label("Global chat shortcut:"), 0, 6, 1, 1);
        ui_grid.attach(&shortcut_row, 1, 6, 1, 1);

        notebook.append_page(&ui_grid, Some(&Label::new(Some("UI & Danmaku"))));

        // --- Tab 3: Sync ---
        let sync_grid = make_grid();
        let rewind_spin = make_spin(0.5, 30.0, 0.1, 2, cfg.sync.rewind_threshold);
        let fastforward_spin = make_spin(0.5, 30.0, 0.1, 2, cfg.sync.fastforward_threshold);
        let slowdown_spin = make_spin(0.1, 15.0, 0.1, 2, cfg.sync.slowdown_threshold);
        let slowdown_reset_spin = make_spin(0.01, 5.0, 0.05, 2, cfg.sync.slowdown_reset_threshold);
        let slowdown_rate_spin = make_spin(0.50, 0.99, 0.01, 2, cfg.sync.slowdown_rate);

        sync_grid.attach(&make_right_label("Rewind threshold (s):"), 0, 0, 1, 1);
        sync_grid.attach(&rewind_spin, 1, 0, 1, 1);
        sync_grid.attach(&make_right_label("Fast-forward threshold (s):"), 0, 1, 1, 1);
        sync_grid.attach(&fastforward_spin, 1, 1, 1, 1);
        sync_grid.attach(&make_right_label("Slowdown threshold (s):"), 0, 2, 1, 1);
        sync_grid.attach(&slowdown_spin, 1, 2, 1, 1);
        sync_grid.attach(
            &make_right_label("Slowdown reset threshold (s):"),
            0,
            3,
            1,
            1,
        );
        sync_grid.attach(&slowdown_reset_spin, 1, 3, 1, 1);
        sync_grid.attach(&make_right_label("Slowdown rate:"), 0, 4, 1, 1);
        sync_grid.attach(&slowdown_rate_spin, 1, 4, 1, 1);

        let reset_sync_btn = Button::with_label("Reset Defaults");
        reset_sync_btn.set_halign(Align::Start);
        reset_sync_btn.set_margin_top(6);
        {
            let rewind_spin = rewind_spin.clone();
            let fastforward_spin = fastforward_spin.clone();
            let slowdown_spin = slowdown_spin.clone();
            let slowdown_reset_spin = slowdown_reset_spin.clone();
            let slowdown_rate_spin = slowdown_rate_spin.clone();
            reset_sync_btn.connect_clicked(move |_| {
                let d = ConfigSyncSection::default();
                rewind_spin.set_value(d.rewind_threshold);
                fastforward_spin.set_value(d.fastforward_threshold);
                slowdown_spin.set_value(d.slowdown_threshold);
                slowdown_reset_spin.set_value(d.slowdown_reset_threshold);
                slowdown_rate_spin.set_value(d.slowdown_rate);
            });
        }
        sync_grid.attach(&reset_sync_btn, 1, 5, 1, 1);

        notebook.append_page(&sync_grid, Some(&Label::new(Some("Sync"))));

        // --- Tab 4: Media & Domains ---
        let media_box = make_tab_box();
        let media_lbl = Label::new(Some("Media directories (one per line):"));
        media_lbl.set_halign(Align::Start);
        let (media_sw, media_tv) = make_scrolled_textview(&cfg.default.media_dirs);

        let domains_lbl = Label::new(Some("Trusted stream domains (one per line):"));
        domains_lbl.set_halign(Align::Start);
        let (domains_sw, domains_tv) = make_scrolled_textview(&cfg.default.trusted_domains);

        media_box.append(&media_lbl);
        media_box.append(&media_sw);
        media_box.append(&domains_lbl);
        media_box.append(&domains_sw);

        notebook.append_page(&media_box, Some(&Label::new(Some("Media & Domains"))));

        // --- Tab 5: Profiles ---
        let prof_box = make_tab_box();
        let prof_toolbar = GtkBox::new(Orientation::Horizontal, 8);
        let profile_select_dropdown =
            DropDown::new(Option::<StringList>::None, gtk4::Expression::NONE);
        profile_select_dropdown.set_hexpand(true);
        let save_profile_btn = Button::with_label("Save / Add Profile");
        let delete_profile_btn = Button::with_label("Delete Profile");
        prof_toolbar.append(&profile_select_dropdown);
        prof_toolbar.append(&save_profile_btn);
        prof_toolbar.append(&delete_profile_btn);
        prof_box.append(&prof_toolbar);

        let prof_grid = Grid::new();
        prof_grid.set_row_spacing(10);
        prof_grid.set_column_spacing(12);

        let profile_name_entry = Entry::new();
        profile_name_entry.set_hexpand(true);
        profile_name_entry.set_placeholder_text(Some("Profile name"));

        let preset_labels: Vec<&str> = PUBLIC_SERVERS.iter().map(|(label, _)| *label).collect();
        let preset_dropdown = DropDown::from_strings(&preset_labels);
        preset_dropdown.set_hexpand(true);

        let server_entry = Entry::new();
        server_entry.set_hexpand(true);
        server_entry.set_placeholder_text(Some("syncplay.pl:8999"));

        let password_entry = PasswordEntry::new();
        password_entry.set_hexpand(true);
        password_entry.set_show_peek_icon(true);

        let username_entry = Entry::new();
        username_entry.set_hexpand(true);
        username_entry.set_placeholder_text(Some("Username"));

        let room_entry = Entry::new();
        room_entry.set_hexpand(true);
        room_entry.set_placeholder_text(Some("lobby"));

        prof_grid.attach(&make_right_label("Profile name:"), 0, 0, 1, 1);
        prof_grid.attach(&profile_name_entry, 1, 0, 1, 1);
        prof_grid.attach(&make_right_label("Public server:"), 0, 1, 1, 1);
        prof_grid.attach(&preset_dropdown, 1, 1, 1, 1);
        prof_grid.attach(&make_right_label("Server address:"), 0, 2, 1, 1);
        prof_grid.attach(&server_entry, 1, 2, 1, 1);
        prof_grid.attach(&make_right_label("Server password:"), 0, 3, 1, 1);
        prof_grid.attach(&password_entry, 1, 3, 1, 1);
        prof_grid.attach(&make_right_label("Username:"), 0, 4, 1, 1);
        prof_grid.attach(&username_entry, 1, 4, 1, 1);
        prof_grid.attach(&make_right_label("Default room:"), 0, 5, 1, 1);
        prof_grid.attach(&room_entry, 1, 5, 1, 1);

        prof_box.append(&prof_grid);
        notebook.append_page(&prof_box, Some(&Label::new(Some("Profiles"))));

        root.append(&notebook);

        // --- Bottom Bar ---
        let path_label = Label::new(Some(&format!("Config: {}", req_for_activate.config_path)));
        path_label.add_css_class("config-subtitle");
        path_label.set_halign(Align::Start);
        path_label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        root.append(&path_label);

        let error_label = Label::new(None);
        error_label.add_css_class("config-error");
        error_label.set_halign(Align::Start);
        error_label.set_visible(false);
        root.append(&error_label);

        let button_row = GtkBox::new(Orientation::Horizontal, 8);
        button_row.set_halign(Align::End);
        let cancel_btn = Button::with_label("Cancel");
        let save_btn = Button::with_label("Save");
        save_btn.add_css_class("suggested-action");
        button_row.append(&cancel_btn);
        button_row.append(&save_btn);
        root.append(&button_row);

        window.set_child(Some(&root));

        let populate_profile_fields = {
            let profile_name_entry = profile_name_entry.clone();
            let server_entry = server_entry.clone();
            let password_entry = password_entry.clone();
            let username_entry = username_entry.clone();
            let room_entry = room_entry.clone();
            let preset_dropdown = preset_dropdown.clone();
            let suppress_sync = Rc::clone(&suppress_sync);

            move |name: &str, p: &ConfigServerProfile| {
                suppress_sync.set(true);
                profile_name_entry.set_text(name);
                let addr = format_host_port(&p.host, p.port);
                server_entry.set_text(&addr);
                password_entry.set_text(p.server_password.as_deref().unwrap_or(""));
                username_entry.set_text(&p.username);
                room_entry.set_text(&p.room);
                let preset_idx = PUBLIC_SERVERS
                    .iter()
                    .position(|(_, val)| *val == addr)
                    .unwrap_or(0) as u32;
                preset_dropdown.set_selected(preset_idx);
                suppress_sync.set(false);
            }
        };

        let refresh_profile_dropdowns = {
            let profiles_state = Rc::clone(&profiles_state);
            let profile_names_state = Rc::clone(&profile_names_state);
            let default_profile_dropdown = default_profile_dropdown.clone();
            let profile_select_dropdown = profile_select_dropdown.clone();
            let suppress_sync = Rc::clone(&suppress_sync);

            move |preferred_default: Option<&str>, preferred_editor: Option<&str>| {
                let names: Vec<String> = profiles_state.borrow().keys().cloned().collect();
                let prev_default = preferred_default.map(ToString::to_string).or_else(|| {
                    let idx = default_profile_dropdown.selected() as usize;
                    profile_names_state.borrow().get(idx).cloned()
                });
                let prev_editor = preferred_editor.map(ToString::to_string).or_else(|| {
                    let idx = profile_select_dropdown.selected() as usize;
                    profile_names_state.borrow().get(idx).cloned()
                });

                suppress_sync.set(true);
                let strs: Vec<&str> = names.iter().map(String::as_str).collect();
                default_profile_dropdown.set_model(Some(&StringList::new(&strs)));
                profile_select_dropdown.set_model(Some(&StringList::new(&strs)));

                let def_idx = prev_default
                    .as_deref()
                    .and_then(|n| names.iter().position(|x| x == n))
                    .unwrap_or(0);
                let ed_idx = prev_editor
                    .as_deref()
                    .and_then(|n| names.iter().position(|x| x == n))
                    .unwrap_or(0);

                if !names.is_empty() {
                    default_profile_dropdown.set_selected(def_idx as u32);
                    profile_select_dropdown.set_selected(ed_idx as u32);
                }
                *profile_names_state.borrow_mut() = names;
                suppress_sync.set(false);
            }
        };

        // Initial population
        refresh_profile_dropdowns(Some(&cfg.default.profile), Some(&cfg.default.profile));
        if let Some(first_name) = profile_names_state
            .borrow()
            .get(profile_select_dropdown.selected() as usize)
            .cloned()
        {
            if let Some(prof) = profiles_state.borrow().get(&first_name) {
                populate_profile_fields(&first_name, prof);
            }
        }

        // Switching selected profile in Profiles tab loads its fields
        {
            let profiles_state = Rc::clone(&profiles_state);
            let profile_names_state = Rc::clone(&profile_names_state);
            let populate = populate_profile_fields.clone();
            let suppress_sync = Rc::clone(&suppress_sync);
            profile_select_dropdown.connect_selected_notify(move |dd| {
                if suppress_sync.get() {
                    return;
                }
                let idx = dd.selected() as usize;
                if let Some(name) = profile_names_state.borrow().get(idx).cloned() {
                    if let Some(prof) = profiles_state.borrow().get(&name) {
                        populate(&name, prof);
                    }
                }
            });
        }

        // Public server preset updates Server Address entry
        {
            let server_entry = server_entry.clone();
            let suppress_sync = Rc::clone(&suppress_sync);
            preset_dropdown.connect_selected_notify(move |dd| {
                if suppress_sync.get() {
                    return;
                }
                let idx = dd.selected() as usize;
                if let Some((_, addr)) = PUBLIC_SERVERS.get(idx) {
                    if !addr.is_empty() {
                        server_entry.set_text(addr);
                    }
                }
            });
        }

        let commit_current_profile: Rc<dyn Fn() -> Result<String, String>> = {
            let profiles_state = Rc::clone(&profiles_state);
            let profile_name_entry = profile_name_entry.clone();
            let server_entry = server_entry.clone();
            let password_entry = password_entry.clone();
            let username_entry = username_entry.clone();
            let room_entry = room_entry.clone();

            Rc::new(move || {
                let name = profile_name_entry.text().trim().to_string();
                if name.is_empty() {
                    return Err("Profile name cannot be empty".to_string());
                }
                let (host, port) = parse_host_port(&server_entry.text(), 8999)?;
                let username = username_entry.text().trim().to_string();
                if username.is_empty() {
                    return Err("Username cannot be empty".to_string());
                }
                let room = room_entry.text().trim().to_string();
                if room.is_empty() {
                    return Err("Default room cannot be empty".to_string());
                }
                let pw = password_entry.text().to_string();
                let server_password = if pw.is_empty() { None } else { Some(pw) };
                profiles_state.borrow_mut().insert(
                    name.clone(),
                    ConfigServerProfile {
                        host,
                        port,
                        username,
                        room,
                        server_password,
                    },
                );
                Ok(name)
            })
        };

        // Save / Add Profile button
        {
            let commit_profile = Rc::clone(&commit_current_profile);
            let refresh = refresh_profile_dropdowns.clone();
            let error_label = error_label.clone();
            save_profile_btn.connect_clicked(move |_| match commit_profile() {
                Ok(name) => {
                    error_label.set_visible(false);
                    refresh(None, Some(&name));
                }
                Err(msg) => {
                    error_label.set_text(&msg);
                    error_label.set_visible(true);
                }
            });
        }

        // Delete Profile button
        {
            let profiles_state = Rc::clone(&profiles_state);
            let profile_names_state = Rc::clone(&profile_names_state);
            let profile_select_dropdown = profile_select_dropdown.clone();
            let refresh = refresh_profile_dropdowns.clone();
            let populate = populate_profile_fields.clone();
            let error_label = error_label.clone();

            delete_profile_btn.connect_clicked(move |_| {
                if profiles_state.borrow().len() <= 1 {
                    error_label.set_text("Cannot delete the last server profile");
                    error_label.set_visible(true);
                    return;
                }
                let idx = profile_select_dropdown.selected() as usize;
                let target = profile_names_state.borrow().get(idx).cloned();
                if let Some(name) = target {
                    profiles_state.borrow_mut().remove(&name);
                    error_label.set_visible(false);
                    refresh(None, None);
                    if let Some(next_name) = profile_names_state.borrow().first().cloned() {
                        if let Some(prof) = profiles_state.borrow().get(&next_name) {
                            populate(&next_name, prof);
                        }
                    }
                }
            });
        }

        // Bottom Save button
        {
            let window = window.clone();
            let emitted = Rc::clone(&emitted_for_activate);
            let commit_profile = Rc::clone(&commit_current_profile);
            let refresh = refresh_profile_dropdowns.clone();
            let profiles_state = Rc::clone(&profiles_state);
            let profile_names_state = Rc::clone(&profile_names_state);
            let default_profile_dropdown = default_profile_dropdown.clone();
            let filename_privacy_dd = filename_privacy_dd.clone();
            let filesize_privacy_dd = filesize_privacy_dd.clone();
            let require_tls_check = require_tls_check.clone();
            let auto_ready_check = auto_ready_check.clone();
            let auto_play_ready_check = auto_play_ready_check.clone();
            let ready_countdown_spin = ready_countdown_spin.clone();
            let pause_on_leave_check = pause_on_leave_check.clone();
            let show_launcher_check = show_launcher_check.clone();
            let show_hud_check = show_hud_check.clone();
            let autohide_hud_check = autohide_hud_check.clone();
            let use_ime_check = use_ime_check.clone();
            let danmaku_chat_check = danmaku_chat_check.clone();
            let chat_fade_spin = chat_fade_spin.clone();
            let chat_max_spin = chat_max_spin.clone();
            let danmaku_duration_spin = danmaku_duration_spin.clone();
            let danmaku_font_spin = danmaku_font_spin.clone();
            let danmaku_lanes_spin = danmaku_lanes_spin.clone();
            let chat_shortcut_entry = chat_shortcut_entry.clone();
            let rewind_spin = rewind_spin.clone();
            let fastforward_spin = fastforward_spin.clone();
            let slowdown_spin = slowdown_spin.clone();
            let slowdown_reset_spin = slowdown_reset_spin.clone();
            let slowdown_rate_spin = slowdown_rate_spin.clone();
            let media_tv = media_tv.clone();
            let domains_tv = domains_tv.clone();
            let error_label = error_label.clone();

            save_btn.connect_clicked(move |_| {
                let committed_name = match commit_profile() {
                    Ok(n) => n,
                    Err(msg) => {
                        error_label.set_text(&msg);
                        error_label.set_visible(true);
                        return;
                    }
                };
                refresh(None, Some(&committed_name));

                let default_idx = default_profile_dropdown.selected() as usize;
                let default_profile = profile_names_state
                    .borrow()
                    .get(default_idx)
                    .cloned()
                    .unwrap_or(committed_name);

                let payload = ConfigPayload {
                    default: ConfigDefaultSection {
                        profile: default_profile,
                        media_dirs: parse_lines(&read_textview(&media_tv)),
                        trusted_domains: parse_lines(&read_textview(&domains_tv)),
                        require_tls: require_tls_check.is_active(),
                        auto_ready_on_load: auto_ready_check.is_active(),
                        auto_play_when_all_ready: auto_play_ready_check.is_active(),
                        ready_countdown_secs: ready_countdown_spin.value().round() as u64,
                        pause_on_leave: pause_on_leave_check.is_active(),
                        filename_privacy: ConfigPrivacyMode::from_index(
                            filename_privacy_dd.selected(),
                        ),
                        filesize_privacy: ConfigPrivacyMode::from_index(
                            filesize_privacy_dd.selected(),
                        ),
                    },
                    sync: ConfigSyncSection {
                        rewind_threshold: rewind_spin.value(),
                        fastforward_threshold: fastforward_spin.value(),
                        slowdown_threshold: slowdown_spin.value(),
                        slowdown_reset_threshold: slowdown_reset_spin.value(),
                        slowdown_rate: slowdown_rate_spin.value(),
                    },
                    ui: ConfigUiSection {
                        show_hud_on_start: show_hud_check.is_active(),
                        autohide_hud_on_play: autohide_hud_check.is_active(),
                        show_launcher_on_start: show_launcher_check.is_active(),
                        chat_fade_seconds: chat_fade_spin.value().round() as u64,
                        chat_max_visible: chat_max_spin.value().round() as usize,
                        use_ime_bar_for_chat: use_ime_check.is_active(),
                        danmaku_chat: danmaku_chat_check.is_active(),
                        danmaku_duration_secs: danmaku_duration_spin.value(),
                        danmaku_font_size: danmaku_font_spin.value().round() as u32,
                        danmaku_lanes: danmaku_lanes_spin.value().round() as usize,
                        chat_shortcut: chat_shortcut_entry.text().trim().to_string(),
                    },
                    profiles: profiles_state.borrow().clone(),
                };

                if let Err(msg) = validate_config_payload(&payload) {
                    error_label.set_text(&msg);
                    error_label.set_visible(true);
                    return;
                }

                error_label.set_visible(false);
                emit_once(
                    &emitted,
                    &ConfigPanelResponse::Save {
                        config: Box::new(payload),
                    },
                );
                window.close();
            });
        }

        cancel_btn.connect_clicked({
            let window = window.clone();
            let emitted = Rc::clone(&emitted_for_activate);
            move |_| {
                emit_once(&emitted, &ConfigPanelResponse::Cancel);
                window.close();
            }
        });

        let key_ctrl = EventControllerKey::new();
        key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        {
            let window = window.clone();
            let emitted = Rc::clone(&emitted_for_activate);
            let capturing_shortcut = Rc::clone(&capturing_shortcut);
            let chat_shortcut_entry = chat_shortcut_entry.clone();
            let capture_shortcut_btn = capture_shortcut_btn.clone();
            key_ctrl.connect_key_pressed(move |_, key, _, state| {
                if capturing_shortcut.get() {
                    if is_bare_modifier_key(key) {
                        return glib::Propagation::Stop;
                    }
                    let has_mod = state.intersects(
                        gdk::ModifierType::CONTROL_MASK
                            | gdk::ModifierType::ALT_MASK
                            | gdk::ModifierType::SHIFT_MASK
                            | gdk::ModifierType::SUPER_MASK
                            | gdk::ModifierType::META_MASK,
                    );
                    if key == gdk::Key::Escape && !has_mod {
                        capturing_shortcut.set(false);
                        capture_shortcut_btn.set_label("Capture");
                        return glib::Propagation::Stop;
                    }
                    if let Some(formatted) = format_gdk_shortcut(state, key) {
                        chat_shortcut_entry.set_text(&formatted);
                    }
                    capturing_shortcut.set(false);
                    capture_shortcut_btn.set_label("Capture");
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Escape {
                    emit_once(&emitted, &ConfigPanelResponse::Cancel);
                    window.close();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        window.add_controller(key_ctrl);

        window.connect_close_request({
            let emitted = Rc::clone(&emitted_for_activate);
            move |_| {
                emit_once(&emitted, &ConfigPanelResponse::Cancel);
                glib::Propagation::Proceed
            }
        });

        window.present();
        save_btn.grab_focus();
    });

    app.run_with_args::<&str>(&[]);
}
