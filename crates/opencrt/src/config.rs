//! Per-user configuration: locations, saved sessions and global options.

use crate::tr;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// A configuration folder given on the command line (`/F folder`).
static DIR_OVERRIDE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Take `/F folder` out of the command line: OpenCRT then keeps all its
/// settings there (a portable setup, e.g. on a USB stick). Without `/F`, the
/// local copy of the settings repository is used if one is set up, else the
/// folder chosen in Global Options. Call once, first.
pub fn use_dir_from_args(args: Vec<String>) -> Vec<String> {
    let (folder, rest) = split_dir_arg(args);
    FROM_ARGS.store(folder.is_some(), std::sync::atomic::Ordering::Relaxed);
    let synced = crate::gitsync::local_copy();
    let chosen = Some(chosen_dir()).filter(|d| !d.is_empty()).map(PathBuf::from);
    if folder.is_none() && synced.is_some() {
        SYNCED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(folder) = folder.or(synced).or(chosen) {
        // Fixed now: a relative path must not follow later working-directory changes.
        let folder = std::path::absolute(&folder).unwrap_or(folder);
        // Created up front: not every writer (known_hosts) makes its folder.
        let _ = std::fs::create_dir_all(&folder);
        let _ = DIR_OVERRIDE.set(folder);
    }
    rest
}

fn split_dir_arg(args: Vec<String>) -> (Option<PathBuf>, Vec<String>) {
    let mut folder = None;
    let mut rest = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match args.as_slice().first() {
            Some(_) if arg.eq_ignore_ascii_case("/F") => folder = args.next().map(PathBuf::from),
            _ => rest.push(arg),
        }
    }
    (folder, rest)
}

/// Whether the command line named the configuration folder (`/F folder`).
static FROM_ARGS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The configuration folder when `/F` named it: another start of OpenCRT
/// needs the same `/F` to reach this one.
pub fn dir_from_args() -> Option<PathBuf> {
    FROM_ARGS.load(std::sync::atomic::Ordering::Relaxed).then(dir).flatten()
}

/// Whether this run keeps its settings in the settings repository.
static SYNCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn synced() -> bool {
    SYNCED.load(std::sync::atomic::Ordering::Relaxed)
}

/// The OpenCRT configuration directory: the `/F` folder, else the settings
/// repository's local copy, else the one chosen in Global Options, else the
/// per-user default.
pub fn dir() -> Option<PathBuf> {
    DIR_OVERRIDE.get().cloned().or_else(default_dir)
}

/// The configuration folder chosen in Global Options, or "" for the default.
/// The choice is kept in the default folder, so each system has its own.
pub fn chosen_dir() -> String {
    let file = default_dir().map(|d| d.join(CHOSEN_DIR_FILE));
    file.and_then(|f| std::fs::read_to_string(f).ok()).map(|t| t.trim().to_string()).unwrap_or_default()
}

const CHOSEN_DIR_FILE: &str = "config-folder.txt";

/// Use `folder` (blank: the default) from the next start. When it holds no
/// settings yet, the current folder's files are copied there first (nothing is
/// overwritten). Returns whether they were copied.
pub fn choose_dir(folder: &str) -> anyhow::Result<bool> {
    let default = default_dir().context("no default configuration folder")?;
    let target = if folder.is_empty() { default.clone() } else { PathBuf::from(folder) };
    let copied = match dir() {
        Some(current) if current != target => copy_settings(&current, &target)?,
        _ => false,
    };
    std::fs::create_dir_all(&default)?;
    let file = default.join(CHOSEN_DIR_FILE);
    if folder.is_empty() {
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e)?,
            _ => {}
        }
    } else {
        std::fs::write(&file, folder)?;
    }
    Ok(copied)
}

/// Copy the files in `from` into `to` unless `to` already has settings.
pub(crate) fn copy_settings(from: &Path, to: &Path) -> anyhow::Result<bool> {
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    if to.join("options.toml").exists() || to.join("sessions.toml").exists() {
        return Ok(false);
    }
    for entry in std::fs::read_dir(from)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default();
        if path.is_file() && name != CHOSEN_DIR_FILE && !to.join(name).exists() {
            std::fs::copy(&path, to.join(name)).with_context(|| format!("copying {}", path.display()))?;
        }
    }
    copy_folder(&from.join(SCRIPTS_DIR), &to.join(SCRIPTS_DIR), false)?;
    Ok(true)
}

/// Copy the folder `from` (if there is one) into `to`; files `to` already
/// has are kept unless `replace`.
pub(crate) fn copy_folder(from: &Path, to: &Path, replace: bool) -> anyhow::Result<()> {
    let Ok(entries) = std::fs::read_dir(from) else { return Ok(()) };
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in entries {
        let path = entry?.path();
        let target = to.join(path.file_name().unwrap_or_default());
        if path.is_dir() {
            copy_folder(&path, &target, replace)?;
        } else if replace || !target.exists() {
            std::fs::copy(&path, &target).with_context(|| format!("copying {}", path.display()))?;
        }
    }
    Ok(())
}

/// The scripts kept with the settings (and shared by Settings Sync).
pub const SCRIPTS_DIR: &str = "scripts";

pub fn scripts_dir() -> Option<PathBuf> {
    dir().map(|d| d.join(SCRIPTS_DIR))
}

/// A session's logon script setting as a file: a relative one is in the
/// scripts folder, so it is found on every computer sharing the settings.
pub fn script_path(setting: &str) -> PathBuf {
    let path = PathBuf::from(expand_env(setting));
    match scripts_dir() {
        Some(dir) if path.is_relative() => dir.join(path),
        _ => path,
    }
}

/// `path` relative to `folder`, with `/` between names, when it is inside it.
pub fn in_folder(path: &Path, folder: &Path) -> Option<String> {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let path = real(path);
    let inner = path.strip_prefix(real(folder)).ok()?;
    Some(inner.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"))
}

/// The portable version: a `portable.txt` beside the program keeps all its
/// settings in the `settings` folder next to it, instead of the user's profile.
pub fn portable_dir() -> Option<PathBuf> {
    static PORTABLE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    PORTABLE
        .get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            let dir = exe.parent()?;
            dir.join(PORTABLE_FILE).is_file().then(|| dir.join("settings"))
        })
        .clone()
}

pub const PORTABLE_FILE: &str = "portable.txt";

/// The per-user configuration folder following each platform's convention
/// (in the portable version, its own `settings` folder).
pub(crate) fn default_dir() -> Option<PathBuf> {
    if let Some(portable) = portable_dir() {
        return Some(portable);
    }
    #[cfg(windows)]
    return std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("OpenCRT"));

    #[cfg(target_os = "macos")]
    return std::env::home_dir().map(|h| h.join("Library/Application Support/OpenCRT"));

    #[cfg(all(unix, not(target_os = "macos")))]
    return std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|h| h.join(".config")))
        .map(|d| d.join("opencrt"));
}

/// OpenCRT's own host-key store, in OpenSSH `known_hosts` format.
pub fn known_hosts() -> Option<PathBuf> {
    dir().map(|d| d.join("known_hosts"))
}

/// Record a crash or fatal error in `<config dir>/crash.log` (the GUI has no
/// console to print it on). Failures to write are ignored: there is no one left
/// to tell.
pub fn log_crash(text: &str) {
    if let Some(dir) = dir() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = append_crash(&dir.join("crash.log"), text);
    }
}

fn append_crash(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "--- OpenCRT {} at unix time {secs}\n{text}\n", env!("CARGO_PKG_VERSION"))
}

/// Where downloads go: the folder set in Global Options (`custom`), else the
/// user's Downloads folder, else home.
pub fn download_dir(custom: &str) -> PathBuf {
    if !custom.is_empty() {
        return PathBuf::from(expand_env(custom));
    }
    let home = std::env::home_dir().unwrap_or_default();
    let downloads = home.join("Downloads");
    if downloads.is_dir() { downloads } else { home }
}

/// How a session connects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Ssh2,
    Telnet,
    Raw,
    Serial,
    Local,
    /// Remote Desktop, through the opencrt-rdp helper.
    Rdp,
    Rlogin,
    /// VNC (RFB) remote desktops.
    Vnc,
}

impl Protocol {
    /// In the order shown in protocol pickers (the UI relies on these indexes).
    pub const ALL: [Protocol; 8] =
        [Protocol::Ssh2, Protocol::Telnet, Protocol::Raw, Protocol::Serial, Protocol::Local, Protocol::Rdp, Protocol::Rlogin, Protocol::Vnc];

    pub fn default_port(self) -> u16 {
        match self {
            Protocol::Ssh2 => 22,
            Protocol::Telnet | Protocol::Raw => 23,
            Protocol::Rdp => 3389,
            Protocol::Rlogin => 513,
            Protocol::Vnc => 5900,
            Protocol::Serial | Protocol::Local => 0,
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }
}

/// Serial line settings beyond the speed.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SerialLine {
    /// 5 to 8.
    pub data_bits: u8,
    pub parity: Parity,
    /// 1 or 2.
    pub stop_bits: u8,
    pub flow: FlowControl,
}

