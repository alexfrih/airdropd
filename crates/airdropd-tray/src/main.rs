use airdropd_tray::{
    apply_receive_mode, display_path_tilde, effective_output_dir, is_french_locale,
    launcher_authorization_pending, load_settings, open_received_files, restart_receiver,
    save_settings, start_receiver, stop_receiver, symbolic_icon_installed, tr, tray_icon,
    try_acquire_tray_lock, ReceiveMode, ReceiverStatus, Settings, APP_ID, APP_NAME,
    ICON_SYMBOLIC_ACTIVE, ICON_SYMBOLIC_OFF,
};
use anyhow::Result;
use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use ksni::blocking::TrayMethods;
use std::cell::{Cell, RefCell};
use std::f64::consts::PI;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const CSS: &str = r#"
* {
  font-family: "Inter", "SF Pro Display", "SF Pro Text", "Noto Sans", sans-serif;
}
window {
  background: #161619;
  color: #f4f5f8;
}
.titlebar-strip {
  background: rgba(255, 255, 255, 0.022);
  border-bottom: 1px solid rgba(255, 255, 255, 0.065);
  padding: 10px 15px;
  min-height: 24px;
}
.tl-group {
  margin-top: 1px;
}
button.tl {
  min-width: 12px;
  min-height: 12px;
  padding: 0;
  margin: 0;
  border-radius: 999px;
  border: 0;
  box-shadow: inset 0 0 0 1px rgba(0, 0, 0, 0.22);
  font-size: 9px;
  font-weight: 800;
  color: transparent;
  transition: color 120ms ease, filter 120ms ease;
}
button.tl-close {
  background: #ff5f57;
}
button.tl-min {
  background: #febc2e;
}
.tl-dim {
  min-width: 12px;
  min-height: 12px;
  border-radius: 999px;
  background: rgba(255, 255, 255, 0.13);
}
.tl-group:hover button.tl-close {
  color: rgba(77, 0, 0, 0.85);
}
.tl-group:hover button.tl-min {
  color: rgba(94, 58, 0, 0.85);
}
.tb-title {
  font-size: 13px;
  font-weight: 600;
  color: rgba(244, 245, 248, 0.84);
}
.tb-pill {
  background: rgba(255, 255, 255, 0.06);
  border: 1px solid rgba(255, 255, 255, 0.09);
  border-radius: 999px;
  padding: 3px 9px;
}
.tb-pill-lbl {
  font-size: 11px;
  font-weight: 600;
  color: rgba(244, 245, 248, 0.74);
  font-feature-settings: "tnum";
}
.tb-dot {
  min-width: 7px;
  min-height: 7px;
  border-radius: 999px;
  background: rgba(244, 245, 248, 0.28);
}
.tb-dot.on {
  background: #30d158;
  box-shadow: 0 0 7px rgba(48, 209, 88, 0.75);
}
.tb-dot.ready {
  background: #ff9f0a;
}

.page {
  padding: 16px 18px 15px;
}
.hero-card {
  background: #1f1f24;
  border: 1px solid rgba(255, 255, 255, 0.08);
  border-radius: 13px;
  padding: 14px 15px;
}
.hero-title {
  color: #ffffff;
  font-size: 15.5px;
  font-weight: 700;
}
.hero-sub {
  color: rgba(244, 245, 248, 0.56);
  font-size: 12px;
}

.seg-track {
  background: #111114;
  border: 1px solid rgba(255, 255, 255, 0.07);
  border-radius: 11px;
  padding: 3px;
}
button.seg-btn {
  min-height: 31px;
  padding: 0 8px;
  border-radius: 8px;
  background: transparent;
  border: 0;
  box-shadow: none;
  color: rgba(244, 245, 248, 0.52);
  font-size: 12.5px;
  font-weight: 600;
  transition: background 140ms ease, color 140ms ease;
}
button.seg-btn:hover {
  color: rgba(244, 245, 248, 0.85);
}
button.seg-btn.seg-active {
  background: #2b2b31;
  color: #ffffff;
  box-shadow: 0 1px 4px rgba(0, 0, 0, 0.4), inset 0 1px 0 rgba(255, 255, 255, 0.14);
}

.group-card {
  background: #1f1f24;
  border: 1px solid rgba(255, 255, 255, 0.08);
  border-radius: 13px;
}
.inset-row {
  padding: 11px 15px;
}
separator.inset-sep {
  background: rgba(255, 255, 255, 0.065);
  min-height: 1px;
}
.row-lbl {
  color: rgba(244, 245, 248, 0.93);
  font-size: 13.5px;
  font-weight: 500;
}
.row-sub {
  color: rgba(244, 245, 248, 0.45);
  font-size: 11.5px;
}

entry.inline-entry {
  background: rgba(255, 255, 255, 0.06);
  color: #ffffff;
  border: 1px solid rgba(255, 255, 255, 0.10);
  border-radius: 8px;
  min-height: 30px;
  padding: 0 10px;
  font-size: 13px;
  box-shadow: none;
}
entry.inline-entry:focus {
  border-color: #0a84ff;
  background: rgba(255, 255, 255, 0.08);
}

button.soft-btn {
  background: rgba(255, 255, 255, 0.09);
  color: #f4f5f8;
  border: 1px solid rgba(255, 255, 255, 0.08);
  border-radius: 8px;
  min-height: 30px;
  padding: 0 11px;
  font-size: 12px;
  font-weight: 600;
  box-shadow: none;
}
button.soft-btn:hover {
  background: rgba(255, 255, 255, 0.15);
}

