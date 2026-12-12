mod launcher_protocol;

use std::cell::{Cell, RefCell};
use std::io::{self, Read, Write};
use std::rc::Rc;

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, CssProvider,
    DropDown, Entry, EventControllerKey, Grid, Label, Orientation, PasswordEntry, StringList,
};

use launcher_protocol::{
    parse_host_port, LauncherProfile, LauncherRequest, LauncherResponse, PUBLIC_SERVERS,
};

const CSS: &str = r#"
.launcher-title {
    font-size: 18px;
    font-weight: 700;
}
.launcher-subtitle {
    font-size: 12px;
    opacity: 0.78;
}
.launcher-error {
    color: #ff6b6b;
    font-size: 12px;
    font-weight: 600;
}
"#;

fn read_request_from_stdin() -> LauncherRequest {
    let mut input = String::new();
    if io::stdin().read_to_string(&mut input).is_ok() {
        let trimmed = input.trim();
        if !trimmed.is_empty() {
            if let Ok(req) = serde_json::from_str::<LauncherRequest>(trimmed) {
                return req;
            }
        }
    }
    LauncherRequest::default()
}

fn emit_once(emitted: &Cell<bool>, response: &LauncherResponse) {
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

fn main() {
    if std::env::args().any(|arg| arg == "--check-protocol") {
        println!("syncplay-launcher protocol ok");
        return;
    }

    let request = read_request_from_stdin();

    let app = Application::builder()
        .application_id("com.syncplay_mpv.Launcher")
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
            .title("Syncplay-mpv — Connect")
            .default_width(480)
            .resizable(false)
            .build();

        let root = GtkBox::new(Orientation::Vertical, 12);
        root.set_margin_top(16);
        root.set_margin_bottom(16);
        root.set_margin_start(18);
        root.set_margin_end(18);

        let title = Label::new(Some("Syncplay-mpv"));
        title.add_css_class("launcher-title");
        title.set_halign(Align::Start);
        root.append(&title);

        if !req_for_activate.media_files.is_empty() {
            let subtitle_text = if req_for_activate.media_files.len() == 1 {
                format!("Media: {}", req_for_activate.media_files[0])
            } else {
                format!(
                    "Media ({} files): {} ...",
                    req_for_activate.media_files.len(),
                    req_for_activate.media_files[0]
                )
            };
            let subtitle = Label::new(Some(&subtitle_text));
            subtitle.add_css_class("launcher-subtitle");
            subtitle.set_halign(Align::Start);
            subtitle.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            root.append(&subtitle);
        }

        let grid = Grid::new();
        grid.set_row_spacing(10);
        grid.set_column_spacing(12);

        let make_label = |text: &str| {
            let lbl = Label::new(Some(text));
            lbl.set_halign(Align::End);
            lbl
        };

        let profile_names: Vec<String> = req_for_activate.profiles.keys().cloned().collect();
        let profile_strs: Vec<&str> = profile_names.iter().map(String::as_str).collect();
        let profile_model = StringList::new(&profile_strs);
        let profile_dropdown = DropDown::new(Some(profile_model), gtk4::Expression::NONE);
        profile_dropdown.set_hexpand(true);

        let profile_name_entry = Entry::new();
        profile_name_entry.set_hexpand(true);
        profile_name_entry.set_placeholder_text(Some("Profile name"));

        let profile_row_box = GtkBox::new(Orientation::Horizontal, 8);
        profile_row_box.append(&profile_dropdown);
        profile_row_box.append(&profile_name_entry);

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

        grid.attach(&make_label("Profile:"), 0, 0, 1, 1);
        grid.attach(&profile_row_box, 1, 0, 1, 1);
        grid.attach(&make_label("Public server:"), 0, 1, 1, 1);
        grid.attach(&preset_dropdown, 1, 1, 1, 1);
        grid.attach(&make_label("Server address:"), 0, 2, 1, 1);
        grid.attach(&server_entry, 1, 2, 1, 1);
        grid.attach(&make_label("Server password:"), 0, 3, 1, 1);
        grid.attach(&password_entry, 1, 3, 1, 1);
        grid.attach(&make_label("Username:"), 0, 4, 1, 1);
        grid.attach(&username_entry, 1, 4, 1, 1);
        grid.attach(&make_label("Default room:"), 0, 5, 1, 1);
        grid.attach(&room_entry, 1, 5, 1, 1);

        root.append(&grid);

        let require_tls_check = CheckButton::with_label("Require TLS (STARTTLS)");
        require_tls_check.set_active(req_for_activate.require_tls);

        let save_config_check = CheckButton::with_label("Save configuration");
        save_config_check.set_active(true);

        let show_on_start_check = CheckButton::with_label("Show this dialog on startup");
        show_on_start_check.set_active(req_for_activate.show_launcher_on_start);

        let checks_box = GtkBox::new(Orientation::Vertical, 4);
        checks_box.set_margin_top(4);
        checks_box.append(&require_tls_check);
        checks_box.append(&save_config_check);
        checks_box.append(&show_on_start_check);
        root.append(&checks_box);

        let error_label = Label::new(None);
        error_label.add_css_class("launcher-error");
        error_label.set_halign(Align::Start);
        error_label.set_visible(false);
        root.append(&error_label);

        let button_row = GtkBox::new(Orientation::Horizontal, 8);
        button_row.set_margin_top(4);

        let settings_btn = Button::with_label("Settings...");
        let spacer = GtkBox::new(Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        let cancel_btn = Button::with_label("Cancel");
        let connect_btn = Button::with_label("Connect & Run mpv");
        connect_btn.add_css_class("suggested-action");

        button_row.append(&settings_btn);
        button_row.append(&spacer);
        button_row.append(&cancel_btn);
        button_row.append(&connect_btn);
        root.append(&button_row);

        window.set_child(Some(&root));

        let suppress_sync = Rc::new(RefCell::new(false));

        let populate_from_profile = {
            let profile_name_entry = profile_name_entry.clone();
            let server_entry = server_entry.clone();
            let password_entry = password_entry.clone();
            let username_entry = username_entry.clone();
            let room_entry = room_entry.clone();
            let preset_dropdown = preset_dropdown.clone();
            let suppress_sync = Rc::clone(&suppress_sync);

            move |name: &str, p: &LauncherProfile| {
                *suppress_sync.borrow_mut() = true;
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
                *suppress_sync.borrow_mut() = false;
            }
        };

        let initial_idx = profile_names
            .iter()
            .position(|n| n == &req_for_activate.selected_profile)
            .unwrap_or(0);
        if let Some(name) = profile_names.get(initial_idx) {
            if let Some(prof) = req_for_activate.profiles.get(name) {
                profile_dropdown.set_selected(initial_idx as u32);
                populate_from_profile(name, prof);
            }
        } else {
            let default_req = LauncherRequest::default();
            if let Some((name, prof)) = default_req.profiles.iter().next() {
                populate_from_profile(name, prof);
            }
        }

        // Profile dropdown changes fields
        {
            let req_clone = Rc::clone(&req_for_activate);
            let names_clone = profile_names.clone();
            let populate = populate_from_profile.clone();
            let suppress_sync = Rc::clone(&suppress_sync);
            profile_dropdown.connect_selected_notify(move |dd| {
                if *suppress_sync.borrow() {
                    return;
                }
                let idx = dd.selected() as usize;
                if let Some(name) = names_clone.get(idx) {
                    if let Some(prof) = req_clone.profiles.get(name) {
                        populate(name, prof);
                    }
                }
            });
        }

        // Public server preset updates Server Address entry
        {
            let server_entry = server_entry.clone();
            let suppress_sync = Rc::clone(&suppress_sync);
            preset_dropdown.connect_selected_notify(move |dd| {
                if *suppress_sync.borrow() {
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

        let try_submit: Rc<dyn Fn()> = {
            let window = window.clone();
            let emitted = Rc::clone(&emitted_for_activate);
            let profile_name_entry = profile_name_entry.clone();
            let server_entry = server_entry.clone();
            let password_entry = password_entry.clone();
            let username_entry = username_entry.clone();
            let room_entry = room_entry.clone();
            let require_tls_check = require_tls_check.clone();
            let save_config_check = save_config_check.clone();
            let show_on_start_check = show_on_start_check.clone();
            let error_label = error_label.clone();

            Rc::new(move || {
                let raw_addr = server_entry.text();
                let (host, port) = match parse_host_port(&raw_addr, 8999) {
                    Ok(hp) => hp,
                    Err(msg) => {
                        error_label.set_text(&msg);
                        error_label.set_visible(true);
                        return;
                    }
                };

                let username = username_entry.text().trim().to_string();
                if username.is_empty() {
                    error_label.set_text("Username cannot be empty");
                    error_label.set_visible(true);
                    return;
                }

                let room = room_entry.text().trim().to_string();
                if room.is_empty() {
                    error_label.set_text("Default room cannot be empty");
                    error_label.set_visible(true);
                    return;
                }

                let profile_name = {
                    let raw = profile_name_entry.text().trim().to_string();
                    if raw.is_empty() {
                        "custom".to_string()
                    } else {
                        raw
                    }
                };

                let pw = password_entry.text().to_string();
                let server_password = if pw.is_empty() { None } else { Some(pw) };

                error_label.set_visible(false);
                emit_once(
                    &emitted,
                    &LauncherResponse::Connect {
                        profile_name,
                        host,
                        port,
                        username,
                        room,
                        server_password,
                        require_tls: require_tls_check.is_active(),
                        save_config: save_config_check.is_active(),
                        show_launcher_on_start: show_on_start_check.is_active(),
                    },
                );
                window.close();
            })
        };

        connect_btn.connect_clicked({
            let submit = Rc::clone(&try_submit);
            move |_| submit()
        });

        for entry in [
            &profile_name_entry,
            &server_entry,
            &username_entry,
            &room_entry,
        ] {
            let submit = Rc::clone(&try_submit);
            entry.connect_activate(move |_| submit());
        }
        {
            let submit = Rc::clone(&try_submit);
            password_entry.connect_activate(move |_| submit());
        }

        settings_btn.connect_clicked({
            let window = window.clone();
            let emitted = Rc::clone(&emitted_for_activate);
            move |_| {
                emit_once(&emitted, &LauncherResponse::OpenSettings);
                window.close();
            }
        });

        cancel_btn.connect_clicked({
            let window = window.clone();
            let emitted = Rc::clone(&emitted_for_activate);
            move |_| {
                emit_once(&emitted, &LauncherResponse::Cancel);
                window.close();
            }
        });

        let key_ctrl = EventControllerKey::new();
        {
            let window = window.clone();
            let emitted = Rc::clone(&emitted_for_activate);
            key_ctrl.connect_key_pressed(move |_, key, _, _| {
                if key == gdk::Key::Escape {
                    emit_once(&emitted, &LauncherResponse::Cancel);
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
                emit_once(&emitted, &LauncherResponse::Cancel);
                glib::Propagation::Proceed
            }
        });

        window.present();
        connect_btn.grab_focus();
    });

    app.run_with_args::<&str>(&[]);
}