impl Default for SerialLine {
    fn default() -> Self {
        Self { data_bits: 8, parity: Parity::None, stop_bits: 1, flow: FlowControl::None }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Parity {
    #[default]
    None,
    Odd,
    Even,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FlowControl {
    #[default]
    None,
    /// XON/XOFF.
    Software,
    /// RTS/CTS.
    Hardware,
}

/// What a Raw session does with its host and port.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RawMode {
    /// Connect to the host over TCP.
    #[default]
    Client,
    /// Listen on the port (the host is the address to listen on; empty for
    /// every interface) and serve the first TCP client.
    Server,
    /// Show the datagrams that arrive on the port, and send what is typed to
    /// the host's port; with no host, to whoever sent the last datagram.
    Udp,
}

impl RawMode {
    /// In the order of the Mode list.
    pub const ALL: [RawMode; 3] = [RawMode::Client, RawMode::Server, RawMode::Udp];
}

/// A saved session. Passwords are never stored; they are asked for on connect.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub name: String,
    /// `/`-separated folder path; empty for the top level.
    pub folder: String,
    pub protocol: Protocol,
    /// Serial sessions: port name (e.g. `COM3`, `/dev/ttyUSB0`) and speed.
    pub serial_port: String,
    pub baud: u32,
    pub serial: SerialLine,
    /// Serial: a phone number to dial through a modem (empty for a direct
    /// line), and the modem's init command (empty for ATZ).
    pub dial_number: String,
    pub modem_init: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Private key file; empty for none.
    pub key_path: String,
    /// Colour scheme name; empty to use the global default.
    pub scheme: String,
    /// Log file path (`%S` = session name, `%H` = host); empty for no logging.
    pub log_file: String,
    /// SSH2 port forwards.
    #[serde(deserialize_with = "crate::forward::deserialize_list")]
    pub forwards: Vec<crate::forward::Forward>,
    /// Script run on every connect (see `script.rs`); empty for none.
    pub logon_script: String,
    /// The logon script written inline, used when `logon_script` is empty.
    pub logon_actions: String,
    /// SSH2: `[user@]host[:port]` to connect through; empty to connect directly.
    pub jump_host: String,
    /// SSH2: run this instead of the login shell; empty for the shell.
    pub remote_command: String,
    /// Free text about the session; its first line shows in the Session Manager.
    pub notes: String,
    /// A local command run (and waited for) before each connect, e.g. port
    /// knocking; empty for none.
    pub pre_connect: String,
    /// SSH2: saved credential (Tools > Credentials Manager) to log in with; empty for none.
    pub credential: String,
    /// SSH2: OpenSSH certificate for the key file; empty to use `<key>-cert.pub` if present.
    pub cert_path: String,
    /// Backspace sends ^H (0x08) instead of DEL (0x7f), for devices that want it.
    pub backspace_ctrl_h: bool,
    /// The terminal emulated: default terminal type and key codes.
    pub emulation: crate::input::Emulation,
    /// Key map lines for this session (as Global Options > Keyboard's),
    /// tried before the global ones.
    pub key_map: Vec<String>,
    /// The named Button Bar shown with this session; empty for the default.
    pub button_bar: String,
    /// The named keyword set highlighted in this session; empty for the default set.
    pub keyword_set: String,
    /// A fixed terminal size (0 = follow the window); a fixed terminal is
    /// scaled to fit its pane.
    pub columns: u16,
    pub rows: u16,
    /// Let the host switch between 80 and 132 columns (DECCOLM).
    pub allow_deccolm: bool,
    /// RDP: a fixed desktop size (pixels); 0 x 0 follows the tab's size.
    pub rdp_width: u16,
    pub rdp_height: u16,
    /// RDP: a fixed desktop size is stretched to fill the tab instead of shown whole.
    pub rdp_scale: bool,
    /// RDP: 0 best appearance, 1 balanced (no wallpaper or animations), 2 fastest.
    pub rdp_speed: u8,
    /// RDP: play the remote computer's sound here.
    pub rdp_sound: bool,
    /// RDP: a local folder offered to the remote computer as a drive; empty for none.
    pub rdp_share: String,
    /// RDP: use the Graphics Pipeline (H.264) when the server offers it.
    pub rdp_h264: bool,
    /// RDP: connect to the console (administrative) session, like `mstsc /admin`.
    pub rdp_admin: bool,
    /// Terminal type (`TERM`) sent to SSH2 and Telnet hosts; empty for xterm-256color.
    pub terminal_type: String,
    /// The host speaks ISO-8859-1 (Latin-1) instead of UTF-8.
    pub latin1: bool,
    /// Character encoding label (see `codec::ENCODINGS`); empty for UTF-8,
    /// or ISO-8859-1 when only the older `latin1` is set.
    pub encoding: String,
    /// SSH2: also offer old algorithms (SHA-1 key exchange/MACs, CBC ciphers).
    pub legacy_algorithms: bool,
    /// SSH2: ask for zlib compression.
    pub compression: bool,
    /// Start each logged line with the local date and time.
    pub log_timestamps: bool,
    /// Also log the bytes as received, escape sequences included, to `<log file>.raw`.
    pub log_raw: bool,
    /// Text logged on connect, on disconnect and at the start of each line
    /// (log parameters such as %S and %H expanded); empty for none.
    pub log_connect_text: String,
    pub log_disconnect_text: String,
    pub log_line_text: String,
    /// SSH2: let the host use the local SSH agent.
    pub forward_agent: bool,
    /// SSH2: open as an SFTP tab (file commands) instead of a terminal.
    pub sftp: bool,
    /// Telnet: inside TLS (Telnet/TLS, e.g. port 992).
    pub tls: bool,
    /// Raw: TCP client, TCP server or UDP.
    pub raw_mode: RawMode,
    /// SSH2: forward X11 to the local X server ($DISPLAY, else localhost:0).
    pub forward_x11: bool,
    /// Anti-idle: text (Button Bar escapes) sent after this many seconds
    /// without input; 0 seconds or empty text for off.
    pub anti_idle: String,
    pub anti_idle_secs: u32,
    /// Anti-idle sends a protocol no-op (SSH keepalive, Telnet NOP) instead of text.
    pub anti_idle_protocol: bool,
    /// SSH2 / Telnet / Raw: `socks5://host[:port]` or `http://host[:port]`;
    /// empty to connect directly.
    pub proxy: String,
    /// Tab colour name (`red`, `green`, ...); empty for none.
    pub tab_color: String,
    /// The settings that depend on the computer (`machine_keys`) where a
    /// platform ("linux", "windows", "macos") differs from the shared value,
    /// which is kept under "any" while loaded.
    pub platform: std::collections::BTreeMap<String, toml::Table>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            name: String::new(),
            folder: String::new(),
            protocol: Protocol::Ssh2,
            serial_port: String::new(),
            dial_number: String::new(),
            modem_init: String::new(),
            baud: 9600,
            serial: SerialLine::default(),
            host: String::new(),
            port: 22,
            user: String::new(),
            key_path: String::new(),
            scheme: String::new(),
            log_file: String::new(),
            forwards: Vec::new(),
            logon_script: String::new(),
            logon_actions: String::new(),
            jump_host: String::new(),
            remote_command: String::new(),
            notes: String::new(),
            pre_connect: String::new(),
            backspace_ctrl_h: false,
            emulation: Default::default(),
            key_map: Vec::new(),
            button_bar: String::new(),
            keyword_set: String::new(),
            columns: 0,
            rows: 0,
            allow_deccolm: true,
            rdp_width: 0,
            rdp_height: 0,
            rdp_scale: false,
            rdp_speed: 1,
            rdp_sound: true,
            rdp_share: String::new(),
            rdp_h264: true,
            rdp_admin: false,
            terminal_type: String::new(),
            latin1: false,
            encoding: String::new(),
            legacy_algorithms: false,
            compression: false,
            log_timestamps: false,
            log_raw: false,
            log_connect_text: String::new(),
            log_disconnect_text: String::new(),
            log_line_text: String::new(),
            forward_agent: false,
            sftp: false,
            tls: false,
            raw_mode: RawMode::Client,
            forward_x11: false,
            anti_idle: String::new(),
            anti_idle_secs: 0,
            anti_idle_protocol: false,
            proxy: String::new(),
            tab_color: String::new(),
            credential: String::new(),
            cert_path: String::new(),
            platform: std::collections::BTreeMap::new(),
        }
    }
}

impl Session {
    /// The session's character encoding label ("" for UTF-8).
    pub fn encoding_label(&self) -> &str {
        if self.encoding.is_empty() && self.latin1 { "ISO-8859-1" } else { &self.encoding }
    }

    /// Unique key: folder path plus name.
    pub fn path(&self) -> String {
        if self.folder.is_empty() { self.name.clone() } else { format!("{}/{}", self.folder, self.name) }
    }
}

/// Everything in `sessions.toml`. Folders are listed so empty ones survive.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionStore {
    pub folders: Vec<String>,
    #[serde(rename = "session")]
    pub sessions: Vec<Session>,
    /// Settings new sessions start from (Options > Default Session); its name
    /// and folder are unused.
    pub default_session: Session,
}