switch {
  border-radius: 999px;
  background: rgba(255, 255, 255, 0.16);
  border: 0;
  min-width: 42px;
  min-height: 24px;
  padding: 2px;
}
switch:checked {
  background: #30d158;
}
switch > slider {
  border-radius: 999px;
  background: #ffffff;
  min-width: 20px;
  min-height: 20px;
  box-shadow: 0 1px 4px rgba(0, 0, 0, 0.35);
}

.footer-row {
  padding: 2px 3px 0;
}
.footer-meta {
  color: rgba(244, 245, 248, 0.44);
  font-size: 11.5px;
  font-feature-settings: "tnum";
}
.footer-meta.ok {
  color: #30d158;
  font-weight: 600;
}
.footer-meta.error {
  color: #ff453a;
  font-weight: 600;
}
button.footer-link {
  background: transparent;
  border: 0;
  box-shadow: none;
  padding: 2px 6px;
  min-height: 20px;
  color: rgba(244, 245, 248, 0.56);
  font-size: 11.5px;
  font-weight: 600;
  border-radius: 6px;
}
button.footer-link:hover {
  background: rgba(255, 255, 255, 0.08);
  color: #ffffff;
}
.footer-state {
  font-size: 11.5px;
  font-weight: 600;
  color: rgba(244, 245, 248, 0.45);
}
.footer-state.on {
  color: #30d158;
}
.footer-state.ready {
  color: #ff9f0a;
}
"#;

#[derive(Clone, Copy, Debug)]
enum Action {
    OpenSettings,
    SetMode(ReceiveMode),
    Toggle,
    Restart,
    OpenFolder,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EmblemState {
    Off,
    Starting,
    Active,
}

struct TrayApp {
    actions: mpsc::Sender<Action>,
    status: Arc<Mutex<ReceiverStatus>>,
    confirm_incoming: Arc<AtomicBool>,
}

impl TrayApp {
    fn snapshot(&self) -> (ReceiverStatus, bool) {
        let status = self.status.lock().map(|s| s.clone()).unwrap_or_default();
        let confirm = self.confirm_incoming.load(Ordering::Relaxed);
        (status, confirm)
    }
}

impl ksni::Tray for TrayApp {
    // Open the native menu directly on left-click, like Apple's menu bar extras.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        APP_ID.into()
    }

    fn title(&self) -> String {
        APP_NAME.into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::SystemServices
    }

