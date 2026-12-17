//! Add or edit a host: its capture server stream, a capture card on this
//! computer (with its format) or a JetKVM directly; the MiSTer, mouse options.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use kvms_core::discover::{AudioInput, CaptureCard, FoundStream};
use kvms_core::profiles::{HostProfile, SourceKind};

/// What a profile saves as its quality, and how the editor shows it.
const QUALITIES: [(&str, &str); 4] = [
    ("auto", "Automatic"),
    ("best", "Best (full size, for wired networks)"),
    ("balanced", "Balanced (up to 1080p)"),
    ("low", "Low (up to 720p, for slow Wi-Fi)"),
];

pub fn show(parent: &impl IsA<gtk::Widget>, profile: HostProfile, is_new: bool, on_save: impl Fn(HostProfile, bool) + 'static) {
    // Empty: the core uses the capture server's name for the stream and
    // keeps it in step.
    let name = adw::EntryRow::builder().title("Name (empty: as the capture server calls it)").text(profile.name.as_str()).build();
    let name_from_server = profile.name_from_server;

    // Streams found on the network, and the address actually saved (picking
    // one fills it in; it can also be typed).
    let found = gtk::StringList::new(&[]);
    let streams: Rc<RefCell<Vec<FoundStream>>> = Rc::default();
    let pick = adw::ComboRow::builder().title("Stream").model(&found).build();
    pick.set_selected(gtk::INVALID_LIST_POSITION);
    let find = gtk::Button::builder().icon_name("view-refresh-symbolic").valign(gtk::Align::Center).build();
    find.set_tooltip_text(Some("Look for streams again"));
    find.add_css_class("flat");
    let spinner = gtk::Spinner::builder().spinning(true).build();
    spinner.set_visible(false);
    pick.add_suffix(&spinner);
    pick.add_suffix(&find);
    let stream = adw::EntryRow::builder().title("Address (pc/stream or mkvm://pc/stream)").text(profile.stream.as_str()).build();
    let quality = adw::ComboRow::builder()
        .title("Quality")
        .model(&gtk::StringList::new(&QUALITIES.map(|(_, label)| label)))
        .build();
    quality.set_selected(QUALITIES.iter().position(|(value, _)| *value == profile.quality).unwrap_or(0) as u32);
    let video = adw::PreferencesGroup::builder()
        .title("Video and audio")
        .description(
            "Streams come from MiSTerKVMS Capture running on the PC with the capture card. Several people can \
             watch; one at a time controls the MiSTer.",
        )
        .build();
    video.add(&pick);
    video.add(&stream);
    video.add(&quality);

    // A JetKVM directly, instead of a capture server stream.
    let jetkvm_now = crate::passwords::jetkvm_of(&profile);
    let use_jetkvm = adw::SwitchRow::builder()
        .title("Use a JetKVM directly")
        .subtitle("No capture server: this computer connects to the JetKVM. One viewer at a time.")
        .active(jetkvm_now.is_some())
        .build();
    let jetkvm_address = adw::EntryRow::builder().title("JetKVM address").text(jetkvm_now.clone().unwrap_or_default().as_str()).build();
    let jetkvm_password = adw::PasswordEntryRow::builder().title("JetKVM password (if it has one)").build();
    let jetkvm_token = adw::PasswordEntryRow::builder().title("JetKVM v2 API token (optional)").build();
    if let Some(a) = &jetkvm_now {
        jetkvm_password.set_text(&crate::passwords::load(a));
        jetkvm_token.set_text(&crate::passwords::load_jetkvm_token(a));
    }
    let jetkvm_ssh_audio = adw::SwitchRow::builder()
        .title("HDMI audio over SSH ALSA")
        .subtitle("JetKVM v2 Developer Mode: capture 48 kHz HDMI I2S audio via SSH.")
        .active(profile.local_audio.starts_with("card:jetkvm://"))
        .build();
    let via_mrext = adw::SwitchRow::builder()
        .title("Keyboard and mouse through mrext Remote")
        .subtitle("Off: through the JetKVM's USB, a real USB keyboard and mouse to the MiSTer.")
        .active(profile.input == "mrext")
        .build();
    let jetkvm = adw::PreferencesGroup::builder()
        .title("JetKVM")
        .description(
            "Credentials are kept in your desktop keyring (needs secret-tool). JetKVM v2 supports 1080p60 \
             (video_mode=8, vsync_adjust=0); JetKVM Mini takes 1080p30 only. Opening the web page disconnects this computer.",
        )
        .build();
    jetkvm.add(&use_jetkvm);
    jetkvm.add(&jetkvm_address);
    jetkvm.add(&jetkvm_password);
    jetkvm.add(&jetkvm_token);
    jetkvm.add(&jetkvm_ssh_audio);
    jetkvm.add(&via_mrext);

    // A PiKVM directly, instead of a capture server stream.
    let pikvm_now = crate::passwords::pikvm_of(&profile);
    let use_pikvm = adw::SwitchRow::builder()
        .title("Use a PiKVM directly")
        .subtitle("No capture server: HTTPS/WSS 1080p60 H.264, USB HID, and HDMI audio.")
        .active(pikvm_now.is_some())
        .build();
    let pikvm_address = adw::EntryRow::builder().title("PiKVM address").text(pikvm_now.clone().unwrap_or_default().as_str()).build();
    let pikvm_user_init = pikvm_now.as_deref().map(crate::passwords::load_pikvm_user).unwrap_or_else(|| "admin".into());
    let pikvm_user = adw::EntryRow::builder().title("PiKVM username").text(pikvm_user_init.as_str()).build();
    let pikvm_password = adw::PasswordEntryRow::builder().title("PiKVM password").build();
    if let Some(a) = &pikvm_now {
        pikvm_password.set_text(&crate::passwords::load_pikvm_password(a));
    }
    let pikvm_ssh_audio = adw::SwitchRow::builder()
        .title("Bit-exact SSH ALSA HDMI audio")
        .subtitle("Off: Janus WebRTC Opus audio (zero-SSH, default). On: SSH hw:tc358743,0 LPCM.")
        .active(profile.local_video.starts_with("pikvm-ssh://"))
        .build();
    let pikvm_via_mrext = adw::SwitchRow::builder()
        .title("Keyboard and mouse through mrext Remote")
        .subtitle("Off: through the PiKVM's USB HID.")
        .active(profile.input == "mrext")
        .build();
    let pikvm = adw::PreferencesGroup::builder()
        .title("PiKVM")
        .description("Credentials are kept in your desktop keyring (needs secret-tool). Supports 1080p60 H.264, USB HID, and HDMI audio.")
        .build();
    pikvm.add(&use_pikvm);
    pikvm.add(&pikvm_address);
    pikvm.add(&pikvm_user);
    pikvm.add(&pikvm_password);
    pikvm.add(&pikvm_ssh_audio);
    pikvm.add(&pikvm_via_mrext);

    // A capture card plugged into this computer, instead of a stream.
    let card_now = (jetkvm_now.is_none() && pikvm_now.is_none() && profile.source_kind() == SourceKind::Local && !profile.local_video.is_empty())
        .then(|| profile.local_video.clone());
    let use_card = adw::SwitchRow::builder()
        .title("Use a capture card on this computer")
        .subtitle("No capture server: the card is plugged in here. Only one program can use it at a time.")
        .active(card_now.is_some())
        .build();
    let card_names = gtk::StringList::new(&[]);
    let card_row = adw::ComboRow::builder().title("Capture card").model(&card_names).build();
    let find_cards = gtk::Button::builder().icon_name("view-refresh-symbolic").valign(gtk::Align::Center).build();
    find_cards.set_tooltip_text(Some("Look for capture cards again"));
    find_cards.add_css_class("flat");
    card_row.add_suffix(&find_cards);
    let format_names = gtk::StringList::new(&[]);
    let format_row = adw::ComboRow::builder()
        .title("Format")
        .subtitle("The card's size and frame rate")
        .model(&format_names)
        .build();
    let audio_names = gtk::StringList::new(&[]);
    let audio_row = adw::ComboRow::builder().title("Audio").model(&audio_names).build();
    let local = adw::PreferencesGroup::builder().title("Capture card").build();
    local.add(&use_card);
    local.add(&card_row);
    local.add(&format_row);
    local.add(&audio_row);
    // What the rows list (cards, the chosen card's format specs with "" for
    // automatic, audio input ids with "" for none), and what the host had.
    let cards: Rc<RefCell<Vec<CaptureCard>>> = Rc::default();
    let format_specs: Rc<RefCell<Vec<String>>> = Rc::default();
    let audio_ids: Rc<RefCell<Vec<String>>> = Rc::default();
    let filling = Rc::new(Cell::new(false));
    let (saved_video, saved_format, saved_audio) = (card_now.clone().unwrap_or_default(), profile.local_format.clone(), profile.local_audio.clone());

    // The chosen card's formats; the saved one stays chosen on its own card.
    let fill_formats: Rc<dyn Fn()> = {
        let (cards, card_row, format_row, format_names, format_specs, filling, saved_video, saved_format) =
            (cards.clone(), card_row.clone(), format_row.clone(), format_names.clone(), format_specs.clone(), filling.clone(), saved_video.clone(), saved_format.clone());
        Rc::new(move || {
            let card = cards.borrow().get(card_row.selected() as usize).cloned();
            let mut specs = vec![String::new()];
            let mut labels = vec!["Automatic (the card's best)".to_string()];
            if let Some(c) = &card {
                for f in &c.formats {
                    specs.push(f.spec.clone());
                    labels.push(f.label.clone());
                }
            }
            let want = if card.as_ref().is_some_and(|c| c.id == saved_video) { saved_format.clone() } else { String::new() };
            if !specs.contains(&want) {
                specs.push(want.clone());
                labels.push(want.clone());
            }
            filling.set(true);
            format_names.splice(0, format_names.n_items(), &labels.iter().map(String::as_str).collect::<Vec<_>>());
            format_row.set_selected(specs.iter().position(|s| *s == want).unwrap_or(0) as u32);
            filling.set(false);
            format_row.set_visible(card.is_some_and(|c| !c.formats.is_empty()));
            *format_specs.borrow_mut() = specs;
        })
    };
    let select_audio: Rc<dyn Fn(&str)> = {
        let (audio_row, audio_ids) = (audio_row.clone(), audio_ids.clone());
        Rc::new(move |id: &str| {
            if let Some(i) = audio_ids.borrow().iter().position(|a| a == id) {
                audio_row.set_selected(i as u32);
            }
        })
    };
    {
        let (cards, fill_formats, select_audio, filling) = (cards.clone(), fill_formats.clone(), select_audio.clone(), filling.clone());
        card_row.connect_selected_notify(move |row| {
            if filling.get() {
                return;
            }
            if let Some(c) = cards.borrow().get(row.selected() as usize).filter(|c| !c.audio.is_empty()) {
                select_audio(&c.audio);
            }
            fill_formats();
        });
    }
    // Finding cards (and their audio) takes a moment: on a thread.
    let search_cards = {
        let (cards, card_row, card_names, audio_row, audio_names, audio_ids, find_cards, filling, fill_formats, select_audio) = (
            cards.clone(),
            card_row.clone(),
            card_names.clone(),
            audio_row.clone(),
            audio_names.clone(),
            audio_ids.clone(),
            find_cards.clone(),
            filling.clone(),
            fill_formats.clone(),
            select_audio.clone(),
        );
        move || {
            find_cards.set_sensitive(false);
            card_row.set_subtitle("Looking for capture cards…");
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                // JetKVMs and PiKVMs have their own sections.
                let found: Vec<CaptureCard> = kvms_core::discover::capture_cards()
                    .into_iter()
                    .filter(|c| !c.id.starts_with("jetkvm://") && !c.id.starts_with("pikvm://") && !c.id.starts_with("pikvm-ssh://"))
                    .collect();
                let _ = tx.send((found, kvms_core::discover::audio_inputs()));
            });
            let (cards, card_row, card_names, audio_row, audio_names, audio_ids, find_cards, filling, fill_formats, select_audio, saved_video, saved_audio) = (
                cards.clone(),
                card_row.clone(),
                card_names.clone(),
                audio_row.clone(),
                audio_names.clone(),
                audio_ids.clone(),
                find_cards.clone(),
                filling.clone(),
                fill_formats.clone(),
                select_audio.clone(),
                saved_video.clone(),
                saved_audio.clone(),
            );
            glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                let Ok((mut found, inputs)) = rx.try_recv() else { return glib::ControlFlow::Continue };
                find_cards.set_sensitive(true);
                let count = found.len();
                card_row.set_subtitle(if count == 0 { "No capture cards found." } else { "" });
                // The host's card, even when it isn't plugged in.
                if !saved_video.is_empty() && !found.iter().any(|c| c.id == saved_video) {
                    found.push(CaptureCard { id: saved_video.clone(), name: format!("{saved_video} (not connected)"), audio: String::new(), formats: Vec::new() });
                }
                let mut ids = vec![String::new()];
                let mut labels = vec!["No audio".to_string()];
                for a in &inputs {
                    let AudioInput { id, name } = a;
                    ids.push(id.clone());
                    labels.push(name.clone());
                }
                if !saved_audio.is_empty() && !ids.contains(&saved_audio) {
                    ids.push(saved_audio.clone());
                    labels.push(saved_audio.clone());
                }
                let at = found.iter().position(|c| c.id == saved_video).or((found.len() == 1).then_some(0));
                filling.set(true);
                card_names.splice(0, card_names.n_items(), &found.iter().map(|c| c.name.as_str()).collect::<Vec<_>>());
                audio_names.splice(0, audio_names.n_items(), &labels.iter().map(String::as_str).collect::<Vec<_>>());
                *audio_ids.borrow_mut() = ids;
                card_row.set_selected(at.map_or(gtk::INVALID_LIST_POSITION, |i| i as u32));
                audio_row.set_selected(0);
                *cards.borrow_mut() = found;
                filling.set(false);
                let wanted_audio = if saved_video.is_empty() {
                    at.and_then(|i| cards.borrow().get(i).map(|c| c.audio.clone())).unwrap_or_default()
                } else {
                    saved_audio.clone()
                };
                select_audio(&wanted_audio);
                fill_formats();
                glib::ControlFlow::Break
            });
        }
    };
    {
        let search_cards = search_cards.clone();
        find_cards.connect_clicked(move |_| search_cards());
    }

    // One source at a time: a stream, a JetKVM, a PiKVM, or a card here.
    let show: Rc<dyn Fn()> = {
        let (video, use_jetkvm, use_pikvm, use_card) = (video.clone(), use_jetkvm.clone(), use_pikvm.clone(), use_card.clone());
        let jet_rows = [
            jetkvm_address.clone().upcast::<gtk::Widget>(),
            jetkvm_password.clone().upcast(),
            jetkvm_token.clone().upcast(),
            jetkvm_ssh_audio.clone().upcast(),
            via_mrext.clone().upcast(),
        ];
        let pi_rows = [
            pikvm_address.clone().upcast::<gtk::Widget>(),
            pikvm_user.clone().upcast(),
            pikvm_password.clone().upcast(),
            pikvm_ssh_audio.clone().upcast(),
            pikvm_via_mrext.clone().upcast(),
        ];
        let card_rows = [card_row.clone().upcast::<gtk::Widget>(), audio_row.clone().upcast()];
        let (format_row, fill_formats) = (format_row.clone(), fill_formats.clone());
        Rc::new(move || {
            let (jet, pi, card) = (use_jetkvm.is_active(), use_pikvm.is_active(), use_card.is_active());
            video.set_visible(!jet && !pi && !card);
            for r in &jet_rows {
                r.set_visible(jet);
            }
            for r in &pi_rows {
                r.set_visible(pi);
            }
            for r in &card_rows {
                r.set_visible(card);
            }
            if card {
                fill_formats();
            } else {
                format_row.set_visible(false);
            }
        })
    };
    show();
    {
        let (show, use_pikvm, use_card) = (show.clone(), use_pikvm.clone(), use_card.clone());
        use_jetkvm.connect_active_notify(move |s| {
            if s.is_active() {
                use_pikvm.set_active(false);
                use_card.set_active(false);
            }
            show();
        });
    }
    {
        let (show, use_jetkvm, use_card) = (show.clone(), use_jetkvm.clone(), use_card.clone());
        use_pikvm.connect_active_notify(move |s| {
            if s.is_active() {
                use_jetkvm.set_active(false);
                use_card.set_active(false);
            }
            show();
        });
    }
    {
        let (show, use_jetkvm, use_pikvm, searched, search_cards) =
            (show.clone(), use_jetkvm.clone(), use_pikvm.clone(), Cell::new(false), search_cards.clone());
        use_card.connect_active_notify(move |s| {
            if s.is_active() {
                use_jetkvm.set_active(false);
                use_pikvm.set_active(false);
                if !searched.replace(true) {
                    search_cards();
                }
            }
            show();
        });
    }
    if card_now.is_some() {
        search_cards();
    }

    let mister_host = adw::EntryRow::builder().title("MiSTer IP or hostname").text(profile.mister_host.as_str()).build();
    let port = adw::SpinRow::with_range(1.0, 65535.0, 1.0);
    port.set_title("mrext port");
    port.set_value(profile.mister_port as f64);
    let mister = adw::PreferencesGroup::builder()
        .title("MiSTer")
        .description(
            "Optional: keyboard and mouse go through the capture server, which knows its MiSTer. Without a stream, \
             the one showing this MiSTer is used.",
        )
        .build();
    mister.add(&mister_host);
    mister.add(&port);

    let sensitivity = adw::SpinRow::with_range(0.1, 4.0, 0.05);
    sensitivity.set_title("Mouse sensitivity");
    sensitivity.set_digits(2);
    sensitivity.set_value(profile.mouse_sensitivity);
    let alt_click = adw::SwitchRow::builder().title("Alt + click sends a middle click").active(profile.alt_click_is_middle).build();
    let raw_mouse = adw::SwitchRow::builder()
        .title("Raw mouse input")
        .subtitle("Send the mouse's own movement without the desktop's acceleration, so only the vintage OS accelerates it (Wayland).")
        .active(profile.raw_mouse)
        .build();
    let mouse = adw::PreferencesGroup::builder().title("Mouse").build();
    mouse.add(&sensitivity);
    mouse.add(&alt_click);
    mouse.add(&raw_mouse);

    let page = adw::PreferencesPage::new();
    let general = adw::PreferencesGroup::new();
    general.add(&name);
    page.add(&general);
    page.add(&video);
    page.add(&jetkvm);
    page.add(&pikvm);
    page.add(&local);
    page.add(&mister);
    page.add(&mouse);

    let cancel = gtk::Button::with_label("Cancel");
    let save = gtk::Button::with_label("Save");
    save.add_css_class("suggested-action");
    let header = adw::HeaderBar::new();
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);
    header.pack_start(&cancel);
    header.pack_end(&save);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&page));

    let dialog = adw::Dialog::builder()
        .title(if is_new { "Add Host" } else { "Edit Host" })
        .content_width(520)
        .content_height(640)
        .child(&view)
        .build();

    // Set while the code itself changes the picker or the address, so their
    // handlers don't answer each other (or a refilled list's auto-selection).
    let syncing = Rc::new(Cell::new(false));
    // The picker shows the found stream the address is, if any.
    let sync_pick: Rc<dyn Fn()> = {
        let (pick, stream, streams, syncing) = (pick.clone(), stream.clone(), streams.clone(), syncing.clone());
        Rc::new(move || {
            let text = stream.text();
            let at = streams.borrow().iter().position(|f| f.address == text.trim());
            syncing.set(true);
            pick.set_selected(at.map_or(gtk::INVALID_LIST_POSITION, |i| i as u32));
            syncing.set(false);
        })
    };
    {
        let (sync_pick, syncing) = (sync_pick.clone(), syncing.clone());
        stream.connect_changed(move |_| {
            if !syncing.get() {
                sync_pick();
            }
        });
    }
    {
        let (stream, mister_host, streams, syncing, name) = (stream.clone(), mister_host.clone(), streams.clone(), syncing.clone(), name.clone());
        pick.connect_selected_notify(move |pick| {
            if syncing.get() {
                return;
            }
            let Some(f) = streams.borrow().get(pick.selected() as usize).cloned() else { return };
            syncing.set(true);
            stream.set_text(&f.address);
            syncing.set(false);
            // The stream knows its MiSTer.
            if !f.mister.is_empty() {
                mister_host.set_text(&f.mister);
            }
            // And its name, unless one was typed.
            if name_from_server || name.text().trim().is_empty() {
                name.set_text(&f.name);
            }
        });
    }

    // Stream discovery (mDNS) blocks for a couple of seconds: run it on a
    // thread; a search that finishes after a newer one started is ignored.
    let search_id = Rc::new(Cell::new(0u32));
    let search = {
        let (stream, found, streams, pick, find, spinner, search_id, syncing, sync_pick) = (
            stream.clone(),
            found.clone(),
            streams.clone(),
            pick.clone(),
            find.clone(),
            spinner.clone(),
            search_id.clone(),
            syncing.clone(),
            sync_pick.clone(),
        );
        move || {
            let id = search_id.get() + 1;
            search_id.set(id);
            spinner.set_visible(true);
            find.set_sensitive(false);
            pick.set_subtitle("Looking for streams…");
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(kvms_core::discover::find_streams(2500));
            });
            let (stream, found, streams, pick, find, spinner, search_id, syncing, sync_pick) = (
                stream.clone(),
                found.clone(),
                streams.clone(),
                pick.clone(),
                find.clone(),
                spinner.clone(),
                search_id.clone(),
                syncing.clone(),
                sync_pick.clone(),
            );
            glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                let Ok(list) = rx.try_recv() else { return glib::ControlFlow::Continue };
                if id != search_id.get() {
                    return glib::ControlFlow::Break;
                }
                spinner.set_visible(false);
                find.set_sensitive(true);
                let labels: Vec<String> = list
                    .iter()
                    .map(|f| if f.mister.is_empty() { f.name.clone() } else { format!("{} ({})", f.name, f.mister) })
                    .collect();
                let count = list.len();
                *streams.borrow_mut() = list;
                syncing.set(true);
                found.splice(0, found.n_items(), &labels.iter().map(String::as_str).collect::<Vec<_>>());
                syncing.set(false);
                pick.set_subtitle(&match count {
                    0 => "No streams found. Is MiSTerKVMS Capture running on the capture PC, with a stream set up? \
                          You can also type its address."
                        .to_string(),
                    1 => "Found 1 stream.".to_string(),
                    n => format!("Found {n} streams."),
                });
                sync_pick();
                if stream.text().trim().is_empty() && count == 1 {
                    pick.set_selected(0);
                }
                glib::ControlFlow::Break
            });
        }
    };
    find.connect_clicked(move |_| search());
    find.emit_clicked();

    {
        let save = save.clone();
        name.connect_changed(move |e| save.set_sensitive(!e.text().trim().is_empty()));
    }
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| {
            dialog.close();
        });
    }
    {
        let dialog = dialog.clone();
        save.connect_clicked(move |_| {
            let mut p = profile.clone();
            p.name = name.text().trim().to_string();
            let address = crate::passwords::key(&jetkvm_address.text());
            let pi_address = crate::passwords::pikvm_key(&pikvm_address.text());
            if use_jetkvm.is_active() && !address.is_empty() {
                p.source = "local".into();
                p.local_video = format!("jetkvm://{address}");
                p.local_audio = if jetkvm_ssh_audio.is_active() { format!("card:jetkvm://{address}") } else { String::new() };
                p.input = if via_mrext.is_active() { "mrext".into() } else { "auto".into() };
                if let Err(e) = crate::passwords::save(&address, &jetkvm_password.text()) {
                    kvms_core::log(&format!("JetKVM password not kept: {e}"));
                }
                if let Err(e) = crate::passwords::save_jetkvm_token(&address, &jetkvm_token.text()) {
                    kvms_core::log(&format!("JetKVM token not kept: {e}"));
                }
                kvms_core::controller::set_jetkvm_ssh_audio(address, jetkvm_ssh_audio.is_active());
                if p.name.is_empty() {
                    p.name = "MiSTer (JetKVM)".into();
                }
            } else if use_pikvm.is_active() && !pi_address.is_empty() {
                p.source = "local".into();
                p.local_video = if pikvm_ssh_audio.is_active() {
                    format!("pikvm-ssh://{pi_address}")
                } else {
                    format!("pikvm://{pi_address}")
                };
                p.local_audio = format!("card:{}", p.local_video);
                p.input = if pikvm_via_mrext.is_active() { "mrext".into() } else { "auto".into() };
                if let Err(e) = crate::passwords::save_pikvm(&pi_address, &pikvm_user.text(), &pikvm_password.text()) {
                    kvms_core::log(&format!("PiKVM credentials not kept: {e}"));
                }
                kvms_core::controller::set_pikvm_audio_mode(
                    pi_address,
                    if pikvm_ssh_audio.is_active() { "ssh".into() } else { "janus".into() },
                );
                if p.name.is_empty() {
                    p.name = "MiSTer (PiKVM)".into();
                }
            } else if let Some(card) = use_card.is_active().then(|| cards.borrow().get(card_row.selected() as usize).cloned()).flatten() {
                p.source = "local".into();
                p.local_format = format_specs.borrow().get(format_row.selected() as usize).cloned().unwrap_or_default();
                p.local_video = card.id;
                p.local_audio = audio_ids.borrow().get(audio_row.selected() as usize).cloned().unwrap_or_default();
                if p.name.is_empty() {
                    p.name = card.name;
                }
            } else {
                p.source = "capture".into();
                if p.local_video.starts_with("jetkvm://")
                    || p.local_video.starts_with("pikvm://")
                    || p.local_video.starts_with("pikvm-ssh://")
                {
                    p.local_video.clear();
                }
            }
            p.stream = stream.text().trim().to_string();
            p.quality = QUALITIES.get(quality.selected() as usize).map_or("auto", |(value, _)| value).to_string();
            p.mister_host = mister_host.text().trim().to_string();
            p.mister_port = port.value() as u16;
            p.mouse_sensitivity = (sensitivity.value() * 100.0).round() / 100.0;
            p.alt_click_is_middle = alt_click.is_active();
            p.raw_mouse = raw_mouse.is_active();
            on_save(p, is_new);
            dialog.close();
        });
    }
    dialog.present(Some(parent));
}
