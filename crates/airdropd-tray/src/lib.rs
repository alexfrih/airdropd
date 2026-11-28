use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const APP_ID: &str = "org.airdropd.Tray";
pub const APP_NAME: &str = "airdropd";
pub const APP_ICON: &str = "airdropd";
pub const ICON_SYMBOLIC_ACTIVE: &str = "airdropd-active-symbolic";
pub const ICON_SYMBOLIC_OFF: &str = "airdropd-off-symbolic";
pub const SYSTEMD_SERVICE: &str = "airdropd.service";
const SYSTEMD_UNIT_PATH: &str = "/etc/systemd/system/airdropd.service";
const SERVICE_ENV_PATH: &str = "/etc/airdropd/airdropd.env";
const LEGACY_SYSTEMD_SERVICE: &str = "airdrop-receiver.service";
const LEGACY_SYSTEMD_UNIT_PATH: &str = "/etc/systemd/system/airdrop-receiver.service";
const LEGACY_SERVICE_ENV_PATH: &str = "/etc/airdrop-linux/receiver.env";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiveMode {
    Off,
    Everyone,
    AskFirst,
}

impl ReceiveMode {
    pub fn from_state(status: &ReceiverStatus, confirm_incoming: bool) -> Self {
        if !status.receiving && !status.service_active && !status.link_up {
            Self::Off
        } else if confirm_incoming {
            Self::AskFirst
        } else {
            Self::Everyone
        }
    }

    pub fn radio_index(self) -> usize {
        match self {
            Self::Off => 0,
            Self::Everyone => 1,
            Self::AskFirst => 2,
        }
    }

    pub fn from_radio_index(index: usize) -> Self {
        match index {
            1 => Self::Everyone,
            2 => Self::AskFirst,
            _ => Self::Off,
        }
    }
}

/// Returns `true` when a POSIX locale value (e.g. `fr_FR.UTF-8`) selects French.
pub fn is_french_lang(val: &str) -> bool {
    let first = val.trim().split(':').next().unwrap_or("").trim();
    first.len() >= 2 && first[..2].eq_ignore_ascii_case("fr")
}

/// Detect whether the active desktop locale is French (`LC_ALL`, `LC_MESSAGES`,
/// or `LANG`). Defaults to English for all other locales.
pub fn is_french_locale() -> bool {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return is_french_lang(trimmed);
            }
        }
    }
    false
}

/// Pick the localized string for the current locale (English default, French
/// when `LC_ALL` / `LC_MESSAGES` / `LANG` starts with `fr`).
pub fn tr(en: &'static str, fr: &'static str) -> &'static str {
    if is_french_locale() { fr } else { en }
}