/// Global options (`options.toml`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Terminal font: a name (see `render::available_fonts`) or the full path
    /// of a font file; empty for the first installed.
    pub font: String,
    /// Terminal font size in points, as SecureCRT gives it.
    pub font_points: f32,
    /// Lines of scrollback kept per session.
    pub scrollback: usize,
    /// Default colour scheme name.
    pub scheme: String,
    /// Words highlighted wherever they appear in a terminal.
    pub keywords: Vec<String>,
    /// Function-key mappings, one per line: `F5 = show version\r`.
    pub key_map: Vec<String>,
    pub show_toolbar: bool,
    pub show_statusbar: bool,
    pub session_manager_open: bool,
    /// Width of the Session Manager / Active Sessions / Command Manager dock.
    pub dock_width: f32,
    pub show_button_bar: bool,
    pub command_manager_open: bool,
    pub show_command_window: bool,
    /// Last window size in logical pixels (0 = default) and maximised state.
    pub window_width: f32,
    pub window_height: f32,
    pub window_maximized: bool,
    /// SSH keepalive after this many idle seconds; 0 = off.
    pub keepalive_secs: u64,
    /// Copy a mouse selection to the clipboard as soon as it is made.
    pub copy_on_select: bool,
    /// Characters that end a double-clicked word; empty for the built-in set.
    pub word_delimiters: String,
    /// Zmodem / Ymodem downloads go here; empty for the Downloads folder.
    pub download_folder: String,
    /// The Python program for `.py` scripts; empty for python3 on Linux, or
    /// the copy OpenCRT downloads on Windows and macOS.
    pub python: String,
    /// Run the built-in TFTP server (port 69) on the download folder.
    pub tftp_server: bool,
    /// Addresses and networks the TFTP server answers (empty for any).
    pub tftp_allow: String,
    /// Printing: the printer (empty for the default), font size in points and
    /// margins in millimetres (0 for the printer's own).
    pub print_printer: String,
    pub print_font_size: u32,
    pub print_margin_mm: u32,
    /// How files dropped on a session are sent: zmodem, xmodem, ymodem,
    /// kermit, ascii, binary or sftp; empty to ask each time.
    pub drop_protocol: String,
    /// Right-click pastes instead of opening the terminal menu.
    pub paste_on_right_click: bool,
    /// Middle-click pastes.
    pub paste_on_middle_click: bool,
    /// Programs on the host may copy text to the clipboard (OSC 52).
    pub host_clipboard: bool,
    /// Ask before pasting more than one line.
    pub confirm_multiline_paste: bool,
    /// Paste and Send ASCII File pacing: a pause after each character and
    /// each line, and text to wait for after each line (all off when 0/empty).
    pub send_char_delay_ms: u32,
    pub send_line_delay_ms: u32,
    pub send_wait_prompt: String,
    /// Search the Web (terminal menu): the address, `%s` standing for the selection.
    pub web_search: String,
    /// Reconnect sessions whose connection drops.
    pub auto_reconnect: bool,
    /// SSH2: offer the old algorithms to every host, not only sessions set to.
    pub legacy_algorithms: bool,
    /// File > Trace Options: SSH2 connections write their set-up into the tab.
    pub trace: bool,
    /// SSH2: save a host key seen for the first time without asking (as
    /// OpenSSH's StrictHostKeyChecking=accept-new); changed keys are still refused.
    pub accept_new_host_keys: bool,
    /// Keep typed passwords and key passphrases in memory until exit, so
    /// reconnects and new tabs to the same host do not ask again.
    pub remember_secrets: bool,
    /// At start-up, reopen the saved sessions that were open at exit.
    pub reopen_sessions: bool,
    /// Show the CPU, memory, disk and network of a Linux host over SSH in the status bar.
    pub server_load: bool,
    /// Saved sessions (paths) open when OpenCRT last exited.
    pub open_sessions: Vec<String>,
    /// The tab group of each of `open_sessions`.
    pub open_groups: Vec<usize>,
    /// Cursor shape, unless the host chooses one.
    pub cursor: Cursor,
    /// What the terminal bell does.
    pub bell: Bell,
    /// What double-clicking a session tab does.
    pub tab_double_click: TabDoubleClick,
    /// Quick Connect: open in a tab by default (unchecked opens a new window).
    pub quick_connect_in_tab: bool,
    /// Light or dark window chrome, or whatever the system uses.
    pub theme: UiTheme,
    /// Interface language (a folder under `lang/`): "" follows the system, "en" is English.
    pub language: String,
    /// Menus, tabs, dialogs and other window text, in logical pixels.
    pub ui_font_size: f32,
    /// Show the menu bar (when hidden, the terminal's right-click menu brings it back).
    pub show_menubar: bool,
    /// Show the connect bar in the toolbar.
    pub show_connect_bar: bool,
    /// Ask before closing a connected tab, or exiting with sessions connected.
    pub confirm_disconnect: bool,
    /// Ask before Connect All opens more than this many sessions; 0 = never ask.
    pub warn_connect_count: usize,
    /// Look for a new release at start-up (at most once a day).
    pub check_updates: bool,
    /// When that last succeeded, in seconds since 1970.
    pub last_update_check: u64,
    /// SSH2 key file for sessions without one; empty to use the SSH agent.
    pub global_key: String,
    /// Saved sessions (paths) opened most recently, newest first.
    pub recent_sessions: Vec<String>,
    /// How many recent sessions the File menu lists; 0 for none.
    pub recent_count: usize,
    /// Targets typed into the toolbar's connect bar, newest first.
    pub connect_history: Vec<String>,
    /// Session Manager folders the user collapsed (all others start expanded).
    pub collapsed_folders: Vec<String>,
    /// Button Bar buttons, left to right.
    #[serde(rename = "button")]
    pub buttons: Vec<BarButton>,
    /// Named Button Bars, kept even while they have no buttons.
    pub button_bars: Vec<String>,
    /// Command Manager commands, top to bottom.
    #[serde(rename = "command")]
    pub commands: Vec<BarButton>,
    /// Private key files loaded into the built-in agent (Tools > Agent Keys).
    pub agent_keys: Vec<String>,
    /// Load `agent_keys` when OpenCRT starts.
    pub agent_load_keys: bool,
    /// Saved sets of open sessions and their layout (File > Snapshots).
    #[serde(rename = "snapshot")]
    pub snapshots: Vec<Snapshot>,
    /// The user's colour schemes (Options > Colour Schemes).
    #[serde(rename = "colour_scheme")]
    pub user_schemes: Vec<SchemeDef>,
    /// Named firewalls (Options > Firewalls); passwords are in the keychain.
    #[serde(rename = "firewall")]
    pub firewalls: Vec<crate::proxy::Firewall>,
    /// Saved logins; their passwords are kept in the system keychain.
    #[serde(rename = "credential")]
    pub credentials: Vec<Credential>,
}

/// A snapshot: saved sessions to open together, each in its tab group, and
/// how the tabs share the window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub name: String,
    pub sessions: Vec<String>,
    pub groups: Vec<usize>,
    /// "tabs", "columns" or "rows".
    pub layout: String,
}

/// A colour scheme made by the user, colours as `#rrggbb`; `cursor` and
/// `selection` may be empty (cells then swap their colours).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchemeDef {
    pub name: String,
    pub foreground: String,
    pub background: String,
    pub cursor: String,
    pub selection: String,
    /// The 16 ANSI colours: black, red, green, yellow, blue, magenta, cyan,
    /// white, then their bright forms.
    pub ansi: Vec<String>,
}

impl SchemeDef {
    pub fn from_scheme(name: &str, s: &crate::terminal::Scheme) -> Self {
        use crate::terminal::to_hex;
        SchemeDef {
            name: name.to_string(),
            foreground: to_hex(s.fg),
            background: to_hex(s.bg),
            cursor: s.cursor.map(to_hex).unwrap_or_default(),
            selection: s.selection.map(to_hex).unwrap_or_default(),
            ansi: s.ansi.iter().map(|c| to_hex(*c)).collect(),
        }
    }

    /// The scheme, or None if a colour does not parse.
    pub fn to_scheme(&self) -> Option<crate::terminal::Scheme> {
        use crate::terminal::parse_hex;
        let optional = |t: &str| if t.trim().is_empty() { Some(None) } else { parse_hex(t).map(Some) };
        let ansi: Vec<_> = self.ansi.iter().map(|c| parse_hex(c)).collect::<Option<_>>()?;
        Some(crate::terminal::Scheme {
            name: Box::leak(self.name.trim().to_string().into_boxed_str()),
            fg: parse_hex(&self.foreground)?,
            bg: parse_hex(&self.background)?,
            ansi: ansi.try_into().ok()?,
            cursor: optional(&self.cursor)?,
            selection: optional(&self.selection)?,
        })
    }
}

/// A saved login from Tools > Credentials Manager. The password is never
/// written to a file: it lives in the system keychain under the name.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Credential {
    pub name: String,
    /// Empty to keep the session's own username.
    pub user: String,
}

fn keychain_entry(account: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new("OpenCRT", account).map_err(|e| format!("system keychain unavailable: {e}"))
}