    fn icon_name(&self) -> String {
        let (s, _) = self.snapshot();
        let active = s.receiving || s.service_active;
        let name = if active {
            ICON_SYMBOLIC_ACTIVE
        } else {
            ICON_SYMBOLIC_OFF
        };
        if symbolic_icon_installed(name) {
            name.into()
        } else {
            String::new()
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let (s, _) = self.snapshot();
        let active = s.receiving || s.service_active;
        // 36 px matches 2x HiDPI status bars (18 px logical slot);
        // 22 px covers 1x panels cleanly as fallback when symbolic icons are not installed.
        vec![tray_icon(active, 36), tray_icon(active, 22)]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let (s, _) = self.snapshot();
        let active = s.receiving || s.service_active;
        let description = if s.receiving {
            format!("{} · {}", tr("Active", "Actif"), s.band_summary())
        } else if s.service_active || s.link_up {
            tr(
                "Starting AirDrop radio…",
                "Démarrage de la radio AirDrop…",
            )
            .into()
        } else {
            tr("AirDrop is off", "AirDrop désactivé").into()
        };
        ksni::ToolTip {
            icon_pixmap: vec![tray_icon(active, 36)],
            title: APP_NAME.into(),
            description,
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.actions.send(Action::OpenSettings);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{RadioGroup, RadioItem, StandardItem};
        let (s, confirm) = self.snapshot();
        let mode = ReceiveMode::from_state(&s, confirm);
        let french = is_french_locale();
        let mut items: Vec<ksni::MenuItem<Self>> = Vec::new();

        items.push(
            StandardItem {
                label: s.menu_header(),
                enabled: false,
                ..Default::default()
            }
            .into(),
        );

        if s.upload_count > 0 {
            let plural = if s.upload_count > 1 { "s" } else { "" };
            let peer_part = s
                .last_peer
                .as_deref()
                .map(|p| {
                    if french {
                        format!(" · Dernier : {p}")
                    } else {
                        format!(" · Last: {p}")
                    }
                })
                .unwrap_or_default();
            let label = if french {
                format!("Reçus : {} fichier{plural}{peer_part}", s.upload_count)
            } else {
                format!("Received: {} file{plural}{peer_part}", s.upload_count)
            };
            items.push(
                StandardItem {
                    label,
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }

        items.push(ksni::MenuItem::Separator);

        items.push(
            RadioGroup {
                selected: mode.radio_index(),
                select: Box::new(|tray: &mut Self, idx: usize| {
                    let _ = tray
                        .actions
                        .send(Action::SetMode(ReceiveMode::from_radio_index(idx)));
                }),
                options: vec![
                    RadioItem {
                        label: tr("Off", "Désactivé").into(),
                        ..Default::default()
                    },
                    RadioItem {
                        label: tr("Everyone", "Tout le monde").into(),
                        ..Default::default()
                    },
                    RadioItem {
                        label: tr("Ask First", "Demander d’abord").into(),
                        ..Default::default()
                    },
                ],
            }
            .into(),
        );

        items.push(ksni::MenuItem::Separator);

        items.push(
            StandardItem {
                label: tr("Open Downloads", "Ouvrir Téléchargements").into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.actions.send(Action::OpenFolder);
                }),
                ..Default::default()
            }
            .into(),
        );

        items.push(
            StandardItem {
                label: tr("Settings…", "Paramètres…").into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.actions.send(Action::OpenSettings);
                }),
                ..Default::default()
            }
            .into(),
        );

        if s.service_installed {
            items.push(
                StandardItem {
                    label: tr("Restart Daemon", "Redémarrer le service").into(),
                    activate: Box::new(|tray: &mut Self| {
                        let _ = tray.actions.send(Action::Restart);
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }

        items.push(ksni::MenuItem::Separator);

        items.push(
            StandardItem {
                label: tr("Quit airdropd Tray", "Quitter airdropd").into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.actions.send(Action::Quit);
                }),
                ..Default::default()
            }
            .into(),
        );

        items
    }
}

#[derive(Clone)]
struct Controls {
    window: gtk::ApplicationWindow,
    tb_dot: gtk::Box,
    tb_pill_lbl: gtk::Label,
    emblem: gtk::DrawingArea,
    emblem_state: Rc<Cell<EmblemState>>,
    hero_title: gtk::Label,
    hero_sub: gtk::Label,
    master_switch: gtk::Switch,
    seg_off: gtk::Button,
    seg_everyone: gtk::Button,
    seg_ask: gtk::Button,
    receiver_name: gtk::Entry,
    folder_sub: gtk::Label,
    footer_meta: gtk::Label,
    footer_restart: gtk::Button,
    footer_state: gtk::Label,
    authorization_pending: Rc<Cell<bool>>,
    syncing_ui: Rc<Cell<bool>>,
    status_store: Rc<RefCell<ReceiverStatus>>,
    base_settings: Rc<RefCell<Settings>>,
    transient_feedback: Rc<RefCell<Option<(String, bool, Instant)>>>,
}

impl Controls {
    fn show_feedback(&self, text: &str, is_error: bool) {
        let expires = Instant::now() + Duration::from_secs(if is_error { 6 } else { 3 });
        *self.transient_feedback.borrow_mut() = Some((text.to_string(), is_error, expires));
        self.apply_footer_meta();
    }

    fn apply_footer_meta(&self) {
        let active_fb = {
            let mut fb = self.transient_feedback.borrow_mut();
            if let Some((ref msg, is_err, exp)) = *fb {
                if Instant::now() < exp {
                    Some((msg.clone(), is_err))
                } else {
                    *fb = None;
                    None
                }
            } else {
                None
            }
        };

        self.footer_meta.remove_css_class("ok");
        self.footer_meta.remove_css_class("error");
        if let Some((msg, is_err)) = active_fb {
            self.footer_meta.set_text(&msg);
            if is_err {
                self.footer_meta.add_css_class("error");
            } else {
                self.footer_meta.add_css_class("ok");
            }
            return;
        }

        let s = self.status_store.borrow();
        let french = is_french_locale();
        let text = if s.receiving {
            let rx = if s.upload_count > 0 {
                if french {
                    let p = if s.upload_count > 1 { "s" } else { "" };
                    format!(" · {} reçu{p}", s.upload_count)
                } else {
                    format!(" · {} received", s.upload_count)
                }
            } else {
                String::new()
            };
            let band = match s.channel {
                Some(ch) if ch > 14 => format!("5 GHz ch {ch}"),
                Some(ch) => format!("2.4 GHz ch {ch}"),
                None => "AWDL".into(),
            };
            format!("awdl0 · {band}{rx}")
        } else if s.service_active || s.link_up {
            tr("Starting AWDL interface…", "Démarrage d’awdl0…").into()
        } else {
            tr("awdl0 · standby", "awdl0 · en veille").into()
        };
        self.footer_meta.set_text(&text);
    }

    fn update_status(&self, status: &ReceiverStatus) {
        *self.status_store.borrow_mut() = status.clone();
        let confirm = self.base_settings.borrow().confirm_incoming;
        let mode = ReceiveMode::from_state(status, confirm);

        // Top-right status pill
        self.tb_dot.remove_css_class("on");
        self.tb_dot.remove_css_class("ready");
        if status.receiving {
            self.tb_dot.add_css_class("on");
            self.tb_pill_lbl.set_text(&status.band_pill());
        } else if status.link_up || status.service_active {
            self.tb_dot.add_css_class("ready");
            self.tb_pill_lbl.set_text(tr("Starting…", "Démarrage…"));
        } else {
            self.tb_pill_lbl.set_text(tr("Off", "Inactif"));
        }

        // Hero emblem + copy
        let new_emblem = if status.receiving {
            EmblemState::Active
        } else if status.link_up || status.service_active {
            EmblemState::Starting
        } else {
            EmblemState::Off
        };
        if self.emblem_state.get() != new_emblem {
            self.emblem_state.set(new_emblem);
            self.emblem.queue_draw();
        }

        if status.receiving {
            self.hero_title
                .set_text(tr("AirDrop Receiving", "Réception AirDrop"));
            self.hero_sub.set_text(tr(
                "Visible to nearby iPhone & Mac",
                "Visible par les iPhone et Mac à proximité",
            ));
        } else if status.link_up || status.service_active {
            self.hero_title
                .set_text(tr("Starting AirDrop…", "Démarrage d’AirDrop…"));
            self.hero_sub.set_text(tr(
                "Initializing Wi-Fi radio…",
                "Initialisation de la radio Wi-Fi…",
            ));
        } else {
            self.hero_title
                .set_text(tr("AirDrop Off", "AirDrop désactivé"));
            self.hero_sub.set_text(tr(
                "Turn on to receive from iPhone or Mac",
                "Activez pour recevoir depuis iPhone ou Mac",
            ));
        }

        // Master switch & segmented buttons
        self.syncing_ui.set(true);
        self.master_switch
            .set_active(status.receiving || status.service_active);
        self.syncing_ui.set(false);
        if status.receiving {
            self.authorization_pending.set(false);
            self.master_switch.set_sensitive(true);
        }

        self.set_segmented_active(mode);

        // Footer right state + restart link
        self.footer_restart
            .set_visible(status.service_installed && (status.receiving || status.service_active));
        self.footer_state.remove_css_class("on");
        self.footer_state.remove_css_class("ready");
        if status.receiving {
            self.footer_state.add_css_class("on");
            self.footer_state.set_text(tr("● Active", "● Actif"));
        } else if status.link_up || status.service_active {
            self.footer_state.add_css_class("ready");
            self.footer_state.set_text(tr("● Starting", "● Démarrage"));
        } else {
            self.footer_state.set_text(tr("● Off", "● Désactivé"));
        }

        self.apply_footer_meta();
    }

    fn set_segmented_active(&self, mode: ReceiveMode) {
        for (btn, target) in [
            (&self.seg_off, ReceiveMode::Off),
            (&self.seg_everyone, ReceiveMode::Everyone),
            (&self.seg_ask, ReceiveMode::AskFirst),
        ] {
            if mode == target {
                btn.add_css_class("seg-active");
            } else {
                btn.remove_css_class("seg-active");
            }
        }
    }

    fn commit_receiver_name(&self) {
        let candidate = self.receiver_name.text().trim().to_string();
        let mut settings = self.base_settings.borrow().clone();
        if candidate == settings.receiver_name {
            return;
        }
        settings.receiver_name = candidate;
        if let Err(err) = save_settings(&settings) {
            self.show_feedback(&err.to_string(), true);
            return;
        }
        *self.base_settings.borrow_mut() = settings;
        let s = ReceiverStatus::detect();
        if s.service_installed && (s.receiving || s.service_active) {
            self.show_feedback(tr("Saved · restarting…", "Enregistré · redémarrage…"), false);
            std::thread::spawn(|| {
                let _ = restart_receiver();
            });
        } else {
            self.show_feedback(tr("Saved", "Enregistré"), false);
        }
    }

    fn commit_output_dir(&self, new_dir: PathBuf) {
        let mut settings = self.base_settings.borrow().clone();
        if new_dir == settings.output_dir {
            return;
        }
        settings.output_dir = new_dir.clone();
        if let Err(err) = save_settings(&settings) {
            self.show_feedback(&err.to_string(), true);
            return;
        }
        self.folder_sub.set_text(&display_path_tilde(&new_dir));
        *self.base_settings.borrow_mut() = settings;
        let s = ReceiverStatus::detect();
        if s.service_installed && (s.receiving || s.service_active) {
            self.show_feedback(
                tr("Folder saved · restarting…", "Dossier enregistré · redémarrage…"),
                false,
            );
            std::thread::spawn(|| {
                let _ = restart_receiver();
            });
        } else {
            self.show_feedback(tr("Folder updated", "Dossier mis à jour"), false);
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let settings_only = args.iter().any(|a| a == "--settings");
    let headless_tray = !settings_only
        && (std::env::var_os("AIRDROP_TRAY_HIDDEN").is_some()
            || args.iter().any(|a| a == "--tray"));

    if headless_tray {
        return run_headless_tray();
    }
    run_gtk_app(settings_only)
}

/// Pure-Rust tray daemon: zero GTK4 / Wayland surface initialization (~15 MB
/// RSS idle, zero windows), opens the settings window on demand via `--settings`.
fn run_headless_tray() -> Result<()> {
    let Some(_tray_lock) = try_acquire_tray_lock()? else {
        // Another airdropd-tray instance already owns the tray icon.
        return Ok(());
    };
    let initial = ReceiverStatus::detect();
    let initial_confirm = load_settings().confirm_incoming;
    let status = Arc::new(Mutex::new(initial.clone()));
    let confirm_flag = Arc::new(AtomicBool::new(initial_confirm));
    let (action_tx, action_rx) = mpsc::channel();
    let tray = TrayApp {
        actions: action_tx,
        status: Arc::clone(&status),
        confirm_incoming: Arc::clone(&confirm_flag),
    };
    let handle = tray.spawn()?;

    let mut last_status = initial;
    let mut last_confirm = initial_confirm;
    loop {
        match action_rx.recv_timeout(Duration::from_millis(900)) {
            Ok(Action::Quit) => break,
            Ok(Action::Toggle) => {
                let s = load_settings();
                let current = ReceiverStatus::detect();
                std::thread::spawn(move || {
                    if current.receiving || current.service_active {
                        let _ = stop_receiver();
                    } else {
                        let _ = start_receiver(&s);
                    }
                });
            }
            Ok(Action::SetMode(mode)) => {
                let mut s = load_settings();
                if mode != ReceiveMode::Off {
                    confirm_flag.store(mode == ReceiveMode::AskFirst, Ordering::Relaxed);
                }
                std::thread::spawn(move || {
                    let _ = apply_receive_mode(mode, &mut s);
                });
            }
            Ok(Action::Restart) => {
                std::thread::spawn(|| {
                    let _ = restart_receiver();
                });
            }
            Ok(Action::OpenFolder) => {
                let s = load_settings();
                let _ = open_received_files(&s);
            }
            Ok(Action::OpenSettings) => {
                if let Ok(exe) = std::env::current_exe() {
                    if let Ok(mut child) = Command::new(exe)
                        .arg("--settings")
                        .env_remove("AIRDROP_TRAY_HIDDEN")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                    {
                        std::thread::spawn(move || {
                            let _ = child.wait();
                        });
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        let current = ReceiverStatus::detect();
        let current_confirm = load_settings().confirm_incoming;
        if current != last_status || current_confirm != last_confirm {
            last_status = current.clone();
            last_confirm = current_confirm;
            if let Ok(mut guard) = status.lock() {
                *guard = current;
            }
            confirm_flag.store(current_confirm, Ordering::Relaxed);
            let _ = handle.update(|_| {});
        }
    }

    handle.shutdown().wait();
    Ok(())
}

fn run_gtk_app(settings_only: bool) -> Result<()> {
    // Only acquire the tray lock (and spawn a tray icon) when invoked without
    // `--settings` AND no background `--tray` daemon is already running.
    // If a tray daemon is already running, act purely as a single-instance
    // Settings window so launching from the app menu never duplicates the icon.
    let tray_lock = if settings_only {
        None
    } else {
        try_acquire_tray_lock()?
    };
    let owns_tray = tray_lock.is_some();

    let settings = load_settings();
    let skip_auto_start = std::env::var_os("AIRDROP_TRAY_SKIP_AUTO_START").is_some();
    let initial_status = ReceiverStatus::detect();
    let status = Arc::new(Mutex::new(initial_status.clone()));
    let confirm_flag = Arc::new(AtomicBool::new(settings.confirm_incoming));
    let (action_tx, action_rx) = mpsc::channel();
    let action_rx = Rc::new(action_rx);

    // Unified GTK application_id guarantees at most ONE settings window across
    // both `--settings` (from tray menu) and direct app-launcher invocation:
    // a second launch simply raises and focuses the existing window.
    let app = gtk::Application::builder().application_id(APP_ID).build();

    let tray_handle = if !owns_tray {
        None
    } else {
        let tray = TrayApp {
            actions: action_tx.clone(),
            status: Arc::clone(&status),
            confirm_incoming: Arc::clone(&confirm_flag),
        };
        Some(tray.spawn()?)
    };

    let close_exits = !owns_tray;
    let start_settings = settings.clone();
    let start_tx = action_tx.clone();
    let tray_for_app = tray_handle.clone();
    let confirm_for_app = Arc::clone(&confirm_flag);
    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        let controls = build_window(app, &start_settings, start_tx.clone(), close_exits);
        let last_status = Rc::new(RefCell::new(ReceiverStatus::detect()));
        controls.update_status(&last_status.borrow());
        controls.window.present();
        gtk::prelude::GtkWindowExt::set_focus(&controls.window, None::<&gtk::Widget>);

        let controls_tick = controls.clone();
        let app_tick = app.clone();
        let status_tick = Arc::clone(&status);
        let confirm_tick = Arc::clone(&confirm_for_app);
        let tray_tick = tray_for_app.clone();
        let action_rx = Rc::clone(&action_rx);
        glib::timeout_add_local(Duration::from_millis(500), move || {
            while let Ok(action) = action_rx.try_recv() {
                handle_action(action, &controls_tick, &app_tick, &confirm_tick);
            }

            let current = ReceiverStatus::detect();
            if current != *last_status.borrow() {
                *last_status.borrow_mut() = current.clone();
                controls_tick.update_status(&current);
                if let Ok(mut guard) = status_tick.lock() {
                    *guard = current.clone();
                }
                if let Some(ref handle) = tray_tick {
                    let _ = handle.update(|_| {});
                }
            } else {
                controls_tick.apply_footer_meta();
            }
            if controls_tick.authorization_pending.get()
                && (current.receiving || !launcher_authorization_pending())
            {
                controls_tick.authorization_pending.set(false);
                controls_tick.master_switch.set_sensitive(true);
                if !current.receiving {
                    controls_tick.show_feedback(
                        tr("Authorization cancelled", "Autorisation annulée"),
                        true,
                    );
                }
            }
            glib::ControlFlow::Continue
        });

        if owns_tray
            && start_settings.start_receiver_on_launch
            && !initial_status.receiving
            && !skip_auto_start
        {
            let _ = action_tx.send(Action::Toggle);
        }
    });
    // Pass empty argv so GTK/GApplication does not reject our `--settings` flag.
    app.run_with_args::<&str>(&[]);
    if let Some(handle) = tray_handle {
        handle.shutdown().wait();
    }
    drop(tray_lock);
    Ok(())
}

fn handle_action(
    action: Action,
    controls: &Controls,
    app: &gtk::Application,
    confirm_flag: &Arc<AtomicBool>,
) {
    match action {
        Action::OpenSettings => controls.window.present(),
        Action::SetMode(mode) => {
            controls.set_segmented_active(mode);
            let mut settings = controls.base_settings.borrow().clone();
            match mode {
                ReceiveMode::Off => {
                    controls.show_feedback(
                        tr("Turning AirDrop off…", "Désactivation d’AirDrop…"),
                        false,
                    );
                    std::thread::spawn(|| {
                        let _ = stop_receiver();
                    });
                }
                ReceiveMode::Everyone | ReceiveMode::AskFirst => {
                    let want_confirm = mode == ReceiveMode::AskFirst;
                    settings.confirm_incoming = want_confirm;
                    *controls.base_settings.borrow_mut() = settings.clone();
                    confirm_flag.store(want_confirm, Ordering::Relaxed);
                    let status = ReceiverStatus::detect();
                    if !status.service_installed && !status.receiving {
                        controls.set_segmented_active(ReceiveMode::Off);
                        controls.show_feedback(
                            tr(
                                "Install daemon first: sudo ./tools/install.sh $USER",
                                "Installez d’abord : sudo ./tools/install.sh $USER",
                            ),
                            true,
                        );
                        return;
                    } else {
                        controls.show_feedback(
                            if mode == ReceiveMode::AskFirst {
                                tr("Mode: Ask First", "Mode : Demander d’abord")
                            } else {
                                tr("Mode: Everyone", "Mode : Tout le monde")
                            },
                            false,
                        );
                    }
                    std::thread::spawn(move || {
                        let _ = apply_receive_mode(mode, &mut settings);
                    });
                }
            }
        }
        Action::Toggle => {
            let status = ReceiverStatus::detect();
            if status.receiving || status.service_active {
                handle_action(Action::SetMode(ReceiveMode::Off), controls, app, confirm_flag);
            } else {
                let target = if controls.base_settings.borrow().confirm_incoming {
                    ReceiveMode::AskFirst
                } else {
                    ReceiveMode::Everyone
                };
                handle_action(Action::SetMode(target), controls, app, confirm_flag);
            }
        }
        Action::Restart => {
            controls.show_feedback(tr("Restarting daemon…", "Redémarrage du service…"), false);
            std::thread::spawn(|| {
                let _ = restart_receiver();
            });
        }
        Action::OpenFolder => {
            let settings = controls.base_settings.borrow().clone();
            if let Err(error) = open_received_files(&settings) {
                controls.show_feedback(&error.to_string(), true);
            }
        }
        Action::Quit => app.quit(),
    }
}

fn draw_airdrop_emblem(cr: &gtk::cairo::Context, width: i32, height: i32, state: EmblemState) {
    let w = width as f64;
    let h = height as f64;
    let cx = w * 0.5;
    let cy = h * 0.5;
    let r_bg = (w.min(h) * 0.5) - 0.5;

    // Circular Apple-style emblem plate
    cr.arc(cx, cy, r_bg, 0.0, 2.0 * PI);
    match state {
        EmblemState::Active => {
            let grad = gtk::cairo::LinearGradient::new(0.0, 0.0, 0.0, h);
            grad.add_color_stop_rgb(0.0, 0.157, 0.596, 1.0); // #2898ff
            grad.add_color_stop_rgb(1.0, 0.039, 0.478, 1.0); // #0a7aff
            let _ = cr.set_source(&grad);
        }
        EmblemState::Starting => {
            let grad = gtk::cairo::LinearGradient::new(0.0, 0.0, 0.0, h);
            grad.add_color_stop_rgb(0.0, 1.0, 0.68, 0.14);
            grad.add_color_stop_rgb(1.0, 0.92, 0.52, 0.04);
            let _ = cr.set_source(&grad);
        }
        EmblemState::Off => {
            cr.set_source_rgb(0.18, 0.18, 0.21);
        }
    }
    let _ = cr.fill();

    // Concentric AirDrop arcs (open wedge at bottom ±42° from +y axis)
    let glyph_alpha = if state == EmblemState::Off { 0.46 } else { 1.0 };
    cr.set_source_rgba(1.0, 1.0, 1.0, glyph_alpha);
    cr.set_line_cap(gtk::cairo::LineCap::Round);

    let g_cy = h * 0.54;
    let dot_r = w * 0.048;
    cr.arc(cx, g_cy, dot_r, 0.0, 2.0 * PI);
    let _ = cr.fill();

    let stroke = (w * 0.046).max(1.5);
    cr.set_line_width(stroke);
    let wedge = 42.0_f64.to_radians();
    // In Cairo, +y (straight down) is PI/2. Draw clockwise from PI/2 + wedge to PI/2 - wedge + 2*PI.
    let start_angle = PI * 0.5 + wedge;
    let end_angle = PI * 2.5 - wedge;
    for frac in [0.125, 0.205, 0.285] {
        cr.new_sub_path();
        cr.arc(cx, g_cy, w * frac, start_angle, end_angle);
        let _ = cr.stroke();
    }
}

fn build_window(
    app: &gtk::Application,
    settings: &Settings,
    actions: mpsc::Sender<Action>,
    close_exits: bool,
) -> Controls {
    install_css();
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title(APP_NAME)
        .default_width(420)
        .default_height(418)
        .resizable(false)
        .decorated(true)
        .build();
    if !close_exits {
        window.connect_close_request(|window| {
            window.set_visible(false);
            glib::Propagation::Stop
        });
    }

    // Escape closes the settings window cleanly.
    let key_ctl = gtk::EventControllerKey::new();
    let esc_win = window.clone();
    key_ctl.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape {
            esc_win.close();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(key_ctl);

    // ---- Integrated CSD Titlebar with macOS / Klack traffic lights ----
    let titlebar = gtk::CenterBox::new();
    titlebar.add_css_class("titlebar-strip");

    let tl_group = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    tl_group.add_css_class("tl-group");
    tl_group.set_valign(gtk::Align::Center);

    let close_btn = gtk::Button::with_label("×");
    close_btn.add_css_class("tl");
    close_btn.add_css_class("tl-close");
    close_btn.set_focusable(false);
    close_btn.set_tooltip_text(Some(tr("Close", "Fermer")));
    let close_win = window.clone();
    close_btn.connect_clicked(move |_| close_win.close());
    tl_group.append(&close_btn);

    let min_btn = gtk::Button::with_label("−");
    min_btn.add_css_class("tl");
    min_btn.add_css_class("tl-min");
    min_btn.set_focusable(false);
    min_btn.set_tooltip_text(Some(tr("Minimize", "Réduire")));
    let min_win = window.clone();
    min_btn.connect_clicked(move |_| min_win.minimize());
    tl_group.append(&min_btn);

    let dim_dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dim_dot.add_css_class("tl-dim");
    dim_dot.set_valign(gtk::Align::Center);
    tl_group.append(&dim_dot);
    titlebar.set_start_widget(Some(&tl_group));

    let tb_title = gtk::Label::new(Some(APP_NAME));
    tb_title.add_css_class("tb-title");
    titlebar.set_center_widget(Some(&tb_title));

    let tb_pill = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    tb_pill.add_css_class("tb-pill");
    tb_pill.set_valign(gtk::Align::Center);
    let tb_dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    tb_dot.add_css_class("tb-dot");
    tb_dot.set_valign(gtk::Align::Center);
    let tb_pill_lbl = gtk::Label::new(Some("5 GHz"));
    tb_pill_lbl.add_css_class("tb-pill-lbl");
    tb_pill.append(&tb_dot);
    tb_pill.append(&tb_pill_lbl);
    titlebar.set_end_widget(Some(&tb_pill));

    let titlebar_handle = gtk::WindowHandle::new();
    titlebar_handle.set_child(Some(&titlebar));
    window.set_titlebar(Some(&titlebar_handle));

    // ---- Main body ----
    let page = gtk::Box::new(gtk::Orientation::Vertical, 14);
    page.add_css_class("page");
    window.set_child(Some(&page));

    // 1. Hero AirDrop plate
    let hero = gtk::Box::new(gtk::Orientation::Horizontal, 13);
    hero.add_css_class("hero-card");

    let emblem_state = Rc::new(Cell::new(EmblemState::Off));
    let emblem = gtk::DrawingArea::new();
    emblem.set_content_width(42);
    emblem.set_content_height(42);
    emblem.set_valign(gtk::Align::Center);
    let draw_state = emblem_state.clone();
    emblem.set_draw_func(move |_area, cr, w, h| {
        draw_airdrop_emblem(cr, w, h, draw_state.get());
    });
    hero.append(&emblem);

    let hero_copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
    hero_copy.set_hexpand(true);
    hero_copy.set_valign(gtk::Align::Center);
    let hero_title = gtk::Label::new(None);
    hero_title.set_halign(gtk::Align::Start);
    hero_title.add_css_class("hero-title");
    let hero_sub = gtk::Label::new(None);
    hero_sub.set_halign(gtk::Align::Start);
    hero_sub.set_wrap(true);
    hero_sub.add_css_class("hero-sub");
    hero_copy.append(&hero_title);
    hero_copy.append(&hero_sub);
    hero.append(&hero_copy);

    let master_switch = gtk::Switch::new();
    master_switch.set_valign(gtk::Align::Center);
    let authorization_pending = Rc::new(Cell::new(false));
    let syncing_ui = Rc::new(Cell::new(false));
    let status_store = Rc::new(RefCell::new(ReceiverStatus::detect()));
    {
        let toggle_tx = actions.clone();
        let pending = authorization_pending.clone();
        let syncing = syncing_ui.clone();
        let st = status_store.clone();
        master_switch.connect_state_set(move |switch, state| {
            if syncing.get() {
                return glib::Propagation::Proceed;
            }
            if pending.get() {
                switch.set_active(false);
                return glib::Propagation::Stop;
            }
            let s = st.borrow();
            if state && !s.receiving && !s.service_installed {
                pending.set(true);
                switch.set_sensitive(false);
                switch.set_active(false);
            }
            let _ = toggle_tx.send(Action::Toggle);
            glib::Propagation::Stop
        });
    }
    hero.append(&master_switch);
    page.append(&hero);

    // 2. 3-way segmented control (Off | Everyone | Ask First)
    let seg_track = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    seg_track.add_css_class("seg-track");
    seg_track.set_homogeneous(true);

    let seg_off = gtk::Button::with_label(tr("Off", "Désactivé"));
    let seg_everyone = gtk::Button::with_label(tr("Everyone", "Tout le monde"));
    let seg_ask = gtk::Button::with_label(tr("Ask First", "Demander"));
    for (btn, mode) in [
        (&seg_off, ReceiveMode::Off),
        (&seg_everyone, ReceiveMode::Everyone),
        (&seg_ask, ReceiveMode::AskFirst),
    ] {
        btn.add_css_class("seg-btn");
        btn.set_focus_on_click(false);
        let tx = actions.clone();
        btn.connect_clicked(move |_| {
            let _ = tx.send(Action::SetMode(mode));
        });
        seg_track.append(btn);
    }
    page.append(&seg_track);

    // 3. Grouped inset settings list (Apple System Settings style)
    let group = gtk::Box::new(gtk::Orientation::Vertical, 0);
    group.add_css_class("group-card");

    // Row 1: Visible as
    let name_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    name_row.add_css_class("inset-row");
    let name_copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
    name_copy.set_hexpand(true);
    name_copy.set_valign(gtk::Align::Center);
    let name_lbl = gtk::Label::new(Some(tr("Visible as", "Nom affiché")));
    name_lbl.set_halign(gtk::Align::Start);
    name_lbl.add_css_class("row-lbl");
    let name_sub = gtk::Label::new(Some(tr(
        "Shown in Apple Share sheet",
        "Affiché sur iPhone et Mac",
    )));
    name_sub.set_halign(gtk::Align::Start);
    name_sub.add_css_class("row-sub");
    name_copy.append(&name_lbl);
    name_copy.append(&name_sub);
    name_row.append(&name_copy);

    let receiver_name = gtk::Entry::builder()
        .text(settings.receiver_name.as_str())
        .width_request(158)
        .xalign(1.0)
        .valign(gtk::Align::Center)
        .build();
    receiver_name.add_css_class("inline-entry");
    name_row.append(&receiver_name);
    group.append(&name_row);

    group.append(&inset_separator());

    // Row 2: Save files to
    let folder_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    folder_row.add_css_class("inset-row");
    let folder_copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
    folder_copy.set_hexpand(true);
    folder_copy.set_valign(gtk::Align::Center);
    let folder_lbl = gtk::Label::new(Some(tr("Save files to", "Enregistrer dans")));
    folder_lbl.set_halign(gtk::Align::Start);
    folder_lbl.add_css_class("row-lbl");
    let folder_sub = gtk::Label::new(Some(&display_path_tilde(&effective_output_dir(settings))));
    folder_sub.set_halign(gtk::Align::Start);
    folder_sub.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    folder_sub.add_css_class("row-sub");
    folder_copy.append(&folder_lbl);
    folder_copy.append(&folder_sub);
    folder_row.append(&folder_copy);

    let folder_btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    folder_btns.set_valign(gtk::Align::Center);
    let change_btn = gtk::Button::with_label(tr("Change…", "Choisir…"));
    change_btn.add_css_class("soft-btn");
    change_btn.set_focus_on_click(false);
    folder_btns.append(&change_btn);

    let open_btn = gtk::Button::with_label(tr("Open", "Ouvrir"));
    open_btn.add_css_class("soft-btn");
    open_btn.set_focus_on_click(false);
    let open_tx = actions.clone();
    open_btn.connect_clicked(move |_| {
        let _ = open_tx.send(Action::OpenFolder);
    });
    folder_btns.append(&open_btn);
    folder_row.append(&folder_btns);
    group.append(&folder_row);

    group.append(&inset_separator());

    // Row 3: Launch at login
    let login_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    login_row.add_css_class("inset-row");
    let login_copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
    login_copy.set_hexpand(true);
    login_copy.set_valign(gtk::Align::Center);
    let login_lbl = gtk::Label::new(Some(tr("Launch at login", "Lancer au démarrage")));
    login_lbl.set_halign(gtk::Align::Start);
    login_lbl.add_css_class("row-lbl");
    let login_sub = gtk::Label::new(Some(tr(
        "Keep tray icon in menu bar",
        "Garder l’icône dans la barre système",
    )));
    login_sub.set_halign(gtk::Align::Start);
    login_sub.add_css_class("row-sub");
    login_copy.append(&login_lbl);
    login_copy.append(&login_sub);
    login_row.append(&login_copy);

    let start_at_login = gtk::Switch::builder()
        .active(settings.start_at_login)
        .valign(gtk::Align::Center)
        .build();
    login_row.append(&start_at_login);
    group.append(&login_row);

    page.append(&group);

    // 4. Minimal footer status strip (zero Save button — instant apply!)
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.add_css_class("footer-row");
    let footer_meta = gtk::Label::new(Some(""));
    footer_meta.set_halign(gtk::Align::Start);
    footer_meta.set_hexpand(true);
    footer_meta.set_ellipsize(gtk::pango::EllipsizeMode::End);
    footer_meta.add_css_class("footer-meta");
    footer.append(&footer_meta);

    let footer_restart = gtk::Button::with_label(tr("Restart", "Redémarrer"));
    footer_restart.add_css_class("footer-link");
    footer_restart.set_focusable(false);
    let restart_tx = actions.clone();
    footer_restart.connect_clicked(move |_| {
        let _ = restart_tx.send(Action::Restart);
    });
    footer.append(&footer_restart);

    let footer_state = gtk::Label::new(Some(""));
    footer_state.add_css_class("footer-state");
    footer.append(&footer_state);
    page.append(&footer);

    let controls = Controls {
        window: window.clone(),
        tb_dot,
        tb_pill_lbl,
        emblem,
        emblem_state,
        hero_title,
        hero_sub,
        master_switch,
        seg_off,
        seg_everyone,
        seg_ask,
        receiver_name: receiver_name.clone(),
        folder_sub,
        footer_meta,
        footer_restart,
        footer_state,
        authorization_pending,
        syncing_ui,
        status_store,
        base_settings: Rc::new(RefCell::new(settings.clone())),
        transient_feedback: Rc::new(RefCell::new(None)),
    };

    // Instant-apply handlers (name on Enter / blur, folder on pick, login switch on toggle)
    {
        let c = controls.clone();
        receiver_name.connect_activate(move |_| c.commit_receiver_name());
        let focus_ctl = gtk::EventControllerFocus::new();
        let c_blur = controls.clone();
        focus_ctl.connect_leave(move |_| c_blur.commit_receiver_name());
        receiver_name.add_controller(focus_ctl);
    }

    {
        let c = controls.clone();
        let chooser_win = window;
        change_btn.connect_clicked(move |_| {
            let chooser = gtk::FileDialog::builder()
                .title(tr(
                    "Choose received files folder",
                    "Choisir le dossier de réception",
                ))
                .modal(true)
                .build();
            let c_pick = c.clone();
            chooser.select_folder(
                Some(&chooser_win),
                None::<&gtk::gio::Cancellable>,
                move |result| {
                    if let Ok(file) = result {
                        if let Some(path) = file.path() {
                            c_pick.commit_output_dir(path);
                        }
                    }
                },
            );
        });
    }

    {
        let c = controls.clone();
        start_at_login.connect_state_set(move |_, active| {
            let mut s = c.base_settings.borrow().clone();
            s.start_at_login = active;
            match save_settings(&s) {
                Ok(()) => {
                    *c.base_settings.borrow_mut() = s;
                    c.show_feedback(tr("Saved", "Enregistré"), false);
                }
                Err(err) => c.show_feedback(&err.to_string(), true),
            }
            glib::Propagation::Proceed
        });
    }

    controls
}

fn inset_separator() -> gtk::Separator {
    let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
    sep.add_css_class("inset-sep");
    sep
}

fn install_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}