fn parse_env_bool(val: Option<&str>) -> bool {
    matches!(
        val.map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

/// Apple device silhouettes recognised by iOS's AirDrop picker (`ReceiverModelName`).
pub const MODEL_CHOICES: &[(&str, &str)] = &[
    ("MacBookPro", "MacBook Pro"),
    ("MacStudio", "Mac Studio"),
    ("iMac", "iMac"),
    ("MacPro", "Mac Pro"),
    ("Macmini", "Mac mini"),
    ("MacBookAir", "MacBook Air"),
];

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct Settings {
    pub receiver_name: String,
    pub receiver_model: String,
    pub wifi_interface: String,
    pub connection_profile: String,
    pub channel: u16,
    pub flags: String,
    pub output_dir: PathBuf,
    pub confirm_incoming: bool,
    pub start_receiver_on_launch: bool,
    pub start_at_login: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let home = home_dir();
        Self {
            receiver_name: user_or_service_env_value("RECEIVER_NAME").unwrap_or_else(hostname),
            receiver_model: user_or_service_env_value("RECEIVER_MODEL")
                .filter(|m| is_valid_model(m))
                .unwrap_or_else(|| "MacBookPro".into()),
            wifi_interface: "wlan0".into(),
            connection_profile: "Wi-Fi".into(),
            channel: 149,
            flags: "6".into(),
            output_dir: user_or_service_env_value("OUTPUT_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("Downloads")),
            confirm_incoming: parse_env_bool(
                user_or_service_env_value("CONFIRM_INCOMING").as_deref(),
            ),
            start_receiver_on_launch: false,
            start_at_login: true,
        }
    }
}

pub fn is_valid_model(model: &str) -> bool {
    MODEL_CHOICES.iter().any(|(id, _)| *id == model)
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        let name = self.receiver_name.trim();
        if name.is_empty() {
            bail!(
                "{}",
                tr(
                    "Computer name cannot be empty",
                    "Le nom de l’ordinateur ne peut pas être vide"
                )
            );
        }
        if name.len() > 64 || name.chars().any(|c| c.is_control()) {
            bail!(
                "{}",
                tr(
                    "Computer name is too long or contains invalid characters",
                    "Le nom de l’ordinateur est trop long ou contient des caractères invalides"
                )
            );
        }
        if !is_valid_model(&self.receiver_model) {
            bail!(
                "{}",
                tr(
                    "Unsupported device model",
                    "Modèle d’appareil non pris en charge"
                )
            );
        }
        if self.wifi_interface.trim().is_empty() {
            bail!(
                "{}",
                tr(
                    "Wi-Fi interface cannot be empty",
                    "L’interface Wi-Fi ne peut pas être vide"
                )
            );
        }
        if self.connection_profile.trim().is_empty() {
            bail!(
                "{}",
                tr(
                    "Network profile cannot be empty",
                    "Le profil réseau ne peut pas être vide"
                )
            );
        }
        if !matches!(self.channel, 6 | 44 | 149) {
            bail!(
                "{}",
                tr(
                    "Channel must be 6, 44, or 149",
                    "Le canal doit être 6, 44 ou 149"
                )
            );
        }
        parse_flags(&self.flags)?;
        if !self.output_dir.is_absolute() {
            bail!(
                "{}",
                tr(
                    "Received files folder must be an absolute path",
                    "Le dossier de réception doit être un chemin absolu"
                )
            );
        }
        if !self.output_dir.starts_with(home_dir())
            || self
                .output_dir
                .components()
                .any(|part| part == Component::ParentDir)
        {
            bail!(
                "{}",
                tr(
                    "Received files folder must stay inside your home directory",
                    "Le dossier de réception doit rester dans votre dossier personnel"
                )
            );
        }
        Ok(())
    }

    pub fn launcher_args(&self) -> Vec<String> {
        vec![
            self.wifi_interface.clone(),
            self.connection_profile.clone(),
            self.receiver_name.clone(),
            self.channel.to_string(),
            self.flags.clone(),
            self.output_dir.display().to_string(),
        ]
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReceiverStatus {
    pub link_up: bool,
    pub receiving: bool,
    pub channel: Option<u16>,
    pub receiver_name: Option<String>,
    pub upload_count: u64,
    pub last_peer: Option<String>,
    pub service_installed: bool,
    pub service_active: bool,
}

#[derive(Deserialize)]
struct FilinStatusJson {
    current_channel: Option<u16>,
}

#[derive(Deserialize)]
struct LuftliftStatusJson {
    receiver_name: Option<String>,
    upload_count: Option<u64>,
    last_peer: Option<String>,
}

impl ReceiverStatus {
    pub fn detect() -> Self {
        let filin: Option<FilinStatusJson> = fetch_local_status(9930);
        let luftlift: Option<LuftliftStatusJson> = fetch_local_status(9931);
        let service_installed = systemd_service_installed();
        let service_active = if service_installed {
            systemd_service_active()
        } else {
            false
        };
        let link_up = filin.is_some();
        let receiving = luftlift.is_some();
        let channel = filin.and_then(|s| s.current_channel).filter(|&c| c > 0);
        let (receiver_name, upload_count, last_peer) = match luftlift {
            Some(s) => (
                s.receiver_name.filter(|n| !n.trim().is_empty()),
                s.upload_count.unwrap_or(0),
                s.last_peer.filter(|p| !p.trim().is_empty()),
            ),
            None => (None, 0, None),
        };
        Self {
            link_up,
            receiving,
            channel,
            receiver_name,
            upload_count,
            last_peer,
            service_installed,
            service_active,
        }
    }

    pub fn band_pill(&self) -> String {
        match self.channel {
            Some(ch) if ch > 14 => format!("5 GHz · {ch}"),
            Some(ch) => format!("2.4 GHz · {ch}"),
            None => "AWDL".into(),
        }
    }

    pub fn band_summary(&self) -> String {
        self.band_summary_for_locale(is_french_locale())
    }

    pub fn band_summary_for_locale(&self, french: bool) -> String {
        match self.channel {
            Some(ch) if ch > 14 => {
                if french {
                    format!("5 GHz (canal {ch})")
                } else {
                    format!("5 GHz (channel {ch})")
                }
            }
            Some(ch) => {
                if french {
                    format!("2,4 GHz (canal {ch})")
                } else {
                    format!("2.4 GHz (channel {ch})")
                }
            }
            None => "Wi-Fi AWDL".into(),
        }
    }

    pub fn menu_header(&self) -> String {
        self.menu_header_for_locale(is_french_locale())
    }

    pub fn menu_header_for_locale(&self, french: bool) -> String {
        if self.receiving {
            let name = self
                .receiver_name
                .as_deref()
                .filter(|n| !n.is_empty())
                .unwrap_or("Linux");
            let state = if french { "Actif" } else { "On" };
            format!(
                "AirDrop · {state}\n{} · {name}",
                self.band_summary_for_locale(french)
            )
        } else if self.service_active || self.link_up {
            if french {
                "AirDrop · Démarrage…\nInitialisation de la radio".into()
            } else {
                "AirDrop · Starting…\nInitializing radio".into()
            }
        } else if french {
            "AirDrop · Désactivé\nInactif".into()
        } else {
            "AirDrop · Off\nInactive".into()
        }
    }

    pub fn label(&self) -> &'static str {
        if self.receiving {
            tr(
                "Visible to nearby Apple devices",
                "Visible par les appareils Apple à proximité",
            )
        } else if self.link_up || self.service_active {
            tr("Starting AirDrop radio", "Démarrage de la radio AirDrop")
        } else {
            tr(
                "Turn on to receive files from nearby Apple devices",
                "Activez pour recevoir des fichiers d’un iPhone ou d’un Mac",
            )
        }
    }
}

pub fn active_systemd_service() -> Option<&'static str> {
    if Path::new(SYSTEMD_UNIT_PATH).is_file() {
        Some(SYSTEMD_SERVICE)
    } else if Path::new(LEGACY_SYSTEMD_UNIT_PATH).is_file() {
        Some(LEGACY_SYSTEMD_SERVICE)
    } else {
        None
    }
}

pub fn systemd_service_installed() -> bool {
    active_systemd_service().is_some()
}

fn systemd_service_active() -> bool {
    let Some(unit) = active_systemd_service() else {
        return false;
    };
    Command::new("systemctl")
        .args(["is-active", "--quiet", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn user_receiver_env_path() -> PathBuf {
    if active_systemd_service() == Some(LEGACY_SYSTEMD_SERVICE) {
        config_home().join("airdrop-linux/receiver.env")
    } else {
        config_home().join("airdropd/airdropd.env")
    }
}

pub fn service_env_value(key: &str) -> Option<String> {
    for path in [SERVICE_ENV_PATH, LEGACY_SERVICE_ENV_PATH] {
        if let Ok(contents) = fs::read_to_string(path) {
            if let Some(val) = parse_env_value(&contents, key) {
                return Some(val);
            }
        }
    }
    None
}

pub fn user_or_service_env_value(key: &str) -> Option<String> {
    for path in [
        user_receiver_env_path(),
        config_home().join("airdropd/airdropd.env"),
        config_home().join("airdrop-linux/receiver.env"),
    ] {
        if let Ok(contents) = fs::read_to_string(path) {
            if let Some(val) = parse_env_value(&contents, key) {
                return Some(val);
            }
        }
    }
    service_env_value(key)
}

fn parse_env_value(contents: &str, key: &str) -> Option<String> {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == key {
                let val = v.trim().trim_matches('"').trim_matches('\'');
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

pub fn effective_output_dir(settings: &Settings) -> PathBuf {
    if systemd_service_installed() {
        if let Some(dir) = user_or_service_env_value("OUTPUT_DIR") {
            return PathBuf::from(dir);
        }
    }
    settings.output_dir.clone()
}

pub fn load_settings() -> Settings {
    let path = config_path();
    let legacy_path = config_home().join("airdrop-linux/config.json");
    let mut settings: Settings = fs::read(&path)
        .or_else(|_| fs::read(&legacy_path))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    // Always sync identity/folder fields with the live receiver env files so
    // the UI reflects what iOS actually sees.
    if let Some(name) = user_or_service_env_value("RECEIVER_NAME") {
        settings.receiver_name = name;
    }
    if let Some(model) = user_or_service_env_value("RECEIVER_MODEL") {
        if is_valid_model(&model) {
            settings.receiver_model = model;
        }
    }
    if let Some(dir) = user_or_service_env_value("OUTPUT_DIR") {
        settings.output_dir = PathBuf::from(dir);
    }
    if let Some(confirm) = user_or_service_env_value("CONFIRM_INCOMING") {
        settings.confirm_incoming = parse_env_bool(Some(&confirm));
    }
    settings.start_at_login = autostart_enabled();
    settings
}

pub fn autostart_enabled() -> bool {
    for rel in [
        "autostart/airdropd-tray.desktop",
        "autostart/airdrop-linux.desktop",
    ] {
        let path = config_home().join(rel);
        if let Ok(contents) = fs::read_to_string(path) {
            let disabled = contents.lines().any(|l| {
                let l = l.trim();
                l.eq_ignore_ascii_case("Hidden=true")
                    || l.eq_ignore_ascii_case("X-GNOME-Autostart-enabled=false")
            });
            if !disabled {
                return true;
            }
        }
    }
    false
}

pub fn save_settings(settings: &Settings) -> Result<()> {
    settings.validate()?;
    let path = config_path();
    let parent = path.parent().context("config path has no parent")?;
    fs::create_dir_all(parent).context("create settings folder")?;
    let temporary = path.with_extension("json.tmp");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .context("create temporary settings file")?;
    serde_json::to_writer_pretty(&mut file, settings).context("encode settings")?;
    file.write_all(b"\n").context("finish settings file")?;
    file.sync_all().context("flush settings file")?;
    fs::rename(&temporary, &path).context("replace settings file")?;

    // Also write the user override env file read by airdropd.service
    // so name, iOS device model, confirmation mode, and download folder apply without sudo.
    write_user_receiver_env(settings)?;
    set_autostart(settings.start_at_login)?;
    Ok(())
}

fn write_user_receiver_env(settings: &Settings) -> Result<()> {
    let path = user_receiver_env_path();
    let parent = path.parent().context("user env path has no parent")?;
    fs::create_dir_all(parent).context("create user env folder")?;
    let temp = path.with_extension("env.tmp");
    let clean_name = settings.receiver_name.trim().replace(['\n', '\r'], " ");
    let clean_dir = settings.output_dir.display().to_string().replace(['\n', '\r'], "");
    let confirm = if settings.confirm_incoming { "1" } else { "0" };
    let body = format!(
        "# airdropd user preferences (applied by airdropd.service)\n\
         RECEIVER_NAME={clean_name}\n\
         RECEIVER_MODEL={}\n\
         OUTPUT_DIR={clean_dir}\n\
         CONFIRM_INCOMING={confirm}\n",
        settings.receiver_model
    );
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .open(&temp)
        .context("create temporary receiver.env")?;
    file.write_all(body.as_bytes()).context("write receiver.env")?;
    file.sync_all().context("flush receiver.env")?;
    fs::rename(&temp, &path).context("replace receiver.env")?;
    Ok(())
}

pub fn start_receiver(settings: &Settings) -> Result<()> {
    if std::env::var_os("AIRDROP_TRAY_DRY_RUN").is_some() {
        return Ok(());
    }
    if let Some(unit) = active_systemd_service() {
        let status = Command::new("systemctl")
            .args(["start", unit])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| format!("start {unit}"))?;
        if !status.success() {
            bail!("systemctl start {unit} failed");
        }
        return Ok(());
    }

    settings.validate()?;
    if ReceiverStatus::detect().receiving {
        return Ok(());
    }
    fs::create_dir_all(&settings.output_dir).context("create received files folder")?;
    fs::set_permissions(&settings.output_dir, fs::Permissions::from_mode(0o700))
        .context("protect received files folder")?;

    let script = launcher_path();
    if !script.is_file() {
        bail!(
            "{}",
            tr(
                "airdropd.service not installed (run: sudo ./tools/install.sh $USER)",
                "airdropd.service non installé (lancez : sudo ./tools/install.sh $USER)"
            )
        );
    }
    let log_path = state_dir().join("receiver.log");
    fs::create_dir_all(log_path.parent().context("log path has no parent")?)
        .context("create state folder")?;
    fs::set_permissions(
        log_path.parent().context("log path has no parent")?,
        fs::Permissions::from_mode(0o700),
    )
    .context("protect state folder")?;
    let stdout = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&log_path)
        .context("create receiver log")?;
    let stderr = stdout.try_clone().context("clone receiver log")?;
    let pending_path = state_dir().join("receiver.launching");
    fs::write(&pending_path, b"starting").context("mark receiver launch pending")?;
    let mut command = Command::new("pkexec");
    command
        .arg(script)
        .args(settings.launcher_args())
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = fs::remove_file(&pending_path);
            return Err(error).context("start receiver through Polkit");
        }
    };
    fs::write(&pending_path, child.id().to_string()).context("record receiver launch PID")?;
    std::thread::spawn(move || {
        let _ = child.wait();
        let _ = fs::remove_file(pending_path);
    });
    Ok(())
}

pub fn stop_receiver() -> Result<usize> {
    if std::env::var_os("AIRDROP_TRAY_DRY_RUN").is_some() {
        return Ok(1);
    }
    if let Some(unit) = active_systemd_service() {
        let status = Command::new("systemctl")
            .args(["stop", unit])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| format!("stop {unit}"))?;
        if !status.success() {
            bail!("systemctl stop {unit} failed");
        }
        return Ok(1);
    }

    let mut stopped = 0;
    for process in receiver_processes()? {
        // SAFETY: the PID belongs to the current user and was read from procfs.
        let result = unsafe { libc::kill(process, libc::SIGTERM) };
        if result == 0 {
            stopped += 1;
        }
    }
    Ok(stopped)
}

pub fn restart_receiver() -> Result<()> {
    if std::env::var_os("AIRDROP_TRAY_DRY_RUN").is_some() {
        return Ok(());
    }
    let Some(unit) = active_systemd_service() else {
        bail!("{SYSTEMD_SERVICE} is not installed");
    };
    let status = Command::new("systemctl")
        .args(["restart", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("restart {unit}"))?;
    if !status.success() {
        bail!("systemctl restart {unit} failed");
    }
    Ok(())
}

/// Apply a receiving mode (`Off`, `Everyone`, `AskFirst`) immediately:
/// persists `CONFIRM_INCOMING` and starts, stops, or restarts the daemon as needed.
pub fn apply_receive_mode(mode: ReceiveMode, settings: &mut Settings) -> Result<()> {
    match mode {
        ReceiveMode::Off => {
            let _ = stop_receiver()?;
            Ok(())
        }
        ReceiveMode::Everyone | ReceiveMode::AskFirst => {
            let want_confirm = mode == ReceiveMode::AskFirst;
            let confirm_changed = settings.confirm_incoming != want_confirm;
            settings.confirm_incoming = want_confirm;
            save_settings(settings)?;
            let status = ReceiverStatus::detect();
            if status.receiving || status.service_active {
                if confirm_changed && systemd_service_installed() {
                    restart_receiver()?;
                }
            } else {
                start_receiver(settings)?;
            }
            Ok(())
        }
    }
}

/// Returns `true` when the installed freedesktop `-symbolic` status icon exists
/// on disk so `ksni` can advertise `IconName` (auto-tinted for light and dark
/// panels across KDE, GNOME, Waybar, XFCE, and GlyphaeOS). Falls back cleanly
/// to `IconPixmap` when running uninstalled from `target/release`.
pub fn symbolic_icon_installed(name: &str) -> bool {
    let rel = format!("icons/hicolor/scalable/status/{name}.svg");
    let mut roots = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        roots.push(PathBuf::from(xdg));
    }
    roots.push(home_dir().join(".local/share"));
    roots.push(PathBuf::from("/usr/local/share"));
    roots.push(PathBuf::from("/usr/share"));
    roots.into_iter().any(|root| root.join(&rel).is_file())
}

/// Format a path compactly with a leading `~` when inside the user's home folder.
pub fn display_path_tilde(path: &Path) -> String {
    let home = home_dir();
    if let Ok(rest) = path.strip_prefix(&home) {
        if rest.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", rest.display())
        }
    } else {
        path.display().to_string()
    }
}