fn keychain_get(account: &str) -> Result<Option<String>, String> {
    match keychain_entry(account)?.get_password() {
        Ok(password) => Ok(Some(password)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn keychain_delete(account: &str) -> Result<(), String> {
    match keychain_entry(account)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// With a master password set (Tools > Master Password), saved secrets live
/// in the settings folder's encrypted `secrets` file; otherwise in the keychain.
fn vault_dir() -> Option<PathBuf> {
    dir().filter(|d| crate::vault::exists(d))
}

// The portable version never uses the host computer's keychain: its saved
// secrets travel with it, under a master password, or are not saved.
const PORTABLE_NEEDS_MASTER: &str = "the portable version saves passwords only under a master password (Tools > Master Password)";

fn secret_get(account: &str) -> Result<Option<String>, String> {
    match vault_dir() {
        Some(dir) => crate::vault::get(&dir, account),
        None if portable_dir().is_some() => Ok(None),
        None => keychain_get(account),
    }
}

fn secret_set(account: &str, secret: &str) -> Result<(), String> {
    match vault_dir() {
        Some(dir) => crate::vault::set(&dir, account, Some(secret)),
        None if portable_dir().is_some() => Err(PORTABLE_NEEDS_MASTER.into()),
        None => keychain_entry(account)?.set_password(secret).map_err(|e| e.to_string()),
    }
}

fn secret_delete(account: &str) -> Result<(), String> {
    match vault_dir() {
        Some(dir) => crate::vault::set(&dir, account, None),
        None if portable_dir().is_some() => Ok(()),
        None => keychain_delete(account),
    }
}

/// The keychain names of the saved secrets OpenCRT knows of: credentials,
/// firewalls and key files (from these options and the sessions' keys).
pub fn secret_accounts(options: &Options, key_paths: &[String]) -> Vec<String> {
    let credentials = options.credentials.iter().map(|c| format!("credential:{}", c.name));
    let firewalls = options.firewalls.iter().map(|f| format!("firewall:{}", f.name));
    let global = expand_env(&options.global_key);
    let keys = key_paths.iter().chain([&global]).filter(|k| !k.is_empty()).map(|k| format!("keypass:{k}"));
    credentials.chain(firewalls).chain(keys).collect()
}

/// Set a master password: the keychain's saved secrets (`accounts`) move into
/// the encrypted file, which is kept unlocked for this run.
pub fn set_master_password(password: &str, accounts: &[String]) -> Result<(), String> {
    let dir = dir().ok_or("no settings folder")?;
    let mut moved = Vec::new();
    for account in accounts.iter().filter(|_| portable_dir().is_none()) {
        if let Some(secret) = keychain_get(account)? {
            moved.push((account.clone(), secret));
        }
    }
    crate::vault::create(&dir, password, &moved)?;
    for (account, _) in &moved {
        let _ = keychain_delete(account);
    }
    Ok(())
}

/// After unlocking: secrets this computer still keeps in its keychain (the
/// master password was set on another computer) move into the encrypted file.
pub fn adopt_keychain_secrets(accounts: &[String]) -> Result<(), String> {
    let dir = vault_dir().ok_or("no master password is set")?;
    if portable_dir().is_some() {
        return Ok(());
    }
    let have = crate::vault::all(&dir)?;
    for account in accounts.iter().filter(|a| !have.iter().any(|(h, _)| h == *a)) {
        if let Some(secret) = keychain_get(account).ok().flatten() {
            crate::vault::set(&dir, account, Some(&secret))?;
            let _ = keychain_delete(account);
        }
    }
    Ok(())
}

/// Remove the master password: the secrets go back to the keychain.
pub fn remove_master_password() -> Result<(), String> {
    if portable_dir().is_some() {
        return Err(tr!("The portable version keeps saved passwords only under its master password; change it instead."));
    }
    let dir = vault_dir().ok_or("no master password is set")?;
    for (account, secret) in crate::vault::all(&dir)? {
        keychain_entry(&account)?.set_password(&secret).map_err(|e| e.to_string())?;
    }
    crate::vault::remove(&dir).map(|_| ())
}

/// Change the master password: the same secrets under the new one.
pub fn change_master_password(password: &str) -> Result<(), String> {
    let dir = vault_dir().ok_or("no master password is set")?;
    let secrets = crate::vault::all(&dir)?;
    crate::vault::create(&dir, password, &secrets)
}

/// A master password is set but not entered yet this run.
pub fn secrets_locked() -> bool {
    vault_dir().is_some() && !crate::vault::unlocked()
}

pub fn master_password_set() -> bool {
    vault_dir().is_some()
}

/// Enter the master password for this run.
pub fn unlock_secrets(password: &str) -> Result<(), String> {
    crate::vault::unlock(&vault_dir().ok_or("no master password is set")?, password)
}

/// The saved password of credential `name`; None when it has none.
pub fn credential_password(name: &str) -> Result<Option<String>, String> {
    secret_get(&format!("credential:{name}"))
}

pub fn set_credential_password(name: &str, password: &str) -> Result<(), String> {
    secret_set(&format!("credential:{name}"), password)
}

pub fn delete_credential_password(name: &str) -> Result<(), String> {
    secret_delete(&format!("credential:{name}"))
}

/// The proxy login password of firewall `name` (Options > Firewalls).
pub fn firewall_password(name: &str) -> Result<Option<String>, String> {
    secret_get(&format!("firewall:{name}"))
}

pub fn set_firewall_password(name: &str, password: &str) -> Result<(), String> {
    secret_set(&format!("firewall:{name}"), password)
}

pub fn delete_firewall_password(name: &str) -> Result<(), String> {
    secret_delete(&format!("firewall:{name}"))
}

/// The saved passphrase of the private key file at `path` (as the session names it).
pub fn key_passphrase(path: &str) -> Result<Option<String>, String> {
    secret_get(&format!("keypass:{path}"))
}

pub fn set_key_passphrase(path: &str, passphrase: &str) -> Result<(), String> {
    secret_set(&format!("keypass:{path}"), passphrase)
}

/// The password or access token for the settings repository (HTTPS).
pub fn git_token() -> Result<Option<String>, String> {
    keychain_get("git-sync")
}

pub fn set_git_token(token: &str) -> Result<(), String> {
    keychain_entry("git-sync")?.set_password(token).map_err(|e| e.to_string())
}

pub fn delete_git_token() -> Result<(), String> {
    keychain_delete("git-sync")
}

/// Window chrome colours (Global Options > General).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiTheme {
    #[default]
    System,
    Light,
    Dark,
}

impl UiTheme {
    /// In the order of the Global Options list, which is also MainWindow.theme-mode.
    pub const ALL: [UiTheme; 3] = [UiTheme::System, UiTheme::Light, UiTheme::Dark];

    pub fn index(self) -> i32 {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0) as i32
    }
}

/// Terminal cursor shape (Global Options).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Cursor {
    #[default]
    Block,
    Underline,
    Bar,
}

impl Cursor {
    /// In the order of the Global Options list.
    pub const ALL: [Cursor; 3] = [Cursor::Block, Cursor::Underline, Cursor::Bar];
}

/// What the terminal bell (BEL) does (Global Options).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Bell {
    /// Flash the terminal.
    #[default]
    Visual,
    /// The system sound (Windows); a flash elsewhere.
    Sound,
    Off,
}

impl Bell {
    /// In the order of the Global Options list.
    pub const ALL: [Bell; 3] = [Bell::Visual, Bell::Sound, Bell::Off];
}

/// What double-clicking a session tab does (Global Options > Terminal).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TabDoubleClick {
    #[default]
    None,
    Close,
    Clone,
    CloneNewWindow,
    SendNewWindow,
    Rename,
}

impl TabDoubleClick {
    /// In the order of the Global Options list.
    pub const ALL: [TabDoubleClick; 6] = [
        TabDoubleClick::None,
        TabDoubleClick::Close,
        TabDoubleClick::Clone,
        TabDoubleClick::CloneNewWindow,
        TabDoubleClick::SendNewWindow,
        TabDoubleClick::Rename,
    ];
}

/// A saved command (Button Bar button or Command Manager entry): sends `text`
/// (with `\r`-style escapes) to the active session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarButton {
    pub label: String,
    /// What `kind` sends, runs or opens (see `input::ActionKind`).
    pub text: String,
    /// Command Manager folder; empty for the top level (unused by the Button Bar).
    pub folder: String,
    pub kind: crate::input::ActionKind,
    /// Button Bar: colour name (as tab colours); empty for none.
    pub color: String,
    /// Button Bar: the named bar it is on; empty for the default bar.
    pub bar: String,
}

/// Move the Button Bar button `from` to the place of `to`, a button of the
/// same bar (the list holds every bar's buttons): the ones between them move
/// one place towards where `from` was. False when that is not a move.
pub fn move_button(buttons: &mut Vec<BarButton>, from: usize, to: usize) -> bool {
    let same_bar = matches!((buttons.get(from), buttons.get(to)), (Some(a), Some(b)) if a.bar.eq_ignore_ascii_case(&b.bar));
    if from == to || !same_bar {
        return false;
    }
    let button = buttons.remove(from);
    buttons.insert(to, button);
    true
}

/// Rename the Button Bar `old` to `new`, or delete it when `new` is empty:
/// its buttons go and the sessions that used it fall back to the default bar.
pub fn move_bar(options: &mut Options, store: &mut SessionStore, old: &str, new: &str) {
    let same = |bar: &str| bar.eq_ignore_ascii_case(old);
    options.button_bars.retain(|b| !same(b));
    if new.is_empty() {
        options.buttons.retain(|b| !same(&b.bar));
    } else {
        options.button_bars.push(new.to_string());
    }
    let sessions = store.sessions.iter_mut().chain([&mut store.default_session]).map(|s| &mut s.button_bar);
    for bar in options.buttons.iter_mut().map(|b| &mut b.bar).chain(sessions).filter(|b| same(b)) {
        *bar = new.to_string();
    }
}