/// Return true while the privileged launcher is still waiting for Polkit or
/// configuring the radio. This lets the tray distinguish authorization from a
/// receiver that is genuinely online.
pub fn launcher_authorization_pending() -> bool {
    let marker = state_dir().join("receiver.launching");
    let Ok(contents) = fs::read_to_string(&marker) else {
        return false;
    };
    let Ok(pid) = contents.trim().parse::<u32>() else {
        return true;
    };
    if Path::new("/proc").join(pid.to_string()).exists() {
        true
    } else {
        let _ = fs::remove_file(marker);
        false
    }
}

pub fn open_received_files(settings: &Settings) -> Result<()> {
    let dir = effective_output_dir(settings);
    fs::create_dir_all(&dir).context("create received files folder")?;
    Command::new("xdg-open")
        .arg(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("open received files folder")?;
    Ok(())
}

/// Render an Apple-style AirDrop monochrome glyph in ARGB32 big-endian
/// (`[A, R, G, B]`), 4×4 supersampled for crisp HiDPI rendering in Linux
/// StatusNotifierItem status bars (KDE Plasma, GNOME AppIndicator, Waybar, etc.).
///
/// Geometry: three concentric circular arcs spanning ~276° (open in a wedge
/// straight down, matching Apple's AirDrop symbol) with semicircular rounded
/// endcaps and a centered origin dot. When `enabled` is false, the arcs are
/// dimmed and crossed by a clean diagonal slash with an etched cutout.
pub fn tray_icon(enabled: bool, size: i32) -> ksni::Icon {
    let side = size.max(16) as usize;
    let s = side as f32;
    let cx = s * 0.5;
    let cy = s * 0.54;
    let dot_r = s * 0.082;
    let radii = [s * 0.195, s * 0.315, s * 0.435];
    let half_stroke = (s * 0.036).max(0.85);
    // Open wedge at the bottom (+y axis): ±42° from straight down → 276° arcs.
    let wedge_half = 42.0_f32.to_radians();
    let cap_sin = wedge_half.sin();
    let cap_cos = wedge_half.cos();

    // Diagonal slash coordinates for disabled state (top-left -> bottom-right).
    let slash_a = (s * 0.15, s * 0.15);
    let slash_b = (s * 0.85, s * 0.85);
    let slash_half = (s * 0.038).max(0.85);
    let cut_offset = (s * 0.068).max(1.4);

    let mut data = Vec::with_capacity(side * side * 4);
    const SUB: usize = 4;
    let inv_sub = 1.0 / (SUB * SUB) as f32;

    for y in 0..side {
        for x in 0..side {
            let mut accum = 0.0_f32;
            for sy in 0..SUB {
                let py = y as f32 + (sy as f32 + 0.5) / SUB as f32;
                for sx in 0..SUB {
                    let px = x as f32 + (sx as f32 + 0.5) / SUB as f32;
                    let dx = px - cx;
                    let dy = py - cy;
                    let dist = dx.hypot(dy);

                    // Signed distance to the AirDrop symbol (negative = inside).
                    let mut d_symbol = dist - dot_r;
                    // Angle measured from straight down (+y), in [0, pi].
                    let angle_from_down = dx.abs().atan2(dy);
                    for &r in &radii {
                        let d_ring = if angle_from_down >= wedge_half {
                            (dist - r).abs() - half_stroke
                        } else {
                            // Distance to the closer rounded endcap on the bottom wedge.
                            let cap_x = r * cap_sin;
                            let cap_y = r * cap_cos;
                            (dx.abs() - cap_x).hypot(dy - cap_y) - half_stroke
                        };
                        d_symbol = d_symbol.min(d_ring);
                    }

                    let sample_alpha = if enabled {
                        if d_symbol <= 0.0 { 1.0 } else { 0.0 }
                    } else {
                        let d_slash = point_segment_dist(px, py, slash_a, slash_b) - slash_half;
                        // Subtle etched gap just above-right of the slash so it reads
                        // cleanly over the concentric rings (SF Symbol slash style).
                        let d_cut = point_segment_dist(
                            px - cut_offset * 0.707,
                            py + cut_offset * 0.707,
                            slash_a,
                            slash_b,
                        ) - slash_half * 1.15;
                        if d_slash <= 0.0 {
                            0.92
                        } else if d_cut <= 0.0 {
                            0.0
                        } else if d_symbol <= 0.0 {
                            0.42
                        } else {
                            0.0
                        }
                    };
                    accum += sample_alpha;
                }
            }

            let alpha = (accum * inv_sub * 255.0).round().clamp(0.0, 255.0) as u8;
            // StatusNotifierItem IconPixmap is ARGB32 big-endian: [A, R, G, B].
            // Pure white RGB with smooth alpha works cleanly with monochrome
            // template tinting as well as dark status panels.
            if alpha == 0 {
                data.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                data.extend_from_slice(&[alpha, 255, 255, 255]);
            }
        }
    }

    ksni::Icon {
        width: side as i32,
        height: side as i32,
        data,
    }
}

fn point_segment_dist(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let vx = b.0 - a.0;
    let vy = b.1 - a.1;
    let wx = px - a.0;
    let wy = py - a.1;
    let len_sq = vx * vx + vy * vy;
    let t = if len_sq > 0.0 {
        ((wx * vx + wy * vy) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let proj_x = a.0 + t * vx;
    let proj_y = a.1 + t * vy;
    (px - proj_x).hypot(py - proj_y)
}

pub fn config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("AIRDROP_TRAY_CONFIG") {
        return PathBuf::from(path);
    }
    config_home().join("airdropd/config.json")
}

pub fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local/state"))
        .join("airdropd")
}

/// Process-lifetime kernel `flock` guard ensuring at most one tray icon runs
/// per user session. Released automatically by the kernel on exit or crash.
pub struct InstanceLock {
    _file: fs::File,
}

pub fn tray_lock_path() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(runtime);
        if dir.is_dir() {
            return dir.join("airdropd-tray.lock");
        }
    }
    state_dir().join("tray.lock")
}