impl Options {
    /// The interface font size against the 12px the window was laid out for.
    pub fn ui_scale(&self) -> f32 {
        self.ui_font_size / 12.0
    }
}

/// The desktop's display scale when it is published through XSettings instead
/// of the Wayland output (UKUI's 200% setting, for example). Returns nothing on
/// desktops that let the compositor report the scale itself.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn desktop_scale() -> Option<f32> {
    // Not GNOME's scaling-factor: on Wayland Mutter reports the scale itself,
    // and an old X11 value would override fractional scaling.
    for (schema, key) in [("org.ukui.SettingsDaemon.plugins.xsettings", "scaling-factor"), ("org.mate.interface", "window-scaling-factor")] {
        let Ok(out) = std::process::Command::new("gsettings").args(["get", schema, key]).output() else {
            continue;
        };
        if let Some(scale) = out.status.success().then(|| gsettings_scale(&String::from_utf8_lossy(&out.stdout))).flatten() {
            return Some(scale);
        }
    }
    None
}

/// A scale from `gsettings get` output: "2.0" for doubles, "uint32 2" for integers.
#[cfg(all(unix, not(target_os = "macos")))]
fn gsettings_scale(value: &str) -> Option<f32> {
    value.trim().trim_start_matches("uint32 ").parse::<f32>().ok().filter(|s| (1.0..=4.0).contains(s))
}

/// The Linux desktop's interface font size in pixels (KDE or GNOME), if it has one.
#[cfg(all(unix, not(target_os = "macos")))]
fn desktop_font_px() -> Option<f32> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let spec = if let Some(text) = kdeglobals() {
        // kdeglobals has no font line while the user keeps Plasma's 10pt default.
        ini_value(&text, "General", "font").unwrap_or("Noto Sans,10").to_string()
    } else if desktop.contains("GNOME") {
        let out = std::process::Command::new("gsettings").args(["get", "org.gnome.desktop.interface", "font-name"]).output().ok()?;
        String::from_utf8_lossy(&out.stdout).into_owned()
    } else {
        return None;
    };
    font_spec_px(&spec)
}

/// Points to pixels from KDE's "Noto Sans,10,-1,..." or GNOME's "'Cantarell 11'".
#[cfg(all(unix, not(target_os = "macos")))]
fn font_spec_px(spec: &str) -> Option<f32> {
    let spec = spec.trim().trim_matches('\'');
    let points = match spec.split_once(',') {
        Some((_, rest)) => rest.split(',').next()?,
        None => spec.rsplit_once(' ')?.1,
    };
    let px = (points.parse::<f32>().ok()? * 96.0 / 72.0).round();
    (px > 0.0).then_some(px.clamp(9.0, 20.0))
}

/// KDE's settings file on a Linux KDE desktop (empty if it has none yet), else none.
fn kdeglobals() -> Option<String> {
    let kde = cfg!(all(unix, not(target_os = "macos"))) && std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.contains("KDE"));
    kde.then(|| default_dir().and_then(|d| std::fs::read_to_string(d.parent()?.join("kdeglobals")).ok()).unwrap_or_default())
}

/// The value of `key` in `[section]` of an INI file.
fn ini_value<'a>(text: &'a str, section: &str, key: &str) -> Option<&'a str> {
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[') {
            inside = name.strip_suffix(']') == Some(section);
        } else if inside && let Some(value) = line.strip_prefix(key).and_then(|rest| rest.strip_prefix('=')) {
            return Some(value.trim());
        }
    }
    None
}

/// KDE's colour scheme as RGB: header, window and view backgrounds, then the
/// window's text and inactive text. None off KDE or without a scheme.
pub fn kde_colours() -> Option<[[u8; 3]; 5]> {
    kde_scheme(&kdeglobals()?)
}

fn kde_scheme(text: &str) -> Option<[[u8; 3]; 5]> {
    let rgb = |section: &str, key: &str| -> Option<[u8; 3]> {
        let mut parts = ini_value(text, section, key)?.split(',').map(|p| p.trim().parse::<u8>().ok());
        Some([parts.next()??, parts.next()??, parts.next()??])
    };
    let window = rgb("Colors:Window", "BackgroundNormal")?;
    Some([
        // Schemes older than Plasma 5.25 have no header colours.
        rgb("Colors:Header", "BackgroundNormal").unwrap_or(window),
        window,
        rgb("Colors:View", "BackgroundNormal")?,
        rgb("Colors:Window", "ForegroundNormal")?,
        rgb("Colors:Window", "ForegroundInactive")?,
    ])
}

impl Default for Options {
    fn default() -> Self {
        Self {
            font: String::new(),
            font_points: 10.0,
            scrollback: 10_000,
            scheme: crate::terminal::SCHEMES[0].name.to_string(),
            keywords: Vec::new(),
            key_map: Vec::new(),
            show_toolbar: true,
            show_statusbar: true,
            session_manager_open: true,
            dock_width: 240.0,
            show_button_bar: false,
            command_manager_open: false,
            show_command_window: false,
            window_width: 0.0,
            window_height: 0.0,
            window_maximized: false,
            keepalive_secs: 0,
            copy_on_select: true,
            word_delimiters: String::new(),
            download_folder: String::new(),
            python: String::new(),
            tftp_server: false,
            tftp_allow: String::new(),
            drop_protocol: String::new(),
            print_printer: String::new(),
            print_font_size: 0,
            print_margin_mm: 0,
            paste_on_right_click: false,
            paste_on_middle_click: true,
            host_clipboard: true,
            confirm_multiline_paste: false,
            send_char_delay_ms: 0,
            send_line_delay_ms: 0,
            send_wait_prompt: String::new(),
            web_search: "https://duckduckgo.com/?q=%s".into(),
            auto_reconnect: false,
            legacy_algorithms: false,
            trace: false,
            accept_new_host_keys: false,
            remember_secrets: false,
            reopen_sessions: false,
            server_load: true,
            open_sessions: Vec::new(),
            open_groups: Vec::new(),
            cursor: Cursor::Block,
            bell: Bell::Visual,
            tab_double_click: TabDoubleClick::None,
            quick_connect_in_tab: true,
            theme: UiTheme::System,
            language: String::new(),
            // macOS menus use 13 points; Linux follows the desktop's font.
            #[cfg(target_os = "macos")]
            ui_font_size: 13.0,
            #[cfg(all(unix, not(target_os = "macos")))]
            ui_font_size: desktop_font_px().unwrap_or(12.0),
            #[cfg(not(unix))]
            ui_font_size: 12.0,
            buttons: Vec::new(),
            button_bars: Vec::new(),
            commands: Vec::new(),
            credentials: Vec::new(),
            agent_keys: Vec::new(),
            firewalls: Vec::new(),
            user_schemes: Vec::new(),
            snapshots: Vec::new(),
            agent_load_keys: false,
            show_menubar: true,
            show_connect_bar: true,
            confirm_disconnect: true,
            check_updates: true,
            last_update_check: 0,
            warn_connect_count: 20,
            global_key: String::new(),
            recent_sessions: Vec::new(),
            recent_count: 4,
            connect_history: Vec::new(),
            collapsed_folders: Vec::new(),
        }
    }
}

pub fn sessions_file() -> Option<PathBuf> {
    dir().map(|d| d.join("sessions.toml"))
}

pub fn options_file() -> Option<PathBuf> {
    dir().map(|d| d.join("options.toml"))
}

/// Options that belong to one computer: with a settings repository they are
/// kept beside it (`options.local.toml`), not shared with other machines.
pub const MACHINE_OPTIONS: &[&str] = &[
    "window_width",
    "recent_sessions",
    "window_height",
    "window_maximized",
    "dock_width",
    "session_manager_open",
    "command_manager_open",
    "download_folder",
    "python",
    "tftp_server",
    "tftp_allow",
    "print_printer",
    "open_sessions",
    "open_groups",
    "last_update_check",
    "global_key",
    "agent_keys",
    "agent_load_keys",
];

/// This computer's own options when the settings are in a repository.
pub fn machine_options_file() -> Option<PathBuf> {
    default_dir().filter(|_| synced()).map(|d| d.join("options.local.toml"))
}

/// Load options from `path`, with `machine` (if given) overriding its
/// machine-specific ones.
pub fn load_options(path: &Path, machine: Option<&Path>) -> anyhow::Result<Options> {
    let mut table: toml::Table = load(path)?;
    if let Some(machine) = machine {
        let local: toml::Table = load(machine)?;
        // Another computer's (from before it shared them) are not this one's.
        table.retain(|k, _| !MACHINE_OPTIONS.contains(&k));
        table.extend(local.into_iter().filter(|(k, _)| MACHINE_OPTIONS.contains(&k.as_str())));
    }
    // Up to 0.7.2 the size was in pixels: the whole point size that draws the
    // same pixels, else the half point that does.
    if let Some(px) = table.remove("font_size").and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64))) {
        let (px, per_point) = (px as f32, crate::render::PX_PER_POINT);
        let exact = px / per_point;
        let points = if (exact.round() * per_point).round() == px.round() { exact.round() } else { (exact * 2.0).round() / 2.0 };
        table.entry("font_points").or_insert(f64::from(points).into());
    }
    toml::Value::Table(table).try_into().with_context(|| format!("reading {}", path.display()))
}