pub fn try_acquire_tray_lock() -> Result<Option<InstanceLock>> {
    try_acquire_lock_at(&tray_lock_path())
}

pub fn try_acquire_lock_at(path: &Path) -> Result<Option<InstanceLock>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("create lock folder")?;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("open instance lock {}", path.display()))?;
    // SAFETY: `file.as_raw_fd()` is a valid open descriptor owned by `file`.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(InstanceLock { _file: file }));
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock
        || err.raw_os_error() == Some(libc::EWOULDBLOCK)
        || err.raw_os_error() == Some(libc::EAGAIN)
    {
        return Ok(None);
    }
    Err(err).with_context(|| format!("acquire instance lock {}", path.display()))
}

pub fn launcher_path() -> PathBuf {
    std::env::var_os("AIRDROP_LAUNCHER")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/libexec/airdropd/airdropd"))
}

fn fetch_local_status<T: for<'de> Deserialize<'de>>(port: u16) -> Option<T> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = Duration::from_millis(80);
    let mut stream = TcpStream::connect_timeout(&address, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    stream
        .write_all(b"GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut buf = Vec::with_capacity(1024);
    let _ = stream.read_to_end(&mut buf);
    let sep = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    serde_json::from_slice(&buf[sep + 4..]).ok()
}

fn receiver_processes() -> Result<Vec<libc::pid_t>> {
    let expected_uid = unsafe { libc::geteuid() };
    let mut result = Vec::new();
    for entry in fs::read_dir("/proc").context("read procfs")?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let process_dir = entry.path();
        let Ok(status) = fs::read_to_string(process_dir.join("status")) else {
            continue;
        };
        if process_uid(&status) != Some(expected_uid) {
            continue;
        }
        let Ok(cmdline) = fs::read(process_dir.join("cmdline")) else {
            continue;
        };
        let args: Vec<&OsStr> = cmdline
            .split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(OsStr::from_bytes)
            .collect();
        if is_receiver_command(&args) {
            result.push(pid);
        }
    }
    Ok(result)
}

fn is_receiver_command(args: &[&OsStr]) -> bool {
    let binary_is_luftlift = args.first().is_some_and(|arg| {
        Path::new(arg)
            .file_name()
            .is_some_and(|name| name == "luftlift")
    });
    binary_is_luftlift && args.iter().any(|arg| *arg == "receive")
}

fn process_uid(status: &str) -> Option<libc::uid_t> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn parse_flags(flags: &str) -> Result<u64> {
    let value = flags.trim();
    if let Some(hex) = value.strip_prefix("0x") {
        u64::from_str_radix(hex, 16)
            .context("Compatibility flags must be decimal or 0x hexadecimal")
    } else {
        value
            .parse()
            .context("Compatibility flags must be decimal or 0x hexadecimal")
    }
}

pub fn set_autostart(enabled: bool) -> Result<()> {
    let path = config_home().join("autostart/airdropd-tray.desktop");
    let legacy = config_home().join("autostart/airdrop-linux.desktop");
    if legacy.exists() {
        let _ = fs::remove_file(&legacy);
    }
    if !enabled {
        if path.exists() {
            fs::remove_file(path).context("remove login startup entry")?;
        }
        return Ok(());
    }
    fs::create_dir_all(path.parent().context("autostart path has no parent")?)
        .context("create autostart folder")?;
    let executable = std::env::current_exe().context("locate tray executable")?;
    let escaped = executable
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName={APP_NAME}\nExec=env AIRDROP_TRAY_HIDDEN=1 \"{escaped}\" --tray\nIcon={APP_ICON}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    );
    fs::write(path, desktop).context("write login startup entry")?;
    Ok(())
}

fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn hostname() -> String {
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Linux".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_settings_are_valid() {
        Settings::default().validate().unwrap();
    }

    #[test]
    fn settings_reject_invalid_channel_flags_and_relative_output() {
        let settings = Settings {
            channel: 11,
            ..Settings::default()
        };
        assert!(settings.validate().is_err());
        let settings = Settings {
            flags: "wat".into(),
            ..Settings::default()
        };
        assert!(settings.validate().is_err());
        let settings = Settings {
            flags: "0x88".into(),
            output_dir: "relative".into(),
            ..Settings::default()
        };
        assert!(settings.validate().is_err());
    }

    #[test]
    fn launcher_args_preserve_configured_values() {
        let settings = Settings {
            receiver_name: "Studio".into(),
            wifi_interface: "wlan9".into(),
            connection_profile: "Office Wi-Fi".into(),
            channel: 44,
            flags: "0x88".into(),
            output_dir: "/tmp/AirDrop Files".into(),
            ..Settings::default()
        };
        assert_eq!(
            settings.launcher_args(),
            [
                "wlan9",
                "Office Wi-Fi",
                "Studio",
                "44",
                "0x88",
                "/tmp/AirDrop Files"
            ]
        );
    }

    #[test]
    fn detects_only_luftlift_receive_processes() {
        let receive = [OsStr::new("/opt/airdrop/luftlift"), OsStr::new("receive")];
        let find = [OsStr::new("/opt/airdrop/luftlift"), OsStr::new("find")];
        let lookalike = [
            OsStr::new("/opt/airdrop/not-luftlift"),
            OsStr::new("receive"),
        ];
        assert!(is_receiver_command(&receive));
        assert!(!is_receiver_command(&find));
        assert!(!is_receiver_command(&lookalike));
    }

    #[test]
    fn parses_procfs_uid() {
        let status = "Name:\tluftlift\nUid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(process_uid(status), Some(1000));
    }

    #[test]
    fn tray_icon_is_argb_big_endian_and_stateful() {
        let active = tray_icon(true, 36);
        let inactive = tray_icon(false, 36);
        assert_eq!(active.data.len(), 36 * 36 * 4);
        assert_ne!(active.data, inactive.data);
        // ARGB32 big-endian: every non-transparent pixel must have R=G=B=255
        // and A > 0 (first byte is alpha, not red).
        let opaque_pixels = active
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] == 255 && px[1] == 255 && px[2] == 255 && px[3] == 255)
            .count();
        assert!(opaque_pixels > 100, "expected crisp white ARGB32 glyph");
        // Bottom wedge directly beneath center must remain open (transparent)
        // like Apple's AirDrop symbol.
        let bottom_center_idx = (33 * 36 + 18) * 4;
        assert_eq!(active.data[bottom_center_idx], 0);
    }

    #[test]
    fn parses_receiver_env_and_formats_menu_header() {
        let env = "# comment\nRECEIVER_NAME=workstation\nOUTPUT_DIR=\"/home/alice/Downloads\"\nCONFIRM_INCOMING=1\n";
        assert_eq!(
            parse_env_value(env, "OUTPUT_DIR").as_deref(),
            Some("/home/alice/Downloads")
        );
        assert!(parse_env_bool(
            parse_env_value(env, "CONFIRM_INCOMING").as_deref()
        ));
        assert!(is_french_lang("fr_FR.UTF-8"));
        assert!(!is_french_lang("en_US.UTF-8"));

        let status = ReceiverStatus {
            link_up: true,
            receiving: true,
            channel: Some(149),
            receiver_name: Some("workstation".into()),
            upload_count: 2,
            last_peer: Some("iPhone".into()),
            service_installed: true,
            service_active: true,
        };
        assert_eq!(
            status.menu_header_for_locale(false),
            "AirDrop · On\n5 GHz (channel 149) · workstation"
        );
        assert_eq!(
            status.menu_header_for_locale(true),
            "AirDrop · Actif\n5 GHz (canal 149) · workstation"
        );
        assert_eq!(status.band_pill(), "5 GHz · 149");
        assert_eq!(
            ReceiveMode::from_state(&status, false),
            ReceiveMode::Everyone
        );
        assert_eq!(
            ReceiveMode::from_state(&status, true),
            ReceiveMode::AskFirst
        );
        assert_eq!(
            ReceiveMode::from_state(&ReceiverStatus::default(), true),
            ReceiveMode::Off
        );
        assert_eq!(ReceiveMode::from_radio_index(1), ReceiveMode::Everyone);
        assert_eq!(ReceiveMode::from_radio_index(2), ReceiveMode::AskFirst);
        assert_eq!(ReceiveMode::from_radio_index(0), ReceiveMode::Off);
    }

    #[test]
    fn instance_lock_prevents_second_tray_and_releases_on_drop() {
        let lock_path = std::env::temp_dir().join(format!(
            "airdropd-tray-lock-test-{}.lock",
            std::process::id()
        ));
        let _ = fs::remove_file(&lock_path);
        let first = try_acquire_lock_at(&lock_path).unwrap();
        assert!(first.is_some(), "first lock acquisition must succeed");
        let second = try_acquire_lock_at(&lock_path).unwrap();
        assert!(second.is_none(), "second lock acquisition must be rejected");
        drop(first);
        let third = try_acquire_lock_at(&lock_path).unwrap();
        assert!(third.is_some(), "lock must be acquirable again after drop");
        drop(third);
        let _ = fs::remove_file(&lock_path);
    }
}