/// Save options to `path`; with `machine`, the machine-specific ones go there instead.
pub fn save_options(path: &Path, machine: Option<&Path>, options: &Options) -> anyhow::Result<()> {
    let Some(machine) = machine else { return save(path, options) };
    let toml::Value::Table(shared) = toml::Value::try_from(options)? else { unreachable!("options are a table") };
    let (local, shared): (toml::Table, toml::Table) = shared.into_iter().partition(|(k, _)| MACHINE_OPTIONS.contains(&k.as_str()));
    save(machine, &local)?;
    save(path, &shared)
}

/// Load a TOML file, or the default when it does not exist yet.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> anyhow::Result<T> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("reading {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The shared entry in `Session::platform`, beside the platforms' own.
const ANY: &str = "any";
/// Settings that depend on the computer, which may differ per platform; files
/// among them inside the home folder are shared as `~/...`.
const MACHINE_KEYS: &[&str] = &["serial_port", "pre_connect", "rdp_share", "key_path", "cert_path", "log_file"];
const FILE_KEYS: &[&str] = &["rdp_share", "key_path", "cert_path", "log_file"];

/// `MACHINE_KEYS`, and for a local session its command line.
fn machine_keys(local: bool) -> impl Iterator<Item = &'static str> {
    MACHINE_KEYS.iter().copied().chain(local.then_some("remote_command"))
}

/// Load sessions with this platform's own values for the settings that depend
/// on the computer.
pub fn load_sessions(path: &Path) -> anyhow::Result<SessionStore> {
    let mut store: SessionStore = load(path)?;
    for session in store.sessions.iter_mut().chain(std::iter::once(&mut store.default_session)) {
        let local = session.protocol == Protocol::Local;
        let mut table = toml::Table::try_from(&*session)?;
        let shared: toml::Table = machine_keys(local).filter_map(|key| Some((key.to_string(), table.get(key)?.clone()))).collect();
        let own = session.platform.get(std::env::consts::OS).cloned().unwrap_or_default();
        table.extend(own.into_iter().filter(|(key, _)| machine_keys(local).any(|k| k == key)));
        let mut loaded: Session = table.try_into()?;
        loaded.platform.insert(ANY.into(), shared);
        *session = loaded;
    }
    Ok(store)
}

/// Save sessions as `sessions.toml` holds them: without the settings a session
/// leaves at their defaults, so settings a newer OpenCRT adds change no line;
/// with files in the home folder as `~/...`; and with the settings that depend
/// on the computer shared where they agree and per platform where they differ,
/// so Settings Sync carries values that work on every computer.
pub fn save_sessions(path: &Path, store: &SessionStore) -> anyhow::Result<()> {
    let home = std::env::home_dir();
    let defaults = toml::Value::try_from(Session::default())?;
    let text = |value: Option<&toml::Value>, key: &str| {
        let value = value.and_then(toml::Value::as_str).unwrap_or_default();
        if FILE_KEYS.contains(&key) { home_relative(value, home.as_deref()) } else { value.to_string() }
    };
    let tidy = |session: &mut toml::Value| {
        let (Some(table), Some(defaults)) = (session.as_table_mut(), defaults.as_table()) else {
            return;
        };
        let local = table.get("protocol").and_then(toml::Value::as_str) == Some("local");
        let mut platforms = match table.remove("platform") {
            Some(toml::Value::Table(platforms)) => platforms,
            _ => toml::Table::new(),
        };
        // A session saved for the first time shares its own values.
        let shared = match platforms.remove(ANY) {
            Some(toml::Value::Table(shared)) => Some(shared),
            _ => None,
        };
        let mut own = toml::Table::new();
        for key in machine_keys(local) {
            let value = text(table.get(key), key);
            let shared_value = shared.as_ref().map_or_else(|| value.clone(), |s| text(s.get(key), key));
            if value != shared_value {
                own.insert(key.into(), value.into());
            }
            table.insert(key.into(), shared_value.into());
        }
        if own.is_empty() {
            platforms.remove(std::env::consts::OS);
        } else {
            platforms.insert(std::env::consts::OS.into(), own.into());
        }
        table.insert("platform".into(), platforms.into());
        let unchanged: Vec<String> = table.iter().filter(|(key, value)| defaults.get(*key) == Some(*value)).map(|(key, _)| key.clone()).collect();
        for key in unchanged {
            table.remove(&key);
        }
    };
    let mut value = toml::Value::try_from(store)?;
    if let Some(sessions) = value.get_mut("session").and_then(toml::Value::as_array_mut) {
        sessions.iter_mut().for_each(&tidy);
    }
    if let Some(default) = value.get_mut("default_session") {
        tidy(default);
    }
    save(path, &value)
}

/// `file` as `~/...` with `/` between folders when it is inside `home`; else as it is.
fn home_relative(file: &str, home: Option<&Path>) -> String {
    let Some(home) = home.and_then(Path::to_str).map(|h| h.trim_end_matches(['/', '\\'])).filter(|h| !h.is_empty()) else {
        return file.to_string();
    };
    // Windows paths ignore case.
    let same = |prefix: &str| if cfg!(windows) { prefix.eq_ignore_ascii_case(home) } else { prefix == home };
    match (file.get(..home.len()), file.get(home.len()..)) {
        (Some(prefix), Some(rest)) if same(prefix) && rest.starts_with(['/', '\\']) => format!("~{}", rest.replace('\\', "/")),
        _ => file.to_string(),
    }
}

/// Save as TOML via a temporary file and rename, so a crash mid-write cannot
/// leave a truncated file behind.
pub fn save<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let text = toml::to_string_pretty(value)?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Expand environment variables in a path: `%VAR%`, `$VAR`, `${VAR}`, and a
/// leading `~` for the home folder. Variables that are not set stay as typed.
pub fn expand_env(path: &str) -> String {
    expand_env_with(path, |name| std::env::var(name).ok(), std::env::home_dir())
}

fn expand_env_with(path: &str, var: impl Fn(&str) -> Option<String>, home: Option<PathBuf>) -> String {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::new();
    let mut rest = path;
    if let (Some(home), Some(after)) = (home, path.strip_prefix('~'))
        && (after.is_empty() || after.starts_with(['/', '\\']))
    {
        out.push_str(&home.to_string_lossy());
        rest = after;
    }
    while let Some(at) = rest.find(['%', '$']) {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        let (name, len) = match (&rest[at..at + 1], tail.strip_prefix('{')) {
            ("%", _) => tail.find('%').map_or(("", 0), |end| (&tail[..end], end + 2)),
            ("$", Some(braced)) => braced.find('}').map_or(("", 0), |end| (&braced[..end], end + 3)),
            _ => {
                let end = tail.find(|c| !word(c)).unwrap_or(tail.len());
                (&tail[..end], end + 1)
            }
        };
        match (!name.is_empty() && name.chars().all(word)).then(|| var(name)).flatten() {
            Some(value) => {
                out.push_str(&value);
                rest = &rest[at + len..];
            }
            None => {
                out.push_str(&rest[at..at + 1]);
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Expand a log file path (environment variables first, see `expand_env`): `%S` session name, `%H` host, `%Y %M %D` date,
/// `%h %m %s` time, `%%` a literal `%`. Unknown parameters are kept as typed.
pub fn expand_log_path(template: &str, session: &str, host: &str, now: chrono::NaiveDateTime) -> String {
    // Session names may contain `/` (folders); keep the file name flat.
    expand_log_text(&expand_env(template), &session.replace(['/', '\\'], "_"), host, now)
}

/// Expand the log parameters (`%S %H %Y %M %D %h %m %s %%`) in text written to a log.
pub fn expand_log_text(template: &str, session: &str, host: &str, now: chrono::NaiveDateTime) -> String {
    let mut out = String::new();
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('S') => out.push_str(session),
            Some('H') => out.push_str(host),
            Some('%') => out.push('%'),
            Some(k @ ('Y' | 'M' | 'D' | 'h' | 'm' | 's')) => {
                let spec = match k {
                    'Y' => "%Y",
                    'M' => "%m",
                    'D' => "%d",
                    'h' => "%H",
                    'm' => "%M",
                    _ => "%S",
                };
                out.push_str(&now.format(spec).to_string());
            }
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_size_in_pixels_becomes_the_same_size_in_points() {
        let path = std::env::temp_dir().join(format!("opencrt-points-{}.toml", std::process::id()));
        let px = |o: &Options| (o.font_points * crate::render::PX_PER_POINT).round();
        // Old files: every whole pixel size comes back as itself, mostly as whole points.
        for (size, points) in [("13", 10.0), ("14.0", 10.5), ("15.0", 11.0), ("17", 13.0)] {
            std::fs::write(&path, format!("font_size = {size}\n")).unwrap();
            let options = load_options(&path, None).unwrap();
            assert_eq!(px(&options), size.parse::<f32>().unwrap(), "font_size = {size}");
            if !cfg!(target_os = "macos") {
                assert_eq!(options.font_points, points, "font_size = {size}");
            }
            save_options(&path, None, &options).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("\nfont_points = ") && !text.contains("\nfont_size = "), "{text}");
        }
        // A file with both (another computer still on 0.7.2 wrote font_size): points win.
        std::fs::write(&path, "font_size = 20.0\nfont_points = 12.0\n").unwrap();
        assert_eq!(load_options(&path, None).unwrap().font_points, 12.0);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(load_options(&path, None).unwrap().font_points, 10.0, "SecureCRT's default");
    }

    #[test]
    fn expands_environment_variables() {
        let var = |name: &str| (name == "HOME_DIR" || name == "U").then(|| format!("<{name}>"));
        let home = Some(PathBuf::from("/home/me"));
        let expand = |path| expand_env_with(path, var, home.clone());
        assert_eq!(expand("%HOME_DIR%\\keys\\id"), "<HOME_DIR>\\keys\\id");
        assert_eq!(expand("$HOME_DIR/a/${U}.log"), "<HOME_DIR>/a/<U>.log");
        assert_eq!(expand("~/x"), "/home/me/x");
        assert_eq!(expand("~x/%S-%H.log"), "~x/%S-%H.log");
        assert_eq!(expand("$NOPE %NOPE% 100% ${U"), "$NOPE %NOPE% 100% ${U");
        assert_eq!(expand("cost$"), "cost$");
    }

    #[test]
    fn sessions_save_without_defaults_and_with_home_relative_keys() {
        let home = |h: &str| Some(PathBuf::from(h));
        assert_eq!(home_relative("/home/kim/.ssh/id", home("/home/kim").as_deref()), "~/.ssh/id");
        assert_eq!(home_relative(r"C:\Users\kattr\.ssh\id", home(r"C:\Users\kattr").as_deref()), "~/.ssh/id");
        assert_eq!(home_relative("/home/kimberly/id", home("/home/kim").as_deref()), "/home/kimberly/id");
        assert_eq!(home_relative("/etc/ssh/id", home("/home/kim").as_deref()), "/etc/ssh/id");

        let dir = std::env::temp_dir().join(format!("opencrt-portable-{}", std::process::id()));
        let path = dir.join("sessions.toml");
        let session = Session { name: "web1".into(), host: "web1".into(), key_path: "~/.ssh/id".into(), ..Default::default() };
        let store = SessionStore { sessions: vec![session], ..Default::default() };
        save_sessions(&path, &store).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("raw_mode") && !text.contains("port = ") && text.contains("key_path = \"~/.ssh/id\""), "{text}");
        assert_eq!(load::<SessionStore>(&path).unwrap(), store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn machine_settings_differ_per_platform_and_are_shared_where_they_agree() {
        let os = std::env::consts::OS;
        let dir = std::env::temp_dir().join(format!("opencrt-platform-{}", std::process::id()));
        let path = dir.join("sessions.toml");
        std::fs::create_dir_all(&dir).unwrap();
        let file = format!(
            "[[session]]\nname = \"console\"\nprotocol = \"serial\"\nserial_port = \"COM3\"\n\n[session.platform.{os}]\nserial_port = \"/dev/ttyUSB0\"\n\n\
             [session.platform.elsewhere]\nserial_port = \"tty.usbserial\"\n\n[[session]]\nname = \"shell\"\nprotocol = \"local\"\nremote_command = \"powershell\"\n\n\
             [[session]]\nname = \"web\"\nremote_command = \"uptime\"\n"
        );
        std::fs::write(&path, file).unwrap();
        let mut store = load_sessions(&path).unwrap();
        assert_eq!(store.sessions[0].serial_port, "/dev/ttyUSB0");
        save_sessions(&path, &store).unwrap();
        assert_eq!(load_sessions(&path).unwrap(), store);

        // Back to the shared port here: this platform needs no value of its own.
        store.sessions[0].serial_port = "COM3".into();
        // A local session's command is the computer's; an SSH session's runs on the host.
        store.sessions[1].remote_command = "bash".into();
        store.sessions[2].remote_command = "df".into();
        save_sessions(&path, &store).unwrap();
        let file: SessionStore = load(&path).unwrap();
        let [console, shell, web] = &file.sessions[..] else { panic!("{:?}", file.sessions) };
        assert_eq!(console.serial_port, "COM3");
        assert!(!console.platform.contains_key(os) && console.platform.contains_key("elsewhere"));
        assert_eq!((shell.remote_command.as_str(), shell.platform[os]["remote_command"].as_str()), ("powershell", Some("bash")));
        assert_eq!((web.remote_command.as_str(), web.platform.contains_key(os)), ("df", false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sessions_round_trip_and_missing_file_is_empty() {
        let dir = std::env::temp_dir().join(format!("opencrt-cfg-{}", std::process::id()));
        let path = dir.join("sessions.toml");
        let _ = std::fs::remove_dir_all(&dir);

        let empty: SessionStore = load(&path).unwrap();
        assert_eq!(empty, SessionStore::default());

        let store = SessionStore {
            folders: vec!["Prod".into(), "Prod/Web".into()],
            sessions: vec![
                Session { name: "web1".into(), folder: "Prod/Web".into(), host: "10.0.0.5".into(), user: "root".into(), ..Default::default() },
                Session { name: "lab".into(), host: "lab.local".into(), port: 2222, ..Default::default() },
            ],
            default_session: Session {
                user: "admin".into(),
                terminal_type: "vt100".into(),
                anti_idle: "\\r".into(),
                anti_idle_secs: 300,
                ..Default::default()
            },
        };
        save(&path, &store).unwrap();
        assert_eq!(load::<SessionStore>(&path).unwrap(), store);
        assert!(!path.with_extension("toml.tmp").exists());
        assert_eq!(store.sessions[0].path(), "Prod/Web/web1");

        // Fields missing from the file take their defaults (SSH2, port 22).
        std::fs::write(&path, "[[session]]\nname = \"x\"\nhost = \"h\"\n").unwrap();
        let loaded = load::<SessionStore>(&path).unwrap();
        assert_eq!((loaded.sessions[0].port, loaded.sessions[0].protocol), (22, Protocol::Ssh2));
        std::fs::write(&path, "[[session]]\nname = \"r\"\nprotocol = \"serial\"\nserial_port = \"COM3\"\nbaud = 115200\n").unwrap();
        let serial = &load::<SessionStore>(&path).unwrap().sessions[0];
        assert_eq!((serial.protocol, serial.serial_port.as_str(), serial.baud), (Protocol::Serial, "COM3", 115200));
        assert_eq!(serial.serial, SerialLine::default(), "8N1 when not given");
        std::fs::write(&path, "[[session]]\nname = \"r\"\n[session.serial]\ndata_bits = 7\nparity = \"even\"\nflow = \"hardware\"\n").unwrap();
        let line = load::<SessionStore>(&path).unwrap().sessions[0].serial;
        assert_eq!(line, SerialLine { data_bits: 7, parity: Parity::Even, stop_bits: 1, flow: FlowControl::Hardware });

        std::fs::write(&path, "not toml [").unwrap();
        assert!(load::<SessionStore>(&path).is_err(), "a corrupt file must not load as empty");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn raw_mode_round_trips_and_old_files_are_clients() {
        let mut store = SessionStore::default();
        store.sessions.push(Session { name: "sink".into(), protocol: Protocol::Raw, port: 5000, raw_mode: RawMode::Udp, ..Default::default() });
        let text = toml::to_string(&store).unwrap();
        assert!(text.contains("raw_mode = \"udp\""), "{text}");
        assert_eq!(toml::from_str::<SessionStore>(&text).unwrap(), store);
        let old = toml::from_str::<SessionStore>("[[session]]\nname = \"old\"\nprotocol = \"raw\"\nhost = \"sw1\"\n").unwrap();
        assert_eq!(old.sessions[0].raw_mode, RawMode::Client);
    }

    #[test]
    fn port_forwards_round_trip_through_sessions_toml() {
        let forward = crate::forward::Forward { name: "db".into(), bind: "0.0.0.0".into(), port: 5432, host_port: 5432, enabled: false, ..Default::default() };
        let mut store = SessionStore::default();
        store.sessions.push(Session { name: "web1".into(), host: "web1".into(), forwards: vec![forward], ..Default::default() });
        let text = toml::to_string(&store).unwrap();
        assert_eq!(toml::from_str::<SessionStore>(&text).unwrap(), store);
    }

    #[test]
    fn button_bar_and_command_manager_lists_stay_separate() {
        let options = Options {
            buttons: vec![BarButton { label: "ver".into(), text: "show version\\r".into(), ..Default::default() }],
            commands: vec![BarButton { label: "up".into(), text: "uptime\\r".into(), folder: "Linux".into(), ..Default::default() }],
            ..Default::default()
        };
        let text = toml::to_string(&options).unwrap();
        assert!(text.contains("[[button]]") && text.contains("[[command]]"), "{text}");
        assert_eq!(toml::from_str::<Options>(&text).unwrap(), options);
        let with_login = Options { credentials: vec![Credential { name: "admin".into(), user: "root".into() }], ..Default::default() };
        let text = toml::to_string(&with_login).unwrap();
        assert!(text.contains("[[credential]]") && !text.contains("password"), "{text}");
        assert_eq!(toml::from_str::<Options>(&text).unwrap(), with_login);
        let with_snapshot = Options {
            snapshots: vec![Snapshot { name: "Morning".into(), sessions: vec!["Lab/r1".into(), "web1".into()], groups: vec![0, 1], layout: "tabs".into() }],
            ..Default::default()
        };
        assert_eq!(toml::from_str::<Options>(&toml::to_string(&with_snapshot).unwrap()).unwrap(), with_snapshot);
        // Files from before the dock was resizable keep the old width.
        assert_eq!(toml::from_str::<Options>("show_toolbar = true\n").unwrap().dock_width, 240.0);
        let old = toml::from_str::<Options>("show_toolbar = true\n").unwrap();
        assert_eq!(old.ui_font_size, Options::default().ui_font_size);
        assert_eq!(toml::from_str::<Options>("ui_font_size = 15.0\n").unwrap().ui_scale(), 1.25);
    }

    #[test]
    fn bar_buttons_move_within_their_bar() {
        let button = |label: &str, bar: &str| BarButton { label: label.into(), bar: bar.into(), ..Default::default() };
        let mut buttons = vec![button("a", ""), button("x", "Lab"), button("b", ""), button("y", "lab"), button("c", "")];
        let labels = |b: &[BarButton]| b.iter().map(|b| b.label.clone()).collect::<String>();
        let on_bar = |b: &[BarButton], bar: &str| b.iter().filter(|b| b.bar.eq_ignore_ascii_case(bar)).map(|b| b.label.clone()).collect::<String>();
        // "a" to the place of "c", at the far end: "b" and "c" move up; Lab's order stays.
        assert!(move_button(&mut buttons, 0, 4));
        assert_eq!((on_bar(&buttons, ""), on_bar(&buttons, "Lab")), ("bca".into(), "xy".into()));
        // And back to the front, then one place only.
        let (a, b) = (labels(&buttons).find('a').unwrap(), labels(&buttons).find('b').unwrap());
        assert!(move_button(&mut buttons, a, b));
        assert_eq!(on_bar(&buttons, ""), "abc");
        let (a, b) = (labels(&buttons).find('a').unwrap(), labels(&buttons).find('b').unwrap());
        assert!(move_button(&mut buttons, a, b));
        assert_eq!((on_bar(&buttons, ""), on_bar(&buttons, "Lab")), ("bac".into(), "xy".into()));
        // Not onto itself, another bar's button, or a button that is not there.
        let x = labels(&buttons).find('x').unwrap();
        assert!(!move_button(&mut buttons, 0, 0) && !move_button(&mut buttons, 0, x) && !move_button(&mut buttons, 0, 9));
    }

    #[test]
    fn button_bars_rename_and_delete() {
        let button = |label: &str, bar: &str| BarButton { label: label.into(), bar: bar.into(), ..Default::default() };
        let mut options = Options {
            button_bars: vec!["Lab".into(), "Empty".into()],
            buttons: vec![button("a", "lab"), button("b", ""), button("c", "Cisco")],
            ..Default::default()
        };
        let mut store = SessionStore {
            sessions: vec![Session { name: "r1".into(), button_bar: "Lab".into(), ..Default::default() }],
            default_session: Session { button_bar: "Lab".into(), ..Default::default() },
            ..Default::default()
        };
        move_bar(&mut options, &mut store, "Lab", "Routers");
        assert_eq!(options.button_bars, ["Empty", "Routers"]);
        assert_eq!(options.buttons.iter().map(|b| b.bar.as_str()).collect::<Vec<_>>(), ["Routers", "", "Cisco"]);
        assert_eq!((store.sessions[0].button_bar.as_str(), store.default_session.button_bar.as_str()), ("Routers", "Routers"));

        move_bar(&mut options, &mut store, "routers", "");
        assert_eq!(options.button_bars, ["Empty"]);
        assert_eq!(options.buttons.iter().map(|b| b.label.as_str()).collect::<Vec<_>>(), ["b", "c"]);
        assert_eq!((store.sessions[0].button_bar.as_str(), store.default_session.button_bar.as_str()), ("", ""));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn desktop_scale_from_gsettings() {
        assert_eq!(gsettings_scale("2.0\n"), Some(2.0));
        assert_eq!(gsettings_scale("uint32 2\n"), Some(2.0));
        // 0 means "automatic"; out-of-range and unknown values are left to the compositor.
        assert_eq!((gsettings_scale("uint32 0"), gsettings_scale("9.0"), gsettings_scale("No such schema")), (None, None, None));
    }

    #[test]
    fn config_folder_argument_is_taken_out() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (folder, rest) = split_dir_arg(args(&["/f", "E:\\OpenCRT", "/SSH2", "/L", "me", "host"]));
        assert_eq!(folder, Some(PathBuf::from("E:\\OpenCRT")));
        assert_eq!(rest, args(&["/SSH2", "/L", "me", "host"]));
        // Without a folder after it, /F is left for the usual parsing.
        assert_eq!(split_dir_arg(args(&["host", "/F"])), (None, args(&["host", "/F"])));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn desktop_font_points_become_pixels() {
        assert_eq!(font_spec_px("Noto Sans,10,-1,5,400,0,0,0,0,0,0,0,0,0,0,1"), Some(13.0));
        assert_eq!(font_spec_px("'Cantarell 11'\n"), Some(15.0));
        assert_eq!(font_spec_px("'Adwaita Sans Bold 30'"), Some(20.0));
        assert_eq!(font_spec_px("Noto Sans"), None);
    }

    #[test]
    fn reads_a_kde_colour_scheme() {
        let text = "[Colors:View]\nBackgroundNormal=20,22,24\n\n[Colors:Window]\nBackgroundAlternate=41,44,48\n\
                    BackgroundNormal=32,35,38\nForegroundInactive=161,169,177\nForegroundNormal=252,252,252\n\n\
                    [Colors:Window][Inactive]\nBackgroundNormal=1,2,3\n[General]\nfont=Noto Sans,11\n";
        assert_eq!(ini_value(text, "General", "font"), Some("Noto Sans,11"));
        assert_eq!(kde_scheme(text), Some([[32, 35, 38], [32, 35, 38], [20, 22, 24], [252, 252, 252], [161, 169, 177]]));
        assert_eq!(kde_scheme("[Colors:Window]\nBackgroundNormal=32,35\n"), None);
    }

    #[test]
    fn a_new_config_folder_gets_a_copy_of_the_settings() {
        let root = std::env::temp_dir().join(format!("opencrt-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (from, to) = (root.join("from"), root.join("to"));
        std::fs::create_dir_all(&from).unwrap();
        for (name, text) in [("options.toml", "a"), ("sessions.toml", "b"), (CHOSEN_DIR_FILE, "x"), ("known_hosts", "c")] {
            std::fs::write(from.join(name), text).unwrap();
        }
        std::fs::create_dir_all(from.join("scripts/lab")).unwrap();
        std::fs::write(from.join("scripts/lab/backup.py"), "pass").unwrap();
        assert!(copy_settings(&from, &to).unwrap());
        assert_eq!(std::fs::read_to_string(to.join("sessions.toml")).unwrap(), "b");
        assert!(to.join("known_hosts").exists() && !to.join(CHOSEN_DIR_FILE).exists());
        let script = to.join("scripts/lab/backup.py");
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "pass");
        assert_eq!(in_folder(&script, &to).as_deref(), Some("scripts/lab/backup.py"));
        assert_eq!(in_folder(&script, &from), None);
        // A folder that already has settings keeps them.
        std::fs::write(from.join("options.toml"), "new").unwrap();
        assert!(!copy_settings(&from, &to).unwrap());
        assert_eq!(std::fs::read_to_string(to.join("options.toml")).unwrap(), "a");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn crash_log_appends_entries() {
        let path = std::env::temp_dir().join(format!("opencrt-crash-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&path);
        append_crash(&path, "panic: first").unwrap();
        append_crash(&path, "error: second").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("--- OpenCRT").count(), 2);
        assert!(text.find("panic: first") < text.find("error: second"));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn log_path_expansion() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 3, 7).unwrap().and_hms_opt(9, 5, 2).unwrap();
        assert_eq!(expand_log_path("C:/logs/%S-%H.log", "Prod/web1", "10.0.0.5", now), "C:/logs/Prod_web1-10.0.0.5.log");
        assert_eq!(expand_log_path("%Y-%M-%D_%h%m%s.log", "", "", now), "2026-03-07_090502.log");
        // Substituted text is not expanded again; unknown and trailing `%` stay.
        assert_eq!(expand_log_path("%S %% %x %", "a%H", "h", now), "a%H % %x %");
    }

    #[test]
    fn tab_double_click_and_quick_connect_in_tab_round_trip() {
        let mut options = Options::default();
        assert_eq!(options.tab_double_click, TabDoubleClick::None);
        assert!(options.quick_connect_in_tab);

        for action in TabDoubleClick::ALL {
            options.tab_double_click = action;
            options.quick_connect_in_tab = false;
            let text = toml::to_string(&options).unwrap();
            let loaded: Options = toml::from_str(&text).unwrap();
            assert_eq!(loaded.tab_double_click, action);
            assert!(!loaded.quick_connect_in_tab);
        }

        let from_kebab: Options = toml::from_str("tab_double_click = \"clone-new-window\"\nquick_connect_in_tab = false\n").unwrap();
        assert_eq!(from_kebab.tab_double_click, TabDoubleClick::CloneNewWindow);
        assert!(!from_kebab.quick_connect_in_tab);
    }
}
