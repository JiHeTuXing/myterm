//! Persistent configuration and session storage.
//!
//! Layout (under the OS config directory, e.g. `%APPDATA%\myterm`):
//!
//! * `config.toml`   - application settings (theme, fonts, defaults, window state)
//! * `sessions.toml` - the saved session tree shown in the left sidebar
//! * `known_hosts`   - host key database (OpenSSH format, shared semantics)

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use zeroize::Zeroizing;

use crate::t;
use crate::vault;

pub const APP_NAME: &str = "myterm";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// The CI run number, or `local` for a build made outside CI.
pub const APP_BUILD: &str = env!("MYTERM_BUILD");
/// The source commit, or `unknown` for a local build.
pub const APP_COMMIT: &str = env!("MYTERM_COMMIT");
/// `--version --verbose` identity: product version plus build and commit.
pub const APP_VERSION_LONG: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (build ",
    env!("MYTERM_BUILD"),
    ", ",
    env!("MYTERM_COMMIT"),
    ")"
);

/// A short identity for About and the status bar.
pub fn app_build_label() -> String {
    let commit = APP_COMMIT.get(..7).unwrap_or(APP_COMMIT);
    if APP_BUILD == "local" {
        format!("v{APP_VERSION} · local")
    } else {
        format!("v{APP_VERSION} · build {APP_BUILD} · {commit}")
    }
}

/// Shorter still, for the status bar corner.
pub fn app_build_short() -> String {
    if APP_BUILD == "local" {
        format!("v{APP_VERSION}")
    } else {
        format!("v{APP_VERSION} · {APP_BUILD}")
    }
}
/// Where the source lives: the about window shows it and the Help menu opens it.
pub const REPOSITORY_URL: &str = "https://github.com/JiHeTuXing/myterm";
/// Who wrote it, as the about window says.
pub const APP_AUTHOR: &str = "limuzi";

/// Where settings live. `MYTERM_HOME` overrides it (handy for portable use).
pub fn store_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("MYTERM_HOME") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_NAME)
}

/// Select an isolated settings profile.
///
/// A profile is a complete directory, not just a skipped lock: sessions,
/// layout, history and the lock all have to move together or two windows
/// sharing one file overwrite each other again.
pub fn set_profile(name: &str) -> Result<()> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "a profile name cannot be empty");
    anyhow::ensure!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "a profile name may only contain letters, digits, '-' and '_'"
    );
    let base = std::env::var_os("MYTERM_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(APP_NAME)
        });
    let dir = base.join("profiles").join(name);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating profile {}", dir.display()))?;
    // SAFETY: this runs before any other thread is started, and every later
    // config/session read uses the same process-wide variable.
    unsafe { std::env::set_var("MYTERM_HOME", &dir) };
    Ok(())
}

/// The settings directory as a person would write it.
///
/// `/home/someone/.config/myterm` is the same place as `~/.config/myterm`, and
/// the second one is what a user can type. Only the home prefix is shortened;
/// a path set by `MYTERM_HOME`, or one outside the home directory, is shown in
/// full because shortening it would be a lie.
pub fn store_dir_display() -> String {
    let dir = store_dir();
    if let Some(home) = dirs::home_dir() {
        if let Ok(rest) = dir.strip_prefix(&home) {
            if rest.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", rest.display());
        }
    }
    dir.display().to_string()
}

pub fn known_hosts_path() -> PathBuf {
    store_dir().join("known_hosts")
}

/// Salt and hash for a screen-lock password.
///
/// The password itself is never stored. A derived key with its own salt means
/// a copy of `config.toml` does not hand anyone the screen - they would have to
/// guess the password against it, at the same cost the vault charges.
pub fn lock_credentials(password: &str) -> (String, String) {
    use ring::rand;
    let mut salt = [0u8; 16];
    if ring::rand::SecureRandom::fill(&rand::SystemRandom::new(), &mut salt).is_err() {
        // A random salt failing is a broken system; a fixed one still beats
        // storing nothing.
        salt = [0x5a; 16];
    }
    (hex_encode(&salt), lock_hash(password, &salt))
}

/// Whether the screen lock could ever be opened.
///
/// A hash with a salt that will not decode is a lock with no key: it would
/// refuse every password, so the screen could never be left again. The idle
/// timer asks this rather than only checking the hash, so a hand-edited or
/// truncated `config.toml` makes the lock stay off instead of trapping the
/// user behind a dialog nothing satisfies.
pub fn lock_configured(config: &Config) -> bool {
    config.lock_password_hash.len() == 64
        && config.lock_password_hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        && hex_decode(&config.lock_password_salt).is_some_and(|salt| salt.len() == 16)
}

/// Whether `password` is the one this configuration was locked with.
pub fn lock_accepts(config: &Config, password: &str) -> bool {
    if !lock_configured(config) {
        return false;
    }
    let Some(salt) = hex_decode(&config.lock_password_salt) else {
        return false;
    };
    use subtle::ConstantTimeEq;
    let actual = lock_hash(password, &salt).to_ascii_lowercase();
    let expected = config.lock_password_hash.to_ascii_lowercase();
    bool::from(actual.as_bytes().ct_eq(expected.as_bytes()))
}

/// PBKDF2-HMAC-SHA256 of `password`, as hex.
fn lock_hash(password: &str, salt: &[u8]) -> String {
    use ring::pbkdf2;
    use std::num::NonZeroU32;
    let mut bytes = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        // The same work factor the session vault uses. A screen lock is worth
        // as much as the file it guards, and this costs a fraction of a second
        // once, at unlock.
        NonZeroU32::new(600_000).unwrap(),
        salt,
        password.as_bytes(),
        &mut bytes,
    );
    hex_encode(&bytes)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

/// Make sure the storage directory exists.
pub fn ensure_store_dir() -> Result<PathBuf> {
    let dir = store_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

// ---------------------------------------------------------------------------
// Session model
// ---------------------------------------------------------------------------

/// Protocol of a saved session.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Ssh,
    Sftp,
    Scp,
    Local,
}

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Ssh => "SSH",
            Protocol::Sftp => "SFTP",
            Protocol::Scp => "SCP",
            Protocol::Local => "LOCAL",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Protocol::Ssh => "\u{1f5a5}",
            Protocol::Sftp => "\u{1f4c1}",
            Protocol::Scp => "\u{1f4e4}",
            Protocol::Local => "\u{25b6}",
        }
    }

    /// Protocols that need an SSH connection.
    pub fn is_remote(self) -> bool {
        !matches!(self, Protocol::Local)
    }
}

/// Direction of an SCP session: fetch a remote file or send a local one.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum ScpDirection {
    #[default]
    Download,
    Upload,
}

/// SSH tunnel flavour: local, remote, or dynamic (SOCKS5).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum TunnelKind {
    #[default]
    Local,
    Remote,
    Dynamic,
}

impl TunnelKind {
    pub fn label(self) -> &'static str {
        match self {
            TunnelKind::Local => "Local (L)",
            TunnelKind::Remote => "Remote (R)",
            TunnelKind::Dynamic => "Dynamic (D)",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Tunnel {
    #[serde(deserialize_with = "de_tunnel_kind")]
    pub kind: TunnelKind,
    pub listen_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

impl Default for Tunnel {
    fn default() -> Self {
        Self {
            kind: TunnelKind::Local,
            listen_port: 8080,
            remote_host: "localhost".into(),
            remote_port: 80,
        }
    }
}

impl Tunnel {
    /// `ssh -L`-style description used in the tunnel list.
    pub fn describe(&self) -> String {
        match self.kind {
            TunnelKind::Local => format!(
                "-L {}:{}:{}",
                self.listen_port, self.remote_host, self.remote_port
            ),
            TunnelKind::Remote => format!(
                "-R {}:{}:{}",
                self.listen_port, self.remote_host, self.remote_port
            ),
            TunnelKind::Dynamic => format!("-D {}", self.listen_port),
        }
    }
}

/// The default for a boolean that only an upgraded file leaves out.
fn yes() -> bool {
    true
}

/// A fresh identity for a bookmark.
pub(crate) fn new_session_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// The fixed interval between SSH keepalive probes.
///
/// This is deliberately not a setting: the only choice is how many unanswered
/// probes are tolerated before the session is dropped. A limit of zero means
/// the interval repeats forever.
pub const KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// A saved session. All fields have defaults so older files keep loading.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Session {
    /// A stable identity, carried in the file.
    ///
    /// Bookmarks used to be identified by their endpoint - host, port, user,
    /// key, protocol - which is not unique: two bookmarks for the same host
    /// (renamed, or one key and one password) matched each other. That was the
    /// root of a password written to a record that would never read it back, an
    /// editor saving into the wrong slot, and a live-dot that lit both entries.
    /// A uuid is generated when a session is created and never changes.
    ///
    /// Files written before this field existed load with an empty id, and
    /// `Store::parse_sessions` fills those in on read. The default must be the
    /// empty string, not a fresh uuid: `parse_sessions` keys the backfill on
    /// emptiness, so a generated-at-deserialize id would leave that branch dead
    /// and give the same bookmark two different ids - one in `sessions.toml`
    /// and one in the `window.toml` copy - which made every restored tab ask
    /// for a password it already had.
    #[serde(default)]
    pub id: String,

    /// Runtime-only gateway mode; never persisted as a reusable connection.
    #[serde(skip)]
    pub jumpserver: bool,
    pub name: String,
    /// Slash separated tree path, e.g. `Clients/Production`.
    pub folder: String,
    #[serde(deserialize_with = "de_protocol")]
    pub protocol: Protocol,

    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Zeroizing<String>,
    /// Whether this bookmark wants its password kept.
    ///
    /// Per-bookmark, because "keep my password" is a decision about one
    /// machine: the editor's checkbox used to be a transient flag, saved only
    /// as a side effect of clearing the password. A user who unticked it still
    /// had the password written back the next time the server asked, which is
    /// not what unticking it means.
    #[serde(default = "yes")]
    pub save_password: bool,

    /// Path to an OpenSSH private key.
    pub private_key: String,
    /// Ask the running ssh-agent / Pageant instead of loading a key file.
    pub use_agent: bool,

    /// Command to run instead of a shell (`ssh host -- command`).
    pub startup_command: String,
    /// Script typed into the terminal right after the shell starts.
    pub startup_script: String,
    /// `TERM` value advertised to the server.
    pub term: String,

    /// Local only: the shell to run, e.g. `bash` or `/bin/zsh -l`.
    ///
    /// Empty means the login shell from `$SHELL`. Kept apart from `term`,
    /// which is the *value* of `$TERM`, not the program to start.
    #[serde(default)]
    pub local_shell: String,

    pub cols: u16,
    pub rows: u16,
    /// Open the SFTP browser next to a newly started terminal.
    pub sftp_panel: bool,
    /// How many unanswered keepalive probes the session tolerates before it is
    /// dropped. Probes are sent every [`KEEPALIVE_INTERVAL`].
    ///
    /// Zero means never: the connection is probed forever and kept however
    /// long the far end stays quiet, which is what a laptop that sleeps or a
    /// link that hiccups needs.
    pub keepalive_max: u32,
    /// The old per-session interval setting, read only so `keepalive = 0`
    /// (which used to turn probing off entirely) can be migrated to the new
    /// "probe forever" rule. It is never written again.
    #[serde(default, rename = "keepalive", skip_serializing)]
    pub legacy_keepalive: Option<u64>,
    /// Automatically start the configured tunnels on connect.
    pub auto_tunnels: bool,
    pub tunnels: Vec<Tunnel>,

    /// Opt-in directory access and command execution from the connected server.
    pub workspace: WorkspaceConfig,

    /// Remote directory for SFTP / SCP sessions.
    pub remote_path: String,
    /// Local directory for SFTP / SCP sessions.
    pub local_path: String,
    #[serde(deserialize_with = "de_scp_direction")]
    pub scp_direction: ScpDirection,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct WorkspaceConfig {
    pub enabled: bool,
    /// Automatically create real server-side FUSE mounts for the mappings.
    pub mount: bool,
    /// Client directories exposed to the server. Older sessions use `root`.
    pub mappings: Vec<WorkspaceMapping>,
    pub root: String,
    /// Zero asks sshd to allocate a free loopback port.
    pub remote_port: u16,
    pub writable: bool,
    pub allow_exec: bool,
}

/// One client directory and its desired path on the server.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct WorkspaceMapping {
    pub local_path: String,
    pub remote_path: String,
}

impl WorkspaceConfig {
    pub fn effective_mappings(&self) -> Vec<WorkspaceMapping> {
        if !self.mappings.is_empty() {
            return self.mappings.clone();
        }
        if self.root.trim().is_empty() {
            return Vec::new();
        }
        vec![WorkspaceMapping {
            local_path: self.root.clone(),
            remote_path: "/workspace".into(),
        }]
    }
}

impl Default for Session {
    /// The field defaults serde uses, spelled out once.
    ///
    /// `#[serde(default = "yes")]` on `save_password` and the derived `Default`
    /// disagreed: a `Session::default()` said no, a `Session` deserialized from
    /// a file without the key said yes. The two only met for a hand-edited
    /// `[[tabs]]` entry with no `session` table, whose restored session would
    /// then silently refuse to keep a password - but one struct should not have
    /// two answers to "what is a blank session".
    ///
    /// Blank means blank: the id is empty, unlike `new`, which mints one. A
    /// default value is not a bookmark and must not look like one to
    /// `is_same_session`.
    fn default() -> Self {
        Self {
            id: String::new(),
            jumpserver: false,
            name: String::new(),
            folder: String::new(),
            protocol: Protocol::Ssh,
            host: String::new(),
            port: 22,
            username: String::new(),
            password: Zeroizing::new(String::new()),
            save_password: true,
            private_key: String::new(),
            use_agent: false,
            startup_command: String::new(),
            startup_script: String::new(),
            term: "xterm-256color".into(),
            local_shell: String::new(),
            cols: 100,
            rows: 30,
            sftp_panel: true,
            keepalive_max: 0,
            legacy_keepalive: None,
            auto_tunnels: false,
            tunnels: Vec::new(),
            workspace: WorkspaceConfig::default(),
            remote_path: String::new(),
            local_path: String::new(),
            scp_direction: ScpDirection::default(),
        }
    }
}

impl Session {
    pub fn new(protocol: Protocol) -> Self {
        Self {
            id: new_session_id(),
            // A new bookmark keeps its password unless the user says otherwise;
            // `Default` is `false` because that is what serde needs for a file
            // written before the field existed, and an upgraded bookmark should
            // not start forgetting what it had.
            save_password: true,
            name: format!("New {} session", protocol.label()),
            protocol,
            port: 22,
            term: "xterm-256color".into(),
            local_shell: String::new(),
            cols: 100,
            rows: 30,
            sftp_panel: true,
            keepalive_max: 0,
            username: std::env::var("USERNAME")
                .or_else(|_| std::env::var("USER"))
                .unwrap_or_default(),
            ..Default::default()
        }
    }

    /// `user@host:port`, used in tabs and dialogs.
    pub fn target(&self) -> String {
        if !self.protocol.is_remote() {
            return "Local terminal".into();
        }
        let host = if self.host.is_empty() {
            "unknown"
        } else {
            &self.host
        };
        if self.port == 22 {
            format!("{}@{}", self.username, host)
        } else {
            format!("{}@{}:{}", self.username, host, self.port)
        }
    }

    pub fn title(&self) -> String {
        if self.name.trim().is_empty() {
            self.target()
        } else {
            self.name.clone()
        }
    }

    /// Folder components, outermost first.
    pub fn folder_parts(&self) -> Vec<&str> {
        self.folder
            .split('/')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect()
    }

    pub fn set_folder_parts(&mut self, parts: &[String]) {
        self.folder = parts.join("/");
    }

    /// How many unanswered keepalive probes the session tolerates.
    ///
    /// Zero means "keep probing forever", which is how the SSH layer reads it
    /// too: it only counts towards a timeout when the limit is non-zero. The
    /// value is passed through rather than reshaped, so the file, the setting
    /// and the transport all mean the same thing.
    pub fn keepalive_max(&self) -> usize {
        if self.legacy_keepalive == Some(0) {
            0
        } else {
            self.keepalive_max as usize
        }
    }

    /// Turn the old "keepalive off" (`keepalive = 0`) into the new permanent
    /// probing. A positive old interval is ignored because the transport now
    /// uses a fixed one.
    pub(crate) fn adopt_legacy_keepalive(&mut self) {
        if self.legacy_keepalive.take() == Some(0) {
            self.keepalive_max = 0;
        }
    }
}

// ---------------------------------------------------------------------------
// Terminal appearance
// ---------------------------------------------------------------------------

/// The look of the whole window, terminal included.
///
/// Four complete looks rather than nine half-configurable ones. A theme used to
/// be only the interface's colours while the terminal read a separate palette,
/// so `theme = "light"` with `palette = "myterm Dark"` drew a white sidebar
/// beside a black terminal. Each variant here fixes its own palette; see
/// [`Theme::palette`].
///
/// The old names are aliases, so a `config.toml` written by an earlier version
/// keeps working: the six themes that were folded into these four map onto the
/// nearest surviving look rather than resetting to the default.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Neutral greys and a blue accent: iTerm2's default, nothing drawing
    /// attention to itself.
    ///
    /// The old `dark` theme was `#1b1b1b` grey-on-grey, so it lands here rather
    /// than on Modern: a user who picked a neutral dark window should not be
    /// handed the navy brand look and a cyan accent on upgrade.
    #[serde(alias = "dark")]
    Plain,

    /// Deep navy with cyan - the colours of the application icon.
    #[serde(
        alias = "midnight",
        alias = "imgo",
        alias = "ImGo",
        alias = "nord",
        alias = "dracula",
        alias = "oled",
        alias = "frostice",
        alias = "frostslate"
    )]
    Modern,

    /// Warm paper and amber ink, after a phosphor terminal.
    Retro,

    /// The light look: tinted paper rather than white.
    ///
    /// The default. A light window next to a light desktop is what most people
    /// expect a desktop application to look like, and the dark look is a click
    /// away for anyone who wants it.
    #[default]
    #[serde(alias = "light", alias = "sepia")]
    Paper,
}

impl Theme {
    /// Whether this theme draws light text on a dark ground.
    ///
    /// The palette and the theme are separate settings, and nothing stopped a
    /// light theme from being paired with a dark palette: a white sidebar
    /// beside a black terminal, which reads as two applications stapled
    /// together. `Config::paired_palette` uses this to keep the two in the
    /// same world.
    pub fn dark(self) -> bool {
        !matches!(self, Theme::Paper)
    }

    /// The built-in palette this look is drawn with.
    ///
    /// Not a preference: a look owns its terminal colours. The separate
    /// `palette` setting survives only so a user can swap the sixteen ANSI
    /// hues *within* the same ground - see [`Config::palette`].
    pub fn default_palette(self) -> &'static str {
        match self {
            Theme::Plain => "Charcoal",
            Theme::Modern => "myterm Dark",
            Theme::Retro => "Retro Amber",
            Theme::Paper => "myterm Light",
        }
    }

    /// A human name for the picker.
    pub fn label(self) -> &'static str {
        match self {
            Theme::Plain => "Plain",
            Theme::Modern => "Modern",
            Theme::Retro => "Retro",
            Theme::Paper => "Paper",
        }
    }
}

/// A 16 colour ANSI palette plus the terminal defaults.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Palette {
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub cursor: [u8; 3],
    pub selection: [u8; 3],
    pub ansi: [[u8; 3]; 16],
}

impl Default for Palette {
    fn default() -> Self {
        Self::preset("myterm Dark")
    }
}

impl Palette {
    /// The built-in palettes. An unknown name falls back to [`Palette::default`].
    pub fn preset(name: &str) -> Palette {
        // Tango, for the light ground: hues that have to stay legible on
        // white, and which the default palette below borrows only the shape of.
        let base: [[u8; 3]; 16] = [
            [0x2e, 0x34, 0x36],
            [0xcc, 0x00, 0x00],
            [0x26, 0xa2, 0x66],
            [0xc4, 0xa0, 0x00],
            [0x34, 0x65, 0xa4],
            [0x75, 0x50, 0x7b],
            [0x06, 0x98, 0x9a],
            [0xd3, 0xd7, 0xcf],
            [0x55, 0x57, 0x53],
            [0xef, 0x29, 0x29],
            [0x4e, 0x9a, 0x06],
            [0xc4, 0xa0, 0x00],
            [0x72, 0x9f, 0xcf],
            [0xad, 0x7f, 0xa8],
            [0x34, 0xe2, 0xe2],
            [0xee, 0xee, 0xec],
        ];
        match name {
            "Classic" => Palette {
                foreground: [0xec, 0xec, 0xec],
                background: [0x1e, 0x1e, 0x1e],
                cursor: [0xec, 0xec, 0xec],
                selection: [0x2f, 0x46, 0x5c],
                ansi: [
                    [0, 0, 0],
                    [205, 0, 0],
                    [96, 255, 96],
                    [255, 255, 0],
                    [92, 92, 255],
                    [255, 0, 255],
                    [54, 255, 255],
                    [236, 236, 236],
                    [127, 127, 127],
                    [255, 0, 0],
                    [96, 255, 96],
                    [255, 255, 0],
                    [92, 92, 255],
                    [255, 0, 255],
                    [54, 255, 255],
                    [255, 255, 255],
                ],
            },
            "Xterm" => Palette {
                foreground: [0xc0, 0xc0, 0xc0],
                background: [0x00, 0x00, 0x00],
                cursor: [0xc0, 0xc0, 0xc0],
                selection: [0x34, 0x65, 0xa4],
                ansi: [
                    [0, 0, 0],
                    [205, 0, 0],
                    [0, 205, 0],
                    [205, 205, 0],
                    [0, 0, 238],
                    [205, 0, 205],
                    [0, 205, 205],
                    [229, 229, 229],
                    [127, 127, 127],
                    [255, 0, 0],
                    [0, 255, 0],
                    [255, 255, 0],
                    [92, 92, 255],
                    [255, 0, 255],
                    [0, 255, 255],
                    [255, 255, 255],
                ],
            },
            "myterm Light" => Palette {
                foreground: [0x00, 0x00, 0x00],
                background: [0xff, 0xff, 0xff],
                cursor: [0x00, 0x00, 0x00],
                selection: [0xb3, 0xd7, 0xf7],
                ansi: base,
            },
            // The neutral charcoal of a classic Windows console: a flat grey
            // ground and a near-white ink, which is what makes a wall of small
            // Latin text read as crisp rather than as a tint. The hues are the
            // ones a dark ground wants, with the brights held clear of the
            // normals so a bold prompt still stands out from a plain one.
            "Charcoal" => Palette {
                foreground: [0xec, 0xec, 0xec],
                background: [0x1c, 0x1c, 0x1c],
                cursor: [0xd0, 0xd0, 0xd0],
                selection: [0x2f, 0x46, 0x5c],
                ansi: [
                    [0x28, 0x2c, 0x34],
                    [0xe0, 0x6c, 0x75],
                    [0x98, 0xc3, 0x79],
                    [0xe5, 0xc0, 0x7b],
                    [0x61, 0xaf, 0xef],
                    [0xc6, 0x78, 0xdd],
                    [0x56, 0xb6, 0xc2],
                    [0xdc, 0xdf, 0xe4],
                    [0x5c, 0x63, 0x70],
                    [0xff, 0x7f, 0x89],
                    [0xa5, 0xd6, 0x8a],
                    [0xf0, 0xcf, 0x8a],
                    [0x7c, 0xbc, 0xfc],
                    [0xd7, 0x9a, 0xe8],
                    [0x4b, 0xc8, 0xdc],
                    [0xff, 0xff, 0xff],
                ],
            },
            // Amber on warm black: a phosphor terminal seen through dust.
            // The sixteen hues are pulled toward amber so an `ls --color` still
            // reads as red/green/blue, but everything unlit is the same warm
            // brown, which is what makes it feel like hardware rather than
            // like a dark theme with a filter over it.
            "Retro Amber" => Palette {
                foreground: [0xe8, 0xc8, 0x84],
                background: [0x0d, 0x0b, 0x07],
                cursor: [0xf0, 0xa8, 0x30],
                selection: [0x3a, 0x2a, 0x12],
                ansi: [
                    [0x2a, 0x22, 0x18],
                    [0xc0, 0x4a, 0x30],
                    [0x8a, 0x9a, 0x40],
                    [0xd0, 0x92, 0x28],
                    [0x6a, 0x7a, 0x9a],
                    [0xa0, 0x70, 0x80],
                    [0x7a, 0x9a, 0x90],
                    [0xc8, 0xb0, 0x88],
                    [0x4a, 0x3c, 0x2c],
                    [0xe0, 0x6a, 0x4a],
                    [0xa8, 0xba, 0x58],
                    [0xf0, 0xb0, 0x40],
                    [0x8a, 0x9a, 0xba],
                    [0xc0, 0x8a, 0x9a],
                    [0x96, 0xba, 0xac],
                    [0xf4, 0xe2, 0xb8],
                ],
            },
            // The default, and the one the interface is dressed with: the
            // terminal the cat is curled around, cut out of the same navy as
            // the tile it sleeps on - `(10, 19, 33)` to `(19, 36, 61)` across
            // the glass. The ink is the `SSH` of the prompt, a cool white
            // rather than the warm grey a charcoal ground wants.
            //
            // Only the colours the picture has an opinion about move: the two
            // greys that stand in for the ground, and the blue and cyan that
            // are the glow on the tile's rim and the prompt itself. Red, green,
            // yellow, magenta stay Tango, because a `ls --color` or a vim
            // scheme out there means something, and repainting it to match a
            // logo would be the icon telling the server what to say.
            _ => Palette {
                foreground: [0xd7, 0xe0, 0xe8],
                background: [0x0d, 0x15, 0x20],
                cursor: [0x25, 0xc7, 0xf6],
                selection: [0x12, 0x45, 0x6a],
                ansi: [
                    [0x1e, 0x2b, 0x3a],
                    [0xcc, 0x00, 0x00],
                    [0x26, 0xa2, 0x66],
                    [0xc4, 0xa0, 0x00],
                    [0x2e, 0x6f, 0xbe],
                    [0x75, 0x50, 0x7b],
                    [0x1f, 0xb6, 0xd8],
                    [0xd3, 0xdb, 0xe2],
                    [0x55, 0x67, 0x7c],
                    [0xef, 0x29, 0x29],
                    [0x4e, 0x9a, 0x06],
                    [0xc4, 0xa0, 0x00],
                    [0x6f, 0xa8, 0xe8],
                    [0xad, 0x7f, 0xa8],
                    [0x4a, 0xe6, 0xf7],
                    [0xf2, 0xf6, 0xf9],
                ],
            },
        }
    }

    pub fn names() -> [&'static str; 6] {
        [
            "myterm Dark",
            "Charcoal",
            "Retro Amber",
            "Classic",
            "myterm Light",
            "Xterm",
        ]
    }

    /// Whether this palette is meant for a dark ground.
    ///
    /// Judged by the background's perceived brightness rather than by the
    /// preset's name, so a user-defined palette answers correctly too.
    pub fn is_dark(&self) -> bool {
        let [r, g, b] = self.background;
        // Rec. 601 luma; anything under half is a ground light text sits on.
        (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) < 128.0
    }

    /// Whether this palette belongs with a theme of the given brightness.
    pub fn suits(&self, theme: Theme) -> bool {
        self.is_dark() == theme.dark()
    }
}

// ---------------------------------------------------------------------------
// Application settings
// ---------------------------------------------------------------------------

fn default_sftp_width() -> f32 {
    380.0
}

fn default_browser_name_width() -> f32 {
    260.0
}

fn default_browser_size_width() -> f32 {
    78.0
}

/// The columns the file browser shows unless the user changes them.
fn default_browser_columns() -> Vec<String> {
    BrowserColumn::ALL[..3]
        .iter()
        .map(|column| column.id().to_string())
        .collect()
}

fn default_tab_side_width() -> f32 {
    168.0
}

/// Where the open-tab strip lives.
///
/// A horizontal strip costs one full row of terminal height on every window,
/// and its tabs have to share that row. A vertical strip trades width for
/// height instead, which suits a tall window or a narrow screen.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum TabBarPosition {
    /// Across the top, under the caption - the original layout.
    #[default]
    #[serde(alias = "Top", alias = "TOP", alias = "above", alias = "horizontal")]
    Top,
    /// A column of tab rows beside the session list.
    #[serde(alias = "Side", alias = "SIDE", alias = "vertical", alias = "left")]
    Side,
}

/// One selectable column in the two file panes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BrowserColumn {
    Name,
    Size,
    Modified,
    Permissions,
    Owner,
    Group,
}

impl BrowserColumn {
    /// In the order the table draws them. Name is always first and always on.
    pub const ALL: [BrowserColumn; 6] = [
        BrowserColumn::Name,
        BrowserColumn::Size,
        BrowserColumn::Modified,
        BrowserColumn::Permissions,
        BrowserColumn::Owner,
        BrowserColumn::Group,
    ];

    pub fn id(self) -> &'static str {
        match self {
            BrowserColumn::Name => "name",
            BrowserColumn::Size => "size",
            BrowserColumn::Modified => "modified",
            BrowserColumn::Permissions => "permissions",
            BrowserColumn::Owner => "owner",
            BrowserColumn::Group => "group",
        }
    }

    /// The English label, which is also the translation key.
    pub fn label(self) -> &'static str {
        match self {
            BrowserColumn::Name => "Name",
            BrowserColumn::Size => "Size",
            BrowserColumn::Modified => "Modified",
            BrowserColumn::Permissions => "Permissions",
            BrowserColumn::Owner => "Owner",
            BrowserColumn::Group => "Group",
        }
    }

    pub fn from_id(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "name" => Some(Self::Name),
            "size" => Some(Self::Size),
            "modified" | "time" | "mtime" => Some(Self::Modified),
            "permissions" | "mode" => Some(Self::Permissions),
            "owner" | "user" => Some(Self::Owner),
            "group" => Some(Self::Group),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    /// `"auto"`, `"en"` or `"zh"`.
    pub language: String,
    #[serde(deserialize_with = "de_theme")]
    pub theme: Theme,
    pub palette: String,
    pub font_family: String,
    pub font_size: f32,
    /// Row height as a multiple of the text box. Ideographs fill that box from
    /// edge to edge, so the extra air is what keeps a page of Chinese from
    /// reading as one solid band.
    pub line_spacing: f32,
    /// How many lines of output each view keeps behind the screen.
    ///
    /// A line is 32 bytes per cell, so 20,000 lines at 80 columns is about
    /// 51 MB, and the effective count is reduced for wider windows by a
    /// 64 MB-per-view budget. Nothing is written to disk: closing the tab
    /// frees it, and the export command is how a session is kept.
    pub scrollback: usize,
    pub cursor_blink: bool,
    pub blink_ms: u64,
    pub audible_bell: bool,
    pub copy_on_select: bool,
    /// Right-click pastes instead of opening the context menu; Shift+right
    /// still opens the menu. The old name stored the same idea for an
    /// AltGr-click, so a file from an older build keeps its answer.
    #[serde(alias = "alt_gr_click_menu")]
    pub right_click_paste: bool,
    #[serde(deserialize_with = "de_protocol")]
    pub default_protocol: Protocol,
    pub default_port: u16,
    pub default_username: String,
    pub default_cols: u16,
    pub default_rows: u16,
    pub default_term: String,
    /// Unanswered keepalive probes a new session tolerates; 0 means probe
    /// forever and never give up.
    pub default_keepalive_max: u32,
    /// The old default interval setting, read only so `default_keepalive = 0`
    /// (probing off) migrates to "probe forever". Never written again.
    #[serde(default, rename = "default_keepalive", skip_serializing)]
    pub legacy_default_keepalive: Option<u64>,
    /// Minutes of no input before the window locks; 0 disables locking.
    ///
    /// Locking hides the sessions behind a password prompt without touching a
    /// single connection: the tabs, the scrollback and the SSH sessions all
    /// stay exactly as they were, and unlocking returns to them. It guards the
    /// screen, not the network.
    pub lock_after_minutes: u64,
    /// The password that unlocks the screen, hashed.
    ///
    /// Never the password itself: this is a derived key, so a copy of
    /// `config.toml` does not hand anyone the screen or the sessions behind it.
    pub lock_password_hash: String,
    /// Salt for the hash above, so two machines with the same password do not
    /// share a digest.
    pub lock_password_salt: String,
    pub open_sftp_panel: bool,
    /// New browser panes start in follow-the-terminal mode.
    pub sftp_follow_cwd: bool,
    /// The session sidebar docks on the right instead of the left.
    pub sidebar_on_right: bool,
    /// The SFTP browser docks on the left of the terminal instead of the right.
    pub sftp_on_left: bool,
    pub show_sidebar: bool,
    /// Kept so an existing `config.toml` still loads: the toolbar this once
    /// hid no longer exists, and everything it held is in the menu bar.
    #[serde(default)]
    pub show_toolbar: bool,
    pub show_statusbar: bool,
    /// Live server statistics in the status bar.
    pub show_server_monitor: bool,
    pub sidebar_width: f32,
    /// Where the open-tab strip is drawn.
    #[serde(deserialize_with = "de_tab_bar_position")]
    pub tab_bar_position: TabBarPosition,
    /// Width of the vertical tab strip, when `tab_bar_position` is `Side`.
    #[serde(default = "default_tab_side_width")]
    pub tab_side_width: f32,
    /// Which edge the vertical tab strip is on.
    ///
    /// Its own setting rather than following the session list: the list can be
    /// hidden, and while the strip followed it the only control that moved it
    /// lived inside the list - hiding the list took the control away and the
    /// strip could not be moved at all.
    pub tab_side_on_right: bool,
    /// Collapse the side tab strip to an icon rail until the pointer enters it.
    #[serde(default)]
    pub tab_side_auto_collapse: bool,
    /// Which column each file pane is ordered by, as `"name"`, `"size"` or
    /// `"modified"`, and whether that order is descending.
    ///
    /// Two separate strings rather than an enum in the file: a hand-edited
    /// value that does not parse must not throw the whole config away.
    #[serde(default)]
    pub browser_sort_remote: String,
    #[serde(default)]
    pub browser_sort_local: String,
    #[serde(default)]
    pub browser_sort_remote_desc: bool,
    #[serde(default)]
    pub browser_sort_local_desc: bool,
    /// Width of the name column in the file browser.
    #[serde(default = "default_browser_name_width")]
    pub browser_name_width: f32,
    /// Width of the size column in the file browser.
    #[serde(default = "default_browser_size_width")]
    pub browser_size_width: f32,
    /// The columns shown by both file panes, as `"name"`, `"size"`,
    /// `"modified"`, `"permissions"`, `"owner"` and `"group"`.
    ///
    /// Kept as strings rather than an enum so one unknown word cannot make the
    /// whole config fall back to defaults. `browser_column_kinds` repairs it.
    #[serde(default = "default_browser_columns")]
    pub browser_columns: Vec<String>,
    /// Width of the file browser docked to the right of a terminal.
    /// `sftp_height` is the old name from when the panel sat at the bottom.
    #[serde(alias = "sftp_height", default = "default_sftp_width")]
    pub sftp_width: f32,
    pub confirm_close: bool,
    /// Reopen the tabs that were on screen when the program last closed.
    /// They come back idle and connect when asked, never on their own.
    pub restore_tabs: bool,
    /// Offer matching commands from the history as the user types.
    ///
    /// Only the list is affected: the history is still recorded when this is
    /// off, so turning it back on brings the whole list back.
    pub history_suggest: bool,
    /// Let the window use the desktop input method (XIM) at all.
    ///
    /// On by default, because losing Chinese input is a serious regression.
    /// The escape hatch exists because XIM is the one part of the X stack that
    /// can block this process with no timeout and no way out: when the input
    /// method wedges, `XOpenIM` / `XSetICValues` never return, the window never
    /// paints, and every other application talking to that input method wedges
    /// with it. Turning it off leaves plain keyboard input working.
    #[serde(default = "yes")]
    pub use_input_method: bool,
    /// Shortcut overrides: command id (e.g. `split-right`) to a chord such as
    /// `Ctrl+Shift+K`. An empty string unbinds the command. Anything absent
    /// keeps its default, so this starts empty and stays small.
    pub shortcuts: std::collections::BTreeMap<String, String>,
    pub store_passwords: bool,
    /// Whether the user has answered the optional session encryption prompt.
    pub session_encryption_prompted: bool,
    pub window_width: f32,
    pub window_height: f32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: "auto".into(),
            theme: Theme::default(),
            palette: Theme::default().default_palette().into(),
            // Use the platform's standard monospace face, with grid and CJK
            // fallbacks installed separately by the terminal renderer.
            font_family: if cfg!(target_os = "windows") {
                "Consolas"
            } else if cfg!(target_os = "macos") {
                "Menlo"
            } else {
                "DejaVu Sans Mono"
            }
            .into(),
            font_size: 14.0,
            line_spacing: 1.15,
            scrollback: 20_000,
            cursor_blink: true,
            blink_ms: 500,
            audible_bell: false,
            copy_on_select: true,
            right_click_paste: false,
            default_protocol: Protocol::Ssh,
            default_port: 22,
            default_username: std::env::var("USERNAME")
                .or_else(|_| std::env::var("USER"))
                .unwrap_or_default(),
            default_cols: 100,
            default_rows: 30,
            default_term: "xterm-256color".into(),
            default_keepalive_max: 0,
            legacy_default_keepalive: None,
            lock_after_minutes: 0,
            lock_password_hash: String::new(),
            lock_password_salt: String::new(),
            open_sftp_panel: true,
            sftp_follow_cwd: false,
            sidebar_on_right: false,
            sftp_on_left: false,
            show_sidebar: true,
            show_toolbar: true,
            show_statusbar: true,
            show_server_monitor: true,
            sidebar_width: 250.0,
            tab_bar_position: TabBarPosition::default(),
            tab_side_width: default_tab_side_width(),
            tab_side_on_right: false,
            tab_side_auto_collapse: false,
            browser_sort_remote: String::new(),
            browser_sort_local: String::new(),
            browser_sort_remote_desc: false,
            browser_sort_local_desc: false,
            browser_name_width: default_browser_name_width(),
            browser_size_width: default_browser_size_width(),
            browser_columns: default_browser_columns(),
            sftp_width: default_sftp_width(),
            confirm_close: true,
            restore_tabs: true,
            history_suggest: true,
            use_input_method: true,
            shortcuts: std::collections::BTreeMap::new(),
            store_passwords: true,
            session_encryption_prompted: false,
            window_width: 1200.0,
            window_height: 760.0,
        }
    }
}

impl Config {
    /// The configured columns, repaired for a hand-edited file: Name always
    /// exists, duplicates and unknown words are dropped, and Name comes first.
    pub fn browser_column_kinds(&self) -> Vec<BrowserColumn> {
        let mut out = Vec::new();
        for word in &self.browser_columns {
            let Some(column) = BrowserColumn::from_id(word) else { continue };
            if !out.contains(&column) {
                out.push(column);
            }
        }
        if out.is_empty() {
            return default_browser_columns()
                .iter()
                .filter_map(|word| BrowserColumn::from_id(word))
                .collect();
        }
        if let Some(index) = out.iter().position(|column| *column == BrowserColumn::Name) {
            out.remove(index);
        }
        out.insert(0, BrowserColumn::Name);
        out
    }

    /// Store a selection in the table's canonical order. Name is always kept.
    pub fn set_browser_columns(&mut self, columns: &[BrowserColumn]) {
        let mut out = vec![BrowserColumn::Name];
        for column in BrowserColumn::ALL {
            if column != BrowserColumn::Name && columns.contains(&column) {
                out.push(column);
            }
        }
        self.browser_columns = out.iter().map(|column| column.id().to_string()).collect();
    }
    /// Read window preferences without opening or unlocking the session file.
    ///
    /// The backup is consulted too: a corrupt live file must not make the
    /// window open at the default size and palette when a good copy exists.
    pub fn load() -> Self {
        let dir = store_dir();
        let mut config: Config = read_toml_result(&dir.join("config.toml"))
            .ok()
            .flatten()
            .or_else(|| read_toml_result(&dir.join("config.toml.bak")).ok().flatten())
            .unwrap_or_default();
        config.adopt_legacy_keepalive();
        config
    }

    /// The terminal palette to draw with, corrected to suit the theme.
    ///
    /// Theme and palette are separate settings, so a light theme could be
    /// paired with a dark palette - a white sidebar beside a black terminal.
    /// Rather than forbid that combination (a user may want it), the palette
    /// is swapped for the theme's own when the two disagree: the interface
    /// stays coherent, and the chosen palette takes effect again as soon as a
    /// matching theme is picked.
    pub fn palette(&self) -> Palette {
        let chosen = Palette::preset(&self.palette);
        if chosen.suits(self.theme) {
            chosen
        } else {
            Palette::preset(self.theme.default_palette())
        }
    }

    /// Whether the configured palette had to be overridden to match the theme.
    pub fn palette_was_overridden(&self) -> bool {
        !Palette::preset(&self.palette).suits(self.theme)
    }


    /// Turn the old global "keepalive off" default into permanent probing.
    pub(crate) fn adopt_legacy_keepalive(&mut self) {
        if self.legacy_default_keepalive.take() == Some(0) {
            self.default_keepalive_max = 0;
        }
    }

    /// Prefill a brand new session from the defaults.
    pub fn new_session(&self, protocol: Protocol) -> Session {
        let mut s = Session::new(protocol);
        s.port = self.default_port;
        s.username = self.default_username.clone();
        s.cols = self.default_cols;
        s.rows = self.default_rows;
        s.term = self.default_term.clone();
        s.keepalive_max = if self.legacy_default_keepalive == Some(0) {
            0
        } else {
            self.default_keepalive_max
        };
        s.sftp_panel = self.open_sftp_panel;
        s
    }
}

// ---------------------------------------------------------------------------
// On-disk store
// ---------------------------------------------------------------------------

/// Why the live config was not used as-is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigErrorKind {
    /// A valid `.bak` was found and loaded; saving is allowed.
    Recovered,
    /// No valid backup was found; the live file must not be overwritten.
    Unavailable,
}

/// Everything we persist, with load/save helpers.
pub struct Store {
    pub config: Config,
    pub sessions: Vec<Session>,
    /// Folders that exist without a session in them.
    pub folders: Vec<String>,
    config_path: PathBuf,
    sessions_path: PathBuf,
    access: SessionsAccess,
    pub session_error: Option<String>,
    /// Why `config.toml` was not used as-is, if anything.
    pub config_error: Option<ConfigErrorKind>,
    /// Set when the original config could not be read and no good backup
    /// exists. Settings then live for this run only; writing defaults back
    /// would destroy the very file the user needs to repair.
    config_write_blocked: bool,
    /// A window that does not own the settings lock (JumpServer or a failed
    /// lock) must read the bookmarks but never write this profile.
    session_write_blocked: bool,
    /// The on-disk session file changed while a vault transition was being
    /// prepared. No later save may use the old in-memory key/format.
    session_conflict: bool,
    /// The bytes this Store is known to correspond to.
    session_baseline: SessionBaseline,
    /// The last encryption change replaced the session file before a later
    /// step failed. The new password is already effective.
    encryption_committed: bool,
    /// Sessions are encrypted with a history key, but the history file still
    /// needs the rotating seal. A retry must not skip it just because the key
    /// is unchanged.
    history_migration_pending: bool,
    /// The old history key needed to finish that migration after the dialog
    /// (or the process) has moved on. `Some(None)` means the old file was
    /// plaintext.
    history_migration_old: Option<Option<vault::Key>>,
    /// The session change was committed but config.toml still needs the
    /// "prompted" flag written.
    encryption_config_pending: bool,
    legacy_sessions: bool,
    /// Random key for the command-history file, wrapped by the session vault.
    ///
    /// Keeping it stable across password changes means the history file does
    /// not have to be rewritten when the vault password changes; only this
    /// field inside the encrypted session payload changes.
    history_key: Option<vault::Key>,
}

enum SessionsAccess {
    Plain,
    Locked,
    Unavailable,
    Encrypted(vault::Key),
}

/// Decrypted session data prepared off the UI thread.
pub(crate) struct UnlockedSessions {
    key: vault::Key,
    sessions: Vec<Session>,
    folders: Vec<String>,
    history_key: Option<vault::Key>,
    /// The exact encrypted file this unlock read, so an answer cannot install
    /// a snapshot that was replaced while the KDF ran.
    source: Vec<u8>,
}

/// The session-file bytes this Store was loaded from, unlocked, or last
/// submitted. A transition compares against this, not just against a snapshot
/// taken after the KDF started.
#[derive(Clone, Debug)]
pub(crate) enum SessionBaseline {
    Missing,
    Bytes(Vec<u8>),
    Unknown,
}

/// What was on disk when an encryption change started.
enum PreparedSource {
    Missing,
    Bytes(Vec<u8>),
    /// The file's format no longer matches the in-memory Store. This is not a
    /// password error; no write may use the old state.
    Conflict(&'static str),
}

/// Keys and a snapshot prepared off the UI thread.
pub(crate) struct EncryptionPrepared {
    new_key: Option<vault::Key>,
    target_encrypted: bool,
    source: PreparedSource,
}

impl Default for Store {
    fn default() -> Self {
        Self::load()
    }
}

impl Store {
    /// Load from disk, falling back to sane defaults on any error.
    pub fn load() -> Self {
        Self::load_inner(&store_dir(), true)
    }

    /// Load the profile without any startup write.
    ///
    /// A JumpServer or lock-fallback window must not even queue the config
    /// backup: it may hold an old snapshot of a profile owned by another
    /// window.
    pub fn load_read_only() -> Self {
        Self::load_inner(&store_dir(), false)
    }

    pub(crate) fn directory(&self) -> &Path {
        self.config_path.parent().expect("config path has a parent")
    }

    pub(crate) fn sessions_file(&self) -> &Path {
        &self.sessions_path
    }

    /// The persistence writer refused to overwrite a file that changed.
    pub(crate) fn note_write_conflict(&mut self) {
        self.flag_session_conflict(
            "a session file changed on disk; restart myterm to reload it",
        );
    }

    fn disk_matches_baseline(&self) -> std::io::Result<bool> {
        let expected = match crate::persist::last_written(&self.sessions_path) {
            Some(crate::persist::Expected::Bytes(bytes)) => {
                SessionBaseline::Bytes(bytes)
            }
            Some(crate::persist::Expected::Missing) => SessionBaseline::Missing,
            Some(crate::persist::Expected::Unknown) => SessionBaseline::Unknown,
            None => self.session_baseline.clone(),
        };
        match expected {
            SessionBaseline::Unknown => Ok(false),
            SessionBaseline::Missing => match std::fs::symlink_metadata(&self.sessions_path) {
                Ok(_) => Ok(false),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
                Err(err) => Err(err),
            },
            SessionBaseline::Bytes(bytes) => match std::fs::read(&self.sessions_path) {
                Ok(actual) => Ok(actual == bytes),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(err) => Err(err),
            },
        }
    }

    /// Snapshot the source generation for a worker-side encryption prepare.
    pub(crate) fn session_baseline(&self) -> SessionBaseline {
        self.session_baseline.clone()
    }

    /// Re-queue the known-good settings copy after its write failed.
    pub(crate) fn retry_config_backup(&self) -> bool {
        if self.config_write_blocked {
            return false;
        }
        let backup = self
            .config_path
            .with_file_name("config.toml.bak");
        keep_config_backup(&self.config_path, &backup)
    }

    /// Whether settings may be written back to `config.toml` this run.
    pub fn config_writable(&self) -> bool {
        !self.config_write_blocked
    }

    /// Make this window observe the profile without ever writing it.
    ///
    /// A JumpServer launch is exempt from the single-instance lock, and a
    /// launch that could not take the lock still opens a window. Both may hold
    /// an old snapshot; letting either save can undo a vault migration made by
    /// the real owner.
    pub fn make_read_only(&mut self) {
        self.config_write_blocked = true;
        self.session_write_blocked = true;
    }

    pub fn is_read_only(&self) -> bool {
        self.session_write_blocked
    }

    /// Whether an external change left the in-memory vault unsafe to write.
    pub fn sessions_conflicted(&self) -> bool {
        self.session_conflict
    }

    fn flag_session_conflict(&mut self, reason: &str) {
        self.session_conflict = true;
        self.session_error = Some(reason.to_string());
        log::warn!("freezing session writes: {reason}");
    }

    /// Whether a failed `set_encryption` still committed the new session file.
    pub(crate) fn encryption_committed(&self) -> bool {
        self.encryption_committed
    }

    /// Translate the config problem after the UI language is known.
    ///
    /// `Store::load` runs before `i18n::set`, so storing a translated string
    /// there froze the message in English for the whole Chinese run.
    pub fn config_error_text(&self) -> Option<String> {
        self.config_error.map(|kind| match kind {
            ConfigErrorKind::Recovered => t!(
                "config.toml was damaged; the last good settings were loaded from config.toml.bak."
            ).to_string(),
            ConfigErrorKind::Unavailable => t!(
                "config.toml could not be read and no good backup exists; settings are temporary and the file will not be overwritten."
            ).to_string(),
        })
    }

    /// Fill in the saved password for a session that has none.
    ///
    /// The window layout is plain text on disk, so it never carries a
    /// password; a tab restored from it comes back empty, and Connect would ask
    /// for something the user already saved. The credential lives here, in
    /// `sessions.toml`, which can be encrypted - this is the lookup that puts
    /// the two back together, matching host, port, user, key and protocol so a
    /// different machine never lends its password.
    /// Whether two sessions are the same bookmark: by id, and nothing else.
    ///
    /// Matching on the endpoint was the source of a family of bugs, because an
    /// endpoint is not unique - two bookmarks for the same host differ only in
    /// name, and a key bookmark and a password bookmark for one host are two
    /// ways in. The id is the identity; the endpoint is only a description.
    pub fn is_same_session(saved: &Session, want: &Session) -> bool {
        !saved.jumpserver && !want.jumpserver && saved.id == want.id
    }

    /// The saved bookmark a restored layout entry was made from.
    ///
    /// The layout carries a whole copy of the session so that a tab whose
    /// bookmark was never saved still comes back. Its `id` is only a copy, and
    /// 0.10.0 wrote it from a *different* deserialize-time uuid than the
    /// sessions file used, so the two never matched and the password lookup ran
    /// against an id no bookmark had. Resolving here - by id first, then by
    /// endpoint - lets a restore adopt the store's identity, after which the
    /// tab reads the password it already has and writes back to the right
    /// record. Only the identity is taken here; whether a password may be
    /// written still goes through `password_slot`.
    pub fn resolve_restored(&self, layout: &Session) -> Option<&Session> {
        if let Some(found) = self
            .sessions
            .iter()
            .find(|saved| Self::is_same_session(saved, layout))
        {
            return Some(found);
        }
        // Old layouts can lack a matching id. The endpoint usually identifies
        // one bookmark, but copies can share it and keep different passwords.
        let candidates = self.sessions.iter().filter(|saved| {
            !saved.jumpserver
                && !layout.jumpserver
                && saved.protocol == layout.protocol
                && saved.host == layout.host
                && saved.port == layout.port
                && saved.username == layout.username
                && saved.private_key == layout.private_key
                && saved.use_agent == layout.use_agent
        });
        let mut candidates = candidates.peekable();
        let first = candidates.next()?;
        if candidates.peek().is_none() {
            return Some(first);
        }
        // Only adopt an identity when the layout singles out one copy.
        let mut named = std::iter::once(first)
            .chain(candidates)
            .filter(|saved| saved.name == layout.name && saved.folder == layout.folder);
        let found = named.next()?;
        named.next().is_none().then_some(found)
    }

    pub fn saved_password(&self, want: &Session) -> Option<String> {
        // The first matching session with a password, not "the first matching
        // session, whose password might be empty".
        //
        // `find(endpoint).map(password).filter(non_empty)` returned `None` when
        // the first of two identically-pointed bookmarks happened to be the one
        // without a password, so the user was asked every launch while the
        // password sat in the file.
        self.sessions
            .iter()
            .filter(|saved| Self::is_same_session(saved, want))
            .map(|saved| saved.password.as_str())
            .find(|password| !password.is_empty())
            .map(str::to_string)
    }

    /// The index of the bookmark a password typed for `want` belongs to.
    pub fn password_slot(&self, want: &Session) -> Option<usize> {
        if let Some(index) = self
            .sessions
            .iter()
            .position(|saved| Self::is_same_session(saved, want))
        {
            return Some(index);
        }
        // A session that is not from the list - one started from the command
        // line - names no bookmark, so there is nowhere to write.
        None
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn load_from(dir: &Path, _recall: bool) -> Self {
        Self::load_inner(dir, true)
    }

    fn load_inner(dir: &Path, writable: bool) -> Self {
        let config_path = dir.join("config.toml");
        let backup_path = dir.join("config.toml.bak");
        let sessions_path = dir.join("sessions.toml");

        let mut config_error = None;
        let mut config_write_blocked = !writable;
        let mut config = match read_toml_result::<Config>(&config_path) {
            Ok(Some(config)) => {
                // Keep a last-known-good copy for the next corrupt edit. The
                // comparison makes this a one-time startup cost, not a write
                // on every launch. A read-only window queues nothing.
                if writable {
                    let _ = keep_config_backup(&config_path, &backup_path);
                }
                config
            }
            Ok(None) => Config::default(),
            Err(err) => {
                let bad_path = dir.join("config.toml.bad");
                if writable {
                    if let Err(copy_err) = std::fs::copy(&config_path, &bad_path) {
                        log::warn!("could not preserve {}: {copy_err}", config_path.display());
                    }
                }
                match read_toml_result::<Config>(&backup_path) {
                    Ok(Some(config)) => {
                        log::warn!("{err}; recovered settings from {}", backup_path.display());
                        config_error = Some(ConfigErrorKind::Recovered);
                        config
                    }
                    _ => {
                        log::warn!("{err}; settings are temporary and will not be written back");
                        config_write_blocked = true;
                        config_error = Some(ConfigErrorKind::Unavailable);
                        Config::default()
                    }
                }
            }
        };
        config.adopt_legacy_keepalive();

        let mut store = Self {
            config,
            sessions: Vec::new(),
            folders: Vec::new(),
            config_path,
            sessions_path,
            access: SessionsAccess::Plain,
            session_error: None,
            config_error,
            config_write_blocked,
            session_write_blocked: !writable,
            session_conflict: false,
            session_baseline: SessionBaseline::Unknown,
            encryption_committed: false,
            history_migration_pending: false,
            history_migration_old: None,
            encryption_config_pending: false,
            legacy_sessions: false,
            history_key: None,
        };
        match std::fs::read(&store.sessions_path) {
            Ok(data) if vault::is_encrypted(&data) => {
                store.session_baseline = SessionBaseline::Bytes(data);
                store.access = SessionsAccess::Locked;
            }
            Ok(data) => match Self::parse_sessions(&data) {
                Ok((sessions, folders, history_key)) => {
                    store.session_baseline = SessionBaseline::Bytes(data);
                    store.sessions = sessions;
                    store.folders = folders;
                    store.history_key = history_key;
                    store.legacy_sessions = true;
                }
                Err(_) => {
                    store.session_baseline = SessionBaseline::Bytes(data);
                    store.access = SessionsAccess::Unavailable;
                    store.session_error =
                        Some("Cannot read sessions.toml; the file will not be overwritten".into());
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                store.session_baseline = SessionBaseline::Missing;
            }
            Err(_) => {
                store.access = SessionsAccess::Unavailable;
                store.session_error =
                    Some("Cannot read sessions.toml; the file will not be overwritten".into());
            }
        }
        if store.sessions_encrypted()
            && !store.config.session_encryption_prompted
            && !store.config_write_blocked
        {
            // Recover the prompt flag if a previous enable committed the
            // session file but failed before writing config.toml.
            store.encryption_config_pending = true;
            store.config.session_encryption_prompted = true;
        }
        if !store.config_write_blocked {
            crate::persist::note_source(
                store.config_path.clone(),
                std::fs::read(&store.config_path).ok(),
            );
        }
        #[cfg(not(test))]
        {
            let baseline = match &store.session_baseline {
                SessionBaseline::Bytes(bytes) => Some(bytes.clone()),
                SessionBaseline::Missing => None,
                SessionBaseline::Unknown => None,
            };
            crate::persist::note_source(store.sessions_path.clone(), baseline);
        }
        store
    }

    /// Write config.toml only if it still matches what this Store read. A
    /// restored/edited config is preserved; the rest of the save may proceed.
    fn write_config_checked(&mut self) -> Result<()> {
        if self.config_write_blocked {
            return Ok(());
        }
        match crate::persist::matches_known(&self.config_path) {
            Some(Ok(false)) => {
                log::warn!("config.toml changed on disk; not overwriting it");
                self.config_write_blocked = true;
                self.config_error = Some(ConfigErrorKind::Unavailable);
                return Ok(());
            }
            Some(Err(err)) => {
                return Err(err).context("checking config.toml before saving");
            }
            _ => {}
        }
        write_toml(&self.config_path, &self.config)
            .with_context(|| format!("writing {}", self.config_path.display()))
    }

    pub fn save(&mut self) -> Result<()> {
        // A direct write must not race a queued snapshot for the same file.
        // The writer checks its own generation, but a stale queued job could
        // otherwise land after this synchronous replacement.
        if !crate::persist::flush(std::time::Duration::from_secs(30)) {
            anyhow::bail!("pending settings writes did not finish; try again");
        }
        self.write_config_checked()?;
        if let Some(bytes) = self.sessions_bytes()? {
            match self.disk_matches_baseline() {
                Ok(true) => {}
                Ok(false) => {
                    self.flag_session_conflict(
                        "sessions.toml changed on disk; restart myterm to reload it",
                    );
                    anyhow::bail!("sessions.toml changed on disk; not overwriting it");
                }
                Err(err) => {
                    return Err(err).context("checking sessions.toml before saving");
                }
            }
            atomic_write(&self.sessions_path, &bytes)?;
            crate::persist::note_written(self.sessions_path.clone(), bytes.clone());
            self.session_baseline = SessionBaseline::Bytes(bytes);
        }
        Ok(())
    }

    /// Queue settings and sessions for the background writer.
    ///
    /// Serialization and encryption stay here, where the key already lives;
    /// only the fsync and rename move off the UI thread. Errors that can be
    /// detected before the write still surface immediately.
    pub fn save_async(&mut self) -> Result<()> {
        if !self.config_write_blocked
            && !crate::persist::submit(
                self.config_path.clone(),
                self.config_bytes()?,
                "settings",
            )
        {
            anyhow::bail!("settings are waiting for a vault change to finish");
        }
        if let Some(bytes) = self.sessions_bytes()? {
            let expected = match &self.session_baseline {
                SessionBaseline::Bytes(bytes) => {
                    crate::persist::Expected::Bytes(bytes.clone())
                }
                SessionBaseline::Missing => crate::persist::Expected::Missing,
                SessionBaseline::Unknown => crate::persist::Expected::Unknown,
            };
            if !crate::persist::submit_checked(
                self.sessions_path.clone(),
                bytes,
                "sessions",
                expected,
            ) {
                anyhow::bail!("the session vault is being changed; try again");
            }
        }
        Ok(())
    }

    fn config_bytes(&self) -> Result<Vec<u8>> {
        Ok(toml::to_string_pretty(&self.config)
            .context("serialising settings")?
            .into_bytes())
    }

    /// The exact bytes to write for the session file, or `None` when this
    /// state must not be written (locked vault, corrupt file, or an empty
    /// database that has never existed).
    fn sessions_bytes(&self) -> Result<Option<Vec<u8>>> {
        if self.session_write_blocked || self.session_conflict {
            return Ok(None);
        }
        let text = match &self.access {
            SessionsAccess::Locked | SessionsAccess::Unavailable => return Ok(None),
            // A history key in a plaintext session file would make the
            // encrypted history readable to anyone who can read this file.
            // This is a last line of defence against a failed migration.
            SessionsAccess::Plain if self.history_key.is_some() => {
                anyhow::bail!("refusing to write a history key in clear text")
            }
            SessionsAccess::Plain
                if self.needs_encryption_prompt()
                    || (self.sessions.is_empty()
                        && self.folders.is_empty()
                        && !self.sessions_path.exists()) =>
            {
                return Ok(None);
            }
            _ => self.session_text()?,
        };
        Ok(Some(match &self.access {
            SessionsAccess::Plain => text.as_bytes().to_vec(),
            SessionsAccess::Encrypted(key) => key.seal(text.as_bytes())?,
            _ => return Ok(None),
        }))
    }

    fn parse_sessions(bytes: &[u8]) -> Result<(Vec<Session>, Vec<String>, Option<vault::Key>)> {
        let text = std::str::from_utf8(bytes).context("Invalid session encoding")?;
        // TOML diagnostics may quote secrets: never return the original parse error.
        toml::from_str::<SessionsFile>(text)
            .map(|f| {
                let mut sessions = f.session;
                // A file written before bookmarks had ids loads with empty
                // ones. They are filled here, once, so the rest of the program
                // can rely on every session having a unique id - and the next
                // save writes them out.
                let mut seen: std::collections::HashSet<String> = Default::default();
                for session in &mut sessions {
                    session.adopt_legacy_keepalive();
                    if session.id.is_empty() || !seen.insert(session.id.clone()) {
                        session.id = new_session_id();
                        seen.insert(session.id.clone());
                    }
                }
                let history_key = f.history_key.as_deref().and_then(|hex| {
                    let key = vault::Key::from_hex(hex);
                    if key.is_none() {
                        log::warn!("ignoring a malformed history key in sessions.toml");
                    }
                    key
                });
                (sessions, f.folder, history_key)
            })
            .map_err(|_| anyhow::anyhow!("Invalid session data"))
    }

    fn session_text(&self) -> Result<Zeroizing<String>> {
        self.session_text_with(self.history_key.as_ref())
    }

    /// Serialize the session payload with an explicit history key.
    ///
    /// A migration must be able to build the candidate bytes before it commits
    /// `access`/`history_key`; writing those fields first was how a failed
    /// history rotation could fall back to a plaintext save.
    fn session_text_with(&self, history_key: Option<&vault::Key>) -> Result<Zeroizing<String>> {
        let mut folders = self.folders.clone();
        // A folder some session names exists whether or not it was ever added
        // by hand, so the file only has to carry the ones nothing names. Kept
        // sorted so the file does not churn between saves.
        //
        // Empty and "/" are dropped on the way out: a hand-edited file can
        // carry them, `folders()` skips them when it reads, and writing them
        // back forever left the file and the tree describing different lists.
        folders.retain(|folder| !folder.trim_matches('/').is_empty());
        folders.sort();
        folders.dedup();
        Ok(Zeroizing::new(toml::to_string_pretty(&SessionsFile {
            session: self
                .sessions
                .iter()
                .filter(|s| !s.jumpserver)
                .cloned()
                .collect(),
            folder: folders,
            history_key: history_key.map(vault::Key::to_hex),
        })?))
    }

    pub fn sessions_locked(&self) -> bool {
        matches!(self.access, SessionsAccess::Locked)
    }

    /// The key the command history should use, once the vault is unlocked.
    pub(crate) fn history_key(&self) -> Option<vault::Key> {
        self.history_key.clone()
    }
    pub fn sessions_writable(&self) -> bool {
        matches!(
            self.access,
            SessionsAccess::Plain | SessionsAccess::Encrypted(_)
        )
    }
    pub fn sessions_encrypted(&self) -> bool {
        matches!(
            self.access,
            SessionsAccess::Locked | SessionsAccess::Encrypted(_)
        )
    }
    pub fn needs_encryption_prompt(&self) -> bool {
        self.session_encryption_undecided() && (self.legacy_sessions || !self.sessions.is_empty())
    }

    pub(crate) fn session_encryption_undecided(&self) -> bool {
        matches!(self.access, SessionsAccess::Plain) && !self.config.session_encryption_prompted
    }

    pub fn decline_encryption(&mut self) -> Result<()> {
        self.config.session_encryption_prompted = true;
        self.save()
    }

    pub(crate) fn unlock_file(path: &Path, password: &str) -> Result<UnlockedSessions> {
        let data = std::fs::read(path).context("Reading encrypted sessions")?;
        let (key, text) = vault::Key::open(&data, password)?;
        let (sessions, folders, history_key) = Self::parse_sessions(&text)?;
        Ok(UnlockedSessions {
            key,
            sessions,
            folders,
            history_key,
            source: data,
        })
    }

    pub(crate) fn apply_unlock(&mut self, data: UnlockedSessions) -> Result<()> {
        anyhow::ensure!(self.sessions_locked(), "Sessions are not locked");
        let actual = std::fs::read(&self.sessions_path)?;
        anyhow::ensure!(
            actual == data.source,
            "sessions.toml changed while it was being unlocked"
        );
        crate::persist::note_source(
            self.sessions_path.clone(),
            Some(actual.clone()),
        );
        self.session_baseline = SessionBaseline::Bytes(actual);
        let UnlockedSessions {
            key,
            mut sessions,
            folders,
            history_key,
            ..
        } = data;
        // Sessions made while locked are temporary and must not become persisted on unlock.
        self.sessions.clear();
        self.sessions.append(&mut sessions);
        // Folders made while locked are kept, not replaced.
        let mut merged = folders;
        for folder in self.folders.drain(..) {
            let normalized = folder.trim_matches('/').to_string();
            if !normalized.is_empty() && !merged.iter().any(|m| m.trim_matches('/') == normalized) {
                merged.push(normalized);
            }
        }
        self.folders = merged;
        self.history_key = history_key;
        self.history_migration_pending = self.history_key.is_some()
            && !crate::history::is_encrypted(self.directory());
        self.history_migration_old = self
            .history_migration_pending
            .then_some(None);
        self.access = SessionsAccess::Encrypted(key);
        Ok(())
    }

    pub fn unlock(&mut self, password: &str) -> Result<()> {
        anyhow::ensure!(self.sessions_locked(), "Sessions are not locked");
        let data = Self::unlock_file(&self.sessions_path, password)?;
        self.apply_unlock(data)
    }

    /// Re-encrypt only after the current password has authenticated the on-disk file.
    ///
    /// The candidate session bytes are built with the new history key before
    /// any in-memory state changes. Once the encrypted session file has been
    /// replaced, `access` and `history_key` are committed together; a failed
    /// history rotation is reported, but must never leave the store able to
    /// write the key back in clear text.
    pub(crate) fn prepare_encryption(
        path: &Path,
        encrypted: bool,
        current: &str,
        password: Option<&str>,
        baseline: SessionBaseline,
    ) -> Result<EncryptionPrepared> {
        // Old snapshots may still be in the background writer. The worker may
        // wait here; it is not the UI thread.
        if !crate::persist::flush(std::time::Duration::from_secs(30)) {
            anyhow::bail!("pending settings writes did not finish; try again");
        }
        let conflict = |reason: &'static str| EncryptionPrepared {
            target_encrypted: password.is_some(),
            new_key: None,
            source: PreparedSource::Conflict(reason),
        };
        let baseline = match crate::persist::last_written(path) {
            Some(crate::persist::Expected::Bytes(bytes)) => {
                SessionBaseline::Bytes(bytes)
            }
            Some(crate::persist::Expected::Missing) => SessionBaseline::Missing,
            Some(crate::persist::Expected::Unknown) => baseline,
            None => baseline,
        };
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(if matches!(baseline, SessionBaseline::Missing) {
                    EncryptionPrepared {
                        target_encrypted: password.is_some(),
                        new_key: password.map(vault::Key::new).transpose()?,
                        source: PreparedSource::Missing,
                    }
                } else {
                    conflict("sessions.toml disappeared since this window loaded it")
                });
            }
            Err(err) => {
                return Err(err).context(
                    "reading sessions.toml while encryption was being prepared",
                );
            }
        };
        if !matches!(&baseline, SessionBaseline::Bytes(expected) if expected == &data) {
            return Ok(conflict(
                "sessions.toml changed since this window loaded it",
            ));
        }
        let source = if encrypted {
            if !vault::is_encrypted(&data) {
                return Ok(conflict("sessions.toml is no longer encrypted"));
            }
            // Verify the current password before doing any work. The bytes
            // are kept so apply can refuse a file that changed under us.
            vault::Key::open(&data, current)?;
            PreparedSource::Bytes(data)
        } else {
            if vault::is_encrypted(&data) {
                return Ok(conflict(
                    "sessions.toml is already encrypted by another writer",
                ));
            }
            PreparedSource::Bytes(data)
        };
        let new_key = password.map(vault::Key::new).transpose()?;
        Ok(EncryptionPrepared {
            target_encrypted: password.is_some(),
            new_key,
            source,
        })
    }

    pub(crate) fn apply_encryption(&mut self, prepared: EncryptionPrepared) -> Result<()> {
        anyhow::ensure!(!self.session_write_blocked, "This window is read-only");
        anyhow::ensure!(self.sessions_writable(), "Unlock sessions first");
        anyhow::ensure!(
            !self.session_conflict,
            "sessions.toml changed; restart myterm to reload it before changing encryption"
        );
        let history_path = crate::history::path(self.directory());
        match crate::persist::matches_known(&history_path) {
            Some(Ok(false)) => {
                self.flag_session_conflict(
                    "history.toml changed on disk; restart myterm to reload it",
                );
                anyhow::bail!("history.toml changed on disk; not changing encryption");
            }
            Some(Err(err)) => {
                return Err(err)
                    .context("checking history.toml before changing encryption");
            }
            _ => {}
        }
        self.encryption_committed = false;
        let source_changed = match prepared.source {
            PreparedSource::Conflict(reason) => Some(reason),
            PreparedSource::Missing => match std::fs::symlink_metadata(&self.sessions_path)
            {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Ok(_) => Some("sessions.toml appeared while encryption was being prepared"),
                Err(err) => {
                    return Err(err)
                        .context("checking sessions.toml before encryption commit");
                }
            },
            PreparedSource::Bytes(expected) => match std::fs::read(&self.sessions_path) {
                Ok(actual) if actual == expected => None,
                Ok(_) => Some("sessions.toml changed while encryption was being prepared"),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Some("sessions.toml disappeared while encryption was being prepared")
                }
                Err(err) => {
                    return Err(err)
                        .context("re-reading sessions.toml before encryption commit");
                }
            },
        };
        if let Some(reason) = source_changed {
            self.flag_session_conflict(reason);
            anyhow::bail!("{reason}; restart myterm to reload it");
        }
        let target_encrypted = prepared.target_encrypted;
        let key = prepared.new_key;
        anyhow::ensure!(
            target_encrypted == key.is_some(),
            "the encryption target and key disagree"
        );
        let old_history_key = self.history_key.clone();
        let new_history_key = match &key {
            Some(_) => Some(match old_history_key.clone() {
                Some(key) => key,
                None => vault::Key::random()?,
            }),
            None => None,
        };
        if key.is_none()
            && old_history_key.is_none()
            && crate::history::is_encrypted(self.directory())
        {
            anyhow::bail!(
                "the command history is encrypted but its key is not in the session vault"
            );
        }
        if key.is_some()
            && old_history_key.is_none()
            && crate::history::is_encrypted(self.directory())
        {
            anyhow::bail!(
                "the command history is encrypted but its key is not in the session vault"
            );
        }
        if key.is_none() && old_history_key.is_some() {
            crate::history::rotate(self.directory(), old_history_key.as_ref(), None)?;
        }
        let write = (|| -> Result<Vec<u8>> {
            let text = self.session_text_with(new_history_key.as_ref())?;
            let data = Zeroizing::new(match &key {
                Some(key) => key.seal(text.as_bytes())?,
                None => text.as_bytes().to_vec(),
            });
            atomic_write(&self.sessions_path, &data)
                .with_context(|| format!("writing {}", self.sessions_path.display()))?;
            Ok(data.to_vec())
        })();
        let written = match write {
            Ok(bytes) => bytes,
            Err(err) => {
            if key.is_none() {
                if let Some(old) = old_history_key.as_ref() {
                    if let Err(reseal) =
                        crate::history::rotate(self.directory(), None, Some(old))
                    {
                        log::error!("could not reseal history after a failed disable: {reseal:#}");
                        // The history file may now be plaintext while the
                        // session store is still encrypted. Leave a retry that
                        // does not need the session transition to succeed.
                        self.history_migration_pending = true;
                        self.history_migration_old = Some(None);
                    }
                }
            }
            return Err(err);
            }
        };
        self.encryption_committed = true;
        crate::persist::note_written(
            self.sessions_path.clone(),
            written.clone(),
        );
        self.session_baseline = SessionBaseline::Bytes(written);
        // From here on the session file is committed; both the history seal
        // and the config prompt flag are part of the same finishing step.
        self.encryption_config_pending = true;
        self.config.session_encryption_prompted = true;
        self.history_key = new_history_key.clone();
        self.access = key
            .map(SessionsAccess::Encrypted)
            .unwrap_or(SessionsAccess::Plain);
        if let Some(new) = new_history_key.as_ref() {
            let unchanged = old_history_key
                .as_ref()
                .is_some_and(|old| old.same_secret(new));
            if !unchanged || self.history_migration_pending {
                self.history_migration_pending = true;
                self.history_migration_old = Some(old_history_key.clone());
                crate::history::rotate(
                    self.directory(),
                    old_history_key.as_ref(),
                    Some(new),
                )
                .context("rotating the command history")?;
                self.history_migration_pending = false;
                self.history_migration_old = None;
            }
        } else {
            self.history_migration_pending = false;
            self.history_migration_old = None;
        }
        if self.config_write_blocked {
            log::warn!("settings are read-only; the encryption change was not recorded in config.toml");
            self.encryption_config_pending = false;
            return Ok(());
        }
        self.write_config_checked()?;
        self.encryption_config_pending = false;
        Ok(())
    }

    /// Whether a committed encryption change still has a history rotation or
    /// config flag to finish.
    pub(crate) fn encryption_pending(&self) -> bool {
        self.history_migration_pending || self.encryption_config_pending
    }

    /// Finish the steps that were left after the session file was replaced.
    /// The new key is already in `self`, so this can run after the dialog was
    /// closed and reopened.
    pub(crate) fn finish_encryption_pending(&mut self) -> Result<()> {
        if !crate::persist::flush(std::time::Duration::from_secs(30)) {
            anyhow::bail!("pending settings writes did not finish; try again");
        }
        match self.disk_matches_baseline() {
            Ok(true) => {}
            Ok(false) => {
                self.flag_session_conflict(
                    "sessions.toml changed on disk; restart myterm to reload it",
                );
                anyhow::bail!("sessions.toml changed on disk; not finishing encryption");
            }
            Err(err) => {
                return Err(err).context("checking sessions.toml before finishing encryption");
            }
        }
        if self.history_migration_pending {
            let history = crate::history::path(self.directory());
            match crate::persist::matches_known(&history) {
                Some(Ok(true)) | None => {}
                Some(Ok(false)) => {
                    self.flag_session_conflict(
                        "history.toml changed on disk; restart myterm to reload it",
                    );
                    anyhow::bail!("history.toml changed on disk; not finishing encryption");
                }
                Some(Err(err)) => {
                    return Err(err).context("checking history.toml before finishing encryption");
                }
            }
            let old = self.history_migration_old.clone().unwrap_or(None);
            crate::history::rotate(
                self.directory(),
                old.as_ref(),
                self.history_key.as_ref(),
            )
            .context("rotating the command history")?;
            self.history_migration_pending = false;
            self.history_migration_old = None;
        }
        if self.encryption_config_pending {
            if self.config_write_blocked {
                anyhow::bail!("settings are read-only; the encryption flag cannot be written");
            }
            self.write_config_checked()?;
            self.encryption_config_pending = false;
        }
        Ok(())
    }

    /// Reset the "the new file is already effective" marker before a new
    /// attempt. A failed prepare must not leave a previous attempt's true
    /// value in place.
    pub(crate) fn begin_encryption(&mut self) {
        self.encryption_committed = false;
    }

    /// Synchronous helper for tests. Production callers use the hold-taking
    /// UI job so no autosave can interleave with the transition.
    #[cfg(test)]
    pub fn set_encryption(&mut self, current: &str, password: Option<&str>) -> Result<()> {
        self.begin_encryption();
        let baseline = self.session_baseline();
        let prepared = Self::prepare_encryption(
            &self.sessions_path,
            self.sessions_encrypted(),
            current,
            password,
            baseline,
        )?;
        self.apply_encryption(prepared)
    }

    /// Index of a session by its position in [`Store::sessions`].
    pub fn find(&self, name: &str, folder: &str) -> Option<usize> {
        self.sessions
            .iter()
            .position(|s| s.name == name && s.folder == folder)
    }

    pub fn remove(&mut self, index: usize) -> Option<Session> {
        if index < self.sessions.len() {
            Some(self.sessions.remove(index))
        } else {
            None
        }
    }

    /// Rename a folder (and every session below it).
    pub fn rename_folder(&mut self, old: &str, new: &str) {
        let old = old.trim_matches('/');
        let new = new.trim_matches('/');
        for stored in &mut self.folders {
            let f = stored.trim_matches('/');
            if f == old {
                *stored = new.to_string();
            } else if let Some(rest) = f.strip_prefix(&format!("{old}/")) {
                *stored = if new.is_empty() {
                    rest.to_string()
                } else {
                    format!("{new}/{rest}")
                };
            }
        }
        self.folders.retain(|f| !f.is_empty());
        for s in &mut self.sessions {
            let f = s.folder.trim_matches('/');
            if f == old {
                s.folder = new.to_string();
            } else if let Some(rest) = f.strip_prefix(&format!("{old}/")) {
                s.folder = if new.is_empty() {
                    rest.to_string()
                } else {
                    format!("{new}/{rest}")
                };
            }
        }
    }

    /// The sessions that live in `folder` or any folder beneath it.
    ///
    /// Deleting a folder takes all of them, so the confirmation needs to say
    /// how many - twelve bookmarks disappearing behind "Delete folder" is not
    /// something a count would have prevented the user missing.
    pub fn sessions_in(&self, folder: &str) -> Vec<&str> {
        let folder = folder.trim_matches('/');
        self.sessions
            .iter()
            .filter(|s| {
                let f = s.folder.trim_matches('/');
                f == folder || f.starts_with(&format!("{folder}/"))
            })
            .map(|s| s.name.as_str())
            .collect()
    }

    pub fn delete_folder(&mut self, folder: &str) {
        let folder = folder.trim_matches('/');
        // An empty path means the root. `delete_folder("")` would otherwise
        // match every top-level session and take all of them - reachable only
        // by a future caller today, which is exactly when it would be missed.
        if folder.is_empty() {
            return;
        }
        self.sessions.retain(|s| {
            let f = s.folder.trim_matches('/');
            !(f == folder || f.starts_with(&format!("{folder}/")))
        });
        self.folders.retain(|f| {
            let f = f.trim_matches('/');
            !(f == folder || f.starts_with(&format!("{folder}/")))
        });
    }

    /// File one session under `folder`. An empty folder means the top level.
    ///
    /// Returns whether anything changed, so a drop onto the folder the session
    /// already lives in does not dirty the file and rewrite it.
    pub fn move_session(&mut self, index: usize, folder: &str) -> bool {
        let Some(session) = self.sessions.get_mut(index) else {
            return false;
        };
        let target = folder.trim_matches('/').to_string();
        if session.folder.trim_matches('/') == target {
            return false;
        }
        session.folder = target;
        true
    }

    /// Move a session to a new position, optionally filing it under the folder
    /// of the session it was dropped on.
    ///
    /// `insert_before` is a gap index in the old list (`0..=len`). Sessions are
    /// one flat list on disk; the tree groups by `folder`, and keeping the
    /// target's folder is what makes dropping onto another bookmark mean
    /// "follow it into that folder" instead of merely reordering a hidden
    /// backing list.
    pub fn reorder_session(
        &mut self,
        from: usize,
        insert_before: usize,
        folder: Option<&str>,
    ) -> bool {
        let len = self.sessions.len();
        if from >= len {
            return false;
        }
        let mut to = insert_before.min(len);
        if from < to {
            to -= 1;
        }
        let target_folder = folder.map(|folder| folder.trim_matches('/').to_string());
        let folder_changed = target_folder
            .as_ref()
            .is_some_and(|folder| self.sessions[from].folder.trim_matches('/') != folder);
        if to == from && !folder_changed {
            return false;
        }
        let mut session = self.sessions.remove(from);
        if let Some(folder) = target_folder {
            session.folder = folder;
        }
        self.sessions.insert(to.min(self.sessions.len()), session);
        true
    }

    /// Every folder that exists, whether or not a session is filed in it.
    ///
    /// Both sources are needed: a stored folder may be empty (that is the
    /// point of storing it), and a session can name a folder that was never
    /// created by hand - a hand-edited file, or a session saved straight into
    /// a typed path.
    pub fn folders(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let handle = |out: &mut Vec<String>, path: String| {
            if !path.is_empty() && !out.contains(&path) {
                out.push(path);
            }
        };
        for stored in &self.folders {
            // A stored child implies its parents: "a/b" cannot be shown
            // without "a" above it.
            let mut path = String::new();
            for part in stored.split('/').filter(|p| !p.is_empty()) {
                path = if path.is_empty() {
                    part.to_string()
                } else {
                    format!("{path}/{part}")
                };
                handle(&mut out, path.clone());
            }
        }
        for s in &self.sessions {
            let mut path = String::new();
            for part in s.folder_parts() {
                path = if path.is_empty() {
                    part.to_string()
                } else {
                    format!("{path}/{part}")
                };
                handle(&mut out, path.clone());
            }
        }
        out.sort();
        out
    }

    /// Create `folder` (and its parents) with no session in it.
    ///
    /// Idempotent: creating a folder that already exists is not an error and
    /// does not add a duplicate.
    pub fn ensure_folder(&mut self, folder: &str) {
        let folder = folder.trim_matches('/');
        if folder.is_empty() {
            return;
        }
        let mut path = String::new();
        for part in folder.split('/').filter(|p| !p.is_empty()) {
            path = if path.is_empty() {
                part.to_string()
            } else {
                format!("{path}/{part}")
            };
            if !self.folders.iter().any(|f| f == &path) {
                self.folders.push(path.clone());
            }
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct SessionsFile {
    #[serde(default)]
    session: Vec<Session>,
    /// Folders with no session in them.
    ///
    /// A folder used to exist only while a session named it, so an empty one
    /// could not be stored - and an empty folder is what a user needs in order
    /// to drag bookmarks into it. Stored flat: every path, parents included.
    #[serde(default)]
    folder: Vec<String>,
    /// Random key for the command-history file, hex encoded. It is only
    /// present in the encrypted session payload, so it never reaches an
    /// unencrypted sessions.toml.
    #[serde(default)]
    history_key: Option<String>,
}

/// Read a TOML file, distinguishing "absent" from "present but broken".
///
/// `None` used to mean both, so a single bad enum value was treated exactly
/// like a missing file: defaults were substituted and written back on exit.
/// A present-but-broken file is a different case, and the caller must not
/// overwrite it without preserving a copy first.
fn read_toml_result<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> std::result::Result<Option<T>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("reading {}: {err}", path.display())),
    };
    match toml::from_str::<T>(&text) {
        Ok(value) => Ok(Some(value)),
        Err(err) => Err(format!("parsing {}: {err}", path.display())),
    }
}

/// Unknown enum values are repaired, not fatal.
///
/// A hand edit such as `theme = "neon"` used to reject the whole file, which
/// threw away every other setting including the screen-lock hash. Each
/// deserializer below keeps the rest of the document and explains the repair
/// in the log.
fn de_theme<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Theme, D::Error> {
    let value = String::deserialize(deserializer)?;
    Ok(match value.to_ascii_lowercase().as_str() {
        "plain" | "dark" => Theme::Plain,
        "modern" | "midnight" | "imgo" | "nord" | "dracula" | "oled" | "frostice"
        | "frostslate" => Theme::Modern,
        "retro" => Theme::Retro,
        "paper" | "light" | "sepia" => Theme::Paper,
        other => {
            log::warn!("unknown theme {other:?}; using the default");
            Theme::default()
        }
    })
}

fn de_tab_bar_position<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<TabBarPosition, D::Error> {
    let value = String::deserialize(deserializer)?;
    Ok(match value.to_ascii_lowercase().as_str() {
        "top" | "above" | "horizontal" => TabBarPosition::Top,
        "side" | "vertical" | "left" => TabBarPosition::Side,
        other => {
            log::warn!("unknown tab bar position {other:?}; using the default");
            TabBarPosition::default()
        }
    })
}

fn de_protocol<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Protocol, D::Error> {
    let value = String::deserialize(deserializer)?;
    Ok(match value.to_ascii_lowercase().as_str() {
        "ssh" => Protocol::Ssh,
        "sftp" => Protocol::Sftp,
        "scp" => Protocol::Scp,
        "local" => Protocol::Local,
        other => {
            log::warn!("unknown protocol {other:?}; using SSH");
            Protocol::default()
        }
    })
}

fn de_scp_direction<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<ScpDirection, D::Error> {
    let value = String::deserialize(deserializer)?;
    Ok(match value.to_ascii_lowercase().as_str() {
        "download" | "fetch" => ScpDirection::Download,
        "upload" | "send" => ScpDirection::Upload,
        other => {
            log::warn!("unknown SCP direction {other:?}; using download");
            ScpDirection::default()
        }
    })
}

fn de_tunnel_kind<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<TunnelKind, D::Error> {
    let value = String::deserialize(deserializer)?;
    Ok(match value.to_ascii_lowercase().as_str() {
        "local" => TunnelKind::Local,
        "remote" => TunnelKind::Remote,
        "dynamic" | "socks" | "socks5" => TunnelKind::Dynamic,
        other => {
            log::warn!("unknown tunnel kind {other:?}; using local");
            TunnelKind::default()
        }
    })
}

fn write_toml<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let text = toml::to_string_pretty(value).context("serialising settings")?;
    let bytes = text.into_bytes();
    atomic_write(path, &bytes)?;
    crate::persist::note_written(path.to_path_buf(), bytes);
    Ok(())
}

/// Keep one known-good config beside the live one.
///
/// Best effort: a read-only settings directory must not stop the window from
/// opening. The backup is what makes recovery from a hand-edit possible
/// without walking the file through a `String` and losing its types.
fn keep_config_backup(path: &Path, backup: &Path) -> bool {
    let Ok(current) = std::fs::read(path) else {
        return false;
    };
    // Verify the exact bytes that will be written, not a second read that a
    // concurrent writer may have changed.
    if toml::from_slice::<Config>(&current).is_err() {
        return false;
    }
    if std::fs::read(backup).ok().as_deref() == Some(current.as_slice()) {
        return false;
    }
    // Do not fsync from the startup thread: a dead home directory would keep
    // the window from ever appearing. The persistence worker writes the same
    // bytes and the next launch can still recover from the previous copy.
    if !crate::persist::submit(backup.to_path_buf(), current, "config backup") {
        log::debug!("config backup is waiting for a vault change to finish");
        return false;
    }
    true
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A unique temporary file is removed on failure; encrypted writes never stage plaintext.
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("replacing {}", path.display()))?;
    // The rename is durable only after the directory entry is flushed. Without
    // this a power loss can leave the old file, or no file, after a successful
    // `sync_all` on the data.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

#[cfg(test)]
mod vault_tests {
    use super::*;

    /// The new layout settings default to today's behaviour.
    ///
    /// A `config.toml` written before these fields existed must come back as
    /// "tabs on top, name column 260, size column 78" rather than as zeroes -
    /// a zeroed column would have no width and no edge to grab.
    #[test]
    fn layout_defaults_survive_a_config_without_them() {
        let config: Config = toml::from_str("theme = \"paper\"\n").unwrap();
        assert_eq!(config.tab_bar_position, TabBarPosition::Top);
        assert_eq!(config.tab_side_width, 168.0);
        assert_eq!(config.browser_name_width, 260.0);
        assert_eq!(config.browser_size_width, 78.0);
        assert!(!config.tab_side_auto_collapse);
        assert_eq!(
            config.browser_columns,
            vec!["name".to_string(), "size".into(), "modified".into()]
        );

        let defaults = Config::default();
        assert_eq!(defaults.tab_bar_position, TabBarPosition::Top);
        assert_eq!(defaults.browser_name_width, 260.0);
    }

    /// The strip's own edge round-trips, and an old file without it defaults
    /// to the left rather than failing to parse.
    #[test]
    fn the_tab_strip_edge_round_trips_and_defaults() {
        let config: Config = toml::from_str("theme = \"paper\"\n").unwrap();
        assert!(!config.tab_side_on_right, "an old config puts the strip left");

        let mut config = Config::default();
        config.tab_side_on_right = true;
        config.tab_side_auto_collapse = true;
        let text = toml::to_string(&config).unwrap();
        assert!(text.contains("tab_side_on_right = true"), "{text}");
        assert!(text.contains("tab_side_auto_collapse = true"), "{text}");
        let back: Config = toml::from_str(&text).unwrap();
        assert!(back.tab_side_on_right);
        assert!(back.tab_side_auto_collapse);
    }

    /// Column selection is repaired, not rejected: a hand-edited file may
    /// contain junk, a duplicate or no Name at all, and must not lose every
    /// other setting because of it.
    #[test]
    fn browser_columns_round_trip_and_repair() {
        let mut config = Config::default();
        config.set_browser_columns(&[
            BrowserColumn::Owner,
            BrowserColumn::Name,
            BrowserColumn::Permissions,
            BrowserColumn::Owner,
        ]);
        assert_eq!(
            config.browser_columns,
            vec!["name".to_string(), "permissions".into(), "owner".into()]
        );
        let text = toml::to_string(&config).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.browser_column_kinds(), vec![
            BrowserColumn::Name,
            BrowserColumn::Permissions,
            BrowserColumn::Owner,
        ]);

        let broken: Config = toml::from_str(
            "browser_columns = [\"wat\", \"owner\", \"owner\"]\n",
        )
        .unwrap();
        assert_eq!(
            broken.browser_column_kinds(),
            vec![BrowserColumn::Name, BrowserColumn::Owner]
        );
        assert!(!broken.tab_side_auto_collapse);
    }

    /// The side position round-trips through the file as `"side"`.
    #[test]
    fn the_tab_bar_position_round_trips() {
        let mut config = Config::default();
        config.tab_bar_position = TabBarPosition::Side;
        config.tab_side_width = 190.0;
        let text = toml::to_string(&config).unwrap();
        assert!(text.contains("tab_bar_position = \"side\""), "{text}");
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.tab_bar_position, TabBarPosition::Side);
        assert_eq!(back.tab_side_width, 190.0);
    }

    /// A hand-written position is understood, not silently discarded.
    ///
    /// `config.toml` is a text file people edit. A capitalised value used to be
    /// an unknown variant, and an unknown variant anywhere in the file makes
    /// `read_toml` fall back to `Config::default()` - losing the theme, the
    /// language and every other setting along with it. The obvious spellings
    /// are aliases for that reason.
    #[test]
    fn a_hand_written_tab_bar_position_is_accepted() {
        for (written, expected) in [
            ("\"side\"", TabBarPosition::Side),
            ("\"Side\"", TabBarPosition::Side),
            ("\"vertical\"", TabBarPosition::Side),
            ("\"top\"", TabBarPosition::Top),
            ("\"Top\"", TabBarPosition::Top),
            ("\"horizontal\"", TabBarPosition::Top),
        ] {
            let config: Config =
                toml::from_str(&format!("tab_bar_position = {written}\n")).unwrap();
            assert_eq!(config.tab_bar_position, expected, "{written}");
            // And the rest of the file still loads with its defaults rather
            // than the whole config being thrown away.
            assert_eq!(config.browser_name_width, 260.0);
        }
    }

    /// The default look is Paper, and its palette is a light one.
    ///
    /// The picker used to list dark and light schemes together and silently
    /// swap a mismatched choice for the theme's own, so "Modern + myterm Light"
    /// was a control that did nothing. Defaulting to Paper means the first
    /// launch is a light window, and the palette that ships with it has to be
    /// one that is actually drawn.
    #[test]
    fn the_default_look_is_paper_with_a_light_palette() {
        let config = Config::default();
        assert_eq!(config.theme, Theme::Paper);
        assert!(!config.theme.dark(), "Paper is a light look");
        assert_eq!(config.palette, "myterm Light");
        assert!(
            !config.palette_was_overridden(),
            "the default pair must agree, or the shipped palette is never drawn"
        );
        let palette = config.palette();
        assert!(!palette.is_dark(), "a light look drew a dark terminal");
    }

    /// Every look has at least one scheme that suits it, so the picker is never
    /// empty.
    #[test]
    fn every_look_has_a_scheme_that_suits_it() {
        for theme in [Theme::Plain, Theme::Modern, Theme::Retro, Theme::Paper] {
            let fits: Vec<&str> = Palette::names()
                .into_iter()
                .filter(|name| Palette::preset(name).suits(theme))
                .collect();
            assert!(
                !fits.is_empty(),
                "{:?} has no scheme the settings page could offer",
                theme
            );
            // And the look's own default is among them.
            assert!(
                fits.contains(&theme.default_palette()),
                "{:?}'s own palette is not one it can draw",
                theme
            );
        }
    }

    /// A palette of the other brightness is not offered for a look.
    ///
    /// This is the "nothing happens" bug stated as a property: if a scheme is
    /// listed, picking it must change what is drawn.
    #[test]
    fn a_listed_scheme_is_the_one_that_gets_drawn() {
        for theme in [Theme::Plain, Theme::Modern, Theme::Retro, Theme::Paper] {
            for name in Palette::names() {
                let preset = Palette::preset(name);
                if !preset.suits(theme) {
                    continue;
                }
                let config = Config {
                    theme,
                    palette: name.to_string(),
                    ..Config::default()
                };
                assert!(
                    !config.palette_was_overridden(),
                    "{:?} + {name} is listed but would be discarded",
                    theme
                );
                assert_eq!(
                    config.palette().background,
                    preset.background,
                    "{:?} + {name} drew a different palette than the one chosen",
                    theme
                );
            }
        }
    }

    /// Zero in the file means "keep the session however quiet it gets", which
    /// is a number the SSH layer will never reach rather than an `Option` it
    /// does not accept. The probe interval is fixed, so zero does not turn
    /// keepalive off.
    #[test]
    fn a_zero_keepalive_limit_means_probe_forever() {
        let mut session = Session::new(Protocol::Ssh);
        session.keepalive_max = 0;
        assert_eq!(
            KEEPALIVE_INTERVAL.as_secs(),
            60,
            "probes always run on a one-minute interval"
        );
        assert_eq!(session.keepalive_max(), 0, "zero is the library's 'never'");

        session.keepalive_max = 7;
        assert_eq!(session.keepalive_max(), 7);
    }

    /// The old interval setting used zero to mean "keepalive off". That mode
    /// is gone: an old file's `keepalive = 0` migrates to permanent probing,
    /// even if the same record also carried a positive probe limit.
    #[test]
    fn an_old_zero_keepalive_interval_clears_the_probe_limit() {
        let mut session: Session =
            toml::from_str("keepalive = 0\nkeepalive_max = 20\n").unwrap();
        assert_eq!(
            session.keepalive_max(),
            0,
            "the getter is safe even before adoption"
        );
        session.adopt_legacy_keepalive();
        assert_eq!(session.keepalive_max(), 0);
        assert_eq!(KEEPALIVE_INTERVAL.as_secs(), 60);

        let mut still_limited: Session =
            toml::from_str("keepalive = 60\nkeepalive_max = 20\n").unwrap();
        still_limited.adopt_legacy_keepalive();
        assert_eq!(still_limited.keepalive_max(), 20);

        let mut config: Config =
            toml::from_str("default_keepalive = 0\ndefault_keepalive_max = 20\n").unwrap();
        config.adopt_legacy_keepalive();
        assert_eq!(config.default_keepalive_max, 0);
    }

    #[test]
    fn an_old_store_config_migrates_a_zero_default_interval() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "default_keepalive = 0\ndefault_keepalive_max = 20\n",
        )
        .unwrap();
        let store = Store::load_from(dir.path(), false);
        assert_eq!(store.config.default_keepalive_max, 0);
    }

    #[test]
    fn an_old_session_file_migrates_a_zero_keepalive_interval() {
        let text = b"[[session]]\nname = \"old\"\nhost = \"192.0.2.1\"\nkeepalive = 0\nkeepalive_max = 20\n";
        let (sessions, _, _) = Store::parse_sessions(text).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].keepalive_max(), 0);
    }

    /// The lock password is stored as a salted hash, and the check accepts the
    /// password and nothing else - not a near miss, not the hash itself, and
    /// nothing at all when no password was ever set.
    #[test]
    fn the_lock_password_is_stored_hashed_and_only_it_opens_the_screen() {
        let mut config = Config::default();
        assert!(
            !lock_accepts(&config, ""),
            "no password set: nothing opens the screen"
        );

        let (salt, hash) = lock_credentials("hunter2");
        assert_eq!(salt.len(), 32, "16 bytes as hex");
        assert_eq!(hash.len(), 64, "32 bytes as hex");
        assert!(!hash.contains("hunter2"), "the password must not be in it");
        config.lock_password_salt = salt;
        config.lock_password_hash = hash;

        assert!(lock_accepts(&config, "hunter2"));
        assert!(!lock_accepts(&config, "hunter3"));
        assert!(!lock_accepts(&config, ""));
        let stored = config.lock_password_hash.clone();
        assert!(
            !lock_accepts(&config, &stored),
            "the hash itself is not a password"
        );

        // A second call gets a fresh salt, so two machines with the same
        // password do not share a digest.
        let (salt2, hash2) = lock_credentials("hunter2");
        assert_ne!(salt2, config.lock_password_salt);
        assert_ne!(hash2, config.lock_password_hash);

        // Hex digits in a valid digest may be uppercase after a config edit.
        config.lock_password_hash.make_ascii_uppercase();
        assert!(lock_accepts(&config, "hunter2"));
        for malformed in ["ab".to_owned(), "g".repeat(64)] {
            config.lock_password_hash = malformed;
            assert!(!lock_configured(&config));
            assert!(!lock_accepts(&config, "hunter2"));
        }
        config.lock_password_hash = stored;

        // A broken salt is a closed lock, not an open one - and it must not
        // count as a lock that can be opened at all, or the idle timer would
        // paint a screen nothing could ever unlock.
        config.lock_password_salt = "zz".into();
        assert!(!lock_accepts(&config, "hunter2"));
        assert!(!lock_configured(&config));
    }

    /// A restored tab gets its password back from the saved session, and only
    /// from the one that really is the same machine: host, port, user, key and
    /// protocol all have to agree, or a different host would lend its secret.
    #[test]
    fn a_saved_password_is_matched_to_the_same_session_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        let mut saved = Session::new(Protocol::Ssh);
        saved.name = "prod".into();
        saved.host = "10.0.0.9".into();
        saved.username = "deploy".into();
        saved.password = zeroize::Zeroizing::new("hunter2".to_string());
        store.sessions.push(saved.clone());

        // The layout's copy: same bookmark (same id), password stripped
        // because the layout file never carries one.
        let mut restored = saved.clone();
        restored.password.clear();
        assert_eq!(store.saved_password(&restored).as_deref(), Some("hunter2"));

        // Identity is the id, not the address. A different bookmark for the
        // same machine is a different record: this is what stopped a password
        // for one entry being written to another.
        let mut other_bookmark = restored.clone();
        other_bookmark.id = "a-different-bookmark".into();
        other_bookmark.host = "10.0.0.9".into();
        other_bookmark.port = 22;
        other_bookmark.username = "deploy".into();
        assert_eq!(
            store.saved_password(&other_bookmark),
            None,
            "an entry that merely points at the same host is not the same entry"
        );

        // Two bookmarks for one host, the first without a password: the
        // password in the second is still found. Looking only at the first
        // match is what made a user re-type a password the file already held.
        let mut twin = saved.clone();
        twin.id = "twin".into();
        twin.name = "prod (copy)".into();
        twin.password = zeroize::Zeroizing::new("second".to_string());
        store.sessions[0].password.clear();
        store.sessions.push(twin.clone());
        assert_eq!(store.saved_password(&twin).as_deref(), Some("second"));
        assert_eq!(store.saved_password(&restored), None, "that entry has none");

        // A session with no saved password answers nothing rather than "".
        store.sessions.clear();
        store.sessions.push(saved.clone());
        store.sessions[0].password.clear();
        assert_eq!(store.saved_password(&restored), None);
    }

    /// The `id` field deserializes absent as the empty string.
    ///
    /// Pinned directly because it is the contract `parse_sessions` relies on:
    /// it backfills on emptiness. A serde default that minted a uuid here would
    /// look fine in every other test - the endpoint fallback in
    /// `resolve_restored` would paper over it at runtime - while leaving the
    /// documented upgrade path dead and every record's id changing on read.
    #[test]
    fn an_absent_id_deserializes_as_empty() {
        let mut value = toml::Value::try_from(Session::new(Protocol::Ssh)).unwrap();
        let table = value.as_table_mut().unwrap();
        table.remove("id");
        let text = toml::to_string(&value).unwrap();
        let session: Session = toml::from_str(&text).unwrap();
        assert!(
            session.id.is_empty(),
            "an old file must arrive with an empty id so the store can fill it \
             in; got {:?}",
            session.id
        );

        // And the store really does fill it in, so the empty value never
        // reaches the rest of the program.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("sessions.toml"),
            format!("[[session]]\n{text}"),
        )
        .unwrap();
        let store = Store::load_from(dir.path(), false);
        assert_eq!(store.sessions.len(), 1);
        assert!(!store.sessions[0].id.is_empty());
    }

    /// A file written before bookmarks had ids upgrades in place.
    ///
    /// The bug this guards: the `id` field's serde default was a fresh uuid, so
    /// every record in an old `sessions.toml` got one *at deserialize time* and
    /// the empty-id backfill in `parse_sessions` never ran. The layout file then
    /// had its own unrelated uuid for the same bookmark, `is_same_session`
    /// compared two strings that could never be equal, and an upgraded user was
    /// asked for a password on every launch for the rest of time - which is
    /// exactly the symptom the id was introduced to fix.
    #[test]
    fn bookmarks_from_before_ids_upgrade_to_usable_records() {
        let dir = tempfile::tempdir().unwrap();
        // The shape 0.9.x wrote: no `id` key anywhere.
        let text = r#"
[[session]]
name = "kylin"
folder = ""
protocol = "ssh"
host = "192.0.2.10"
port = 22
username = "root"
password = "test-password"
save_password = true
private_key = ""
use_agent = false
startup_command = ""
startup_script = ""
term = "xterm-256color"
cols = 100
rows = 30
sftp_panel = true
keepalive = 60
keepalive_max = 0
auto_tunnels = false
remote_path = ""
local_path = ""
scp_direction = "download"
"#;
        std::fs::write(dir.path().join("sessions.toml"), text).unwrap();

        let store = Store::load_from(dir.path(), false);
        assert_eq!(store.sessions.len(), 1);
        let saved = &store.sessions[0];
        assert!(
            !saved.id.is_empty(),
            "the store fills the id in on read - an empty one would make every \
             bookmark compare equal to every other in the layout"
        );

        // The layout's copy carries no id either, as a 0.9.x `window.toml`
        // would not. Resolving it must find the bookmark by endpoint and hand
        // back the store's identity, so the password lookup can succeed.
        let mut layout = saved.clone();
        layout.id.clear();
        layout.password.clear();
        let resolved = store
            .resolve_restored(&layout)
            .expect("the layout names the only bookmark");
        assert_eq!(resolved.id, saved.id);
        layout.id = resolved.id.clone();
        assert_eq!(
            store.saved_password(&layout).as_deref(),
            Some("test-password"),
            "an upgraded launch must not ask for this password"
        );
    }

    /// A layout written by 0.10.0 carries a *different* uuid than the store,
    /// because that build minted one at deserialize time on each side.
    /// Resolution by endpoint repairs it, so the fix reaches the users who
    /// already ran the broken version.
    #[test]
    fn a_layout_with_a_foreign_id_still_finds_its_bookmark() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        let mut saved = Session::new(Protocol::Ssh);
        saved.host = "10.0.0.7".into();
        saved.username = "root".into();
        saved.password = zeroize::Zeroizing::new("secret".to_string());
        store.sessions.push(saved.clone());

        let mut layout = saved.clone();
        layout.id = "the-uuid-0.10.0-wrote-into-window.toml".into();
        layout.password.clear();

        assert_eq!(store.saved_password(&layout), None, "ids do not match");
        let resolved = store.resolve_restored(&layout).expect("found by endpoint");
        assert_eq!(resolved.id, saved.id);
        assert_eq!(resolved.password.as_str(), "secret");
    }

    #[test]
    fn legacy_restore_uses_name_and_folder_for_a_shared_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        let mut wanted = Session::new(Protocol::Ssh);
        wanted.host = "server.example".into();
        wanted.name = "deploy".into();
        wanted.folder = "Ops".into();
        let mut other_folder = wanted.clone();
        other_folder.id = new_session_id();
        other_folder.folder = "Archive".into();
        let mut other_name = wanted.clone();
        other_name.id = new_session_id();
        other_name.name = "maintenance".into();
        store.sessions = vec![other_folder, other_name, wanted.clone()];

        let mut layout = wanted.clone();
        layout.id.clear();
        assert_eq!(store.resolve_restored(&layout), Some(&wanted));
    }

    #[test]
    fn legacy_restore_leaves_an_ambiguous_bookmark_unbound() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        let mut saved = Session::new(Protocol::Ssh);
        saved.host = "server.example".into();
        let mut copy = saved.clone();
        copy.id = new_session_id();
        store.sessions = vec![saved.clone(), copy];

        let mut layout = saved;
        layout.id = "foreign-id".into();
        assert!(store.resolve_restored(&layout).is_none(), "two exact copies");
        layout.name = "removed bookmark".into();
        assert!(store.resolve_restored(&layout).is_none(), "neither name matches");
    }

    /// Resolution by endpoint must not hand one bookmark's identity to another
    /// entry that merely shares an address.
    #[test]
    fn endpoint_resolution_demands_the_whole_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        let mut on_22 = Session::new(Protocol::Ssh);
        on_22.host = "10.0.0.8".into();
        on_22.port = 22;
        on_22.username = "root".into();
        let mut on_2222 = on_22.clone();
        on_2222.id = "the-other-port".into();
        on_2222.port = 2222;
        store.sessions.push(on_22);
        store.sessions.push(on_2222.clone());

        let mut layout = on_2222.clone();
        layout.id.clear();
        let resolved = store.resolve_restored(&layout).unwrap();
        assert_eq!(resolved.id, "the-other-port");

        // A different user on the same host is a different way in.
        let mut other_user = on_2222.clone();
        other_user.id.clear();
        other_user.username = "deploy".into();
        assert!(store.resolve_restored(&other_user).is_none());
    }

    #[test]
    fn a_profile_gets_a_complete_isolated_directory() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|err| err.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let old = std::env::var_os("MYTERM_HOME");
        // SAFETY: the test serializes environment changes with TEST_ENV.
        unsafe { std::env::set_var("MYTERM_HOME", dir.path()) };
        set_profile("work-1").unwrap();
        assert_eq!(store_dir(), dir.path().join("profiles").join("work-1"));
        assert!(store_dir().is_dir());
        match old {
            Some(value) => unsafe { std::env::set_var("MYTERM_HOME", value) },
            None => unsafe { std::env::remove_var("MYTERM_HOME") },
        }
    }

    #[test]
    fn a_profile_name_cannot_escape_the_settings_directory() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|err| err.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let old = std::env::var_os("MYTERM_HOME");
        unsafe { std::env::set_var("MYTERM_HOME", dir.path()) };
        for name in ["", "..", "../x", "a/b", "x y"] {
            assert!(set_profile(name).is_err(), "{name:?} was accepted");
        }
        match old {
            Some(value) => unsafe { std::env::set_var("MYTERM_HOME", value) },
            None => unsafe { std::env::remove_var("MYTERM_HOME") },
        }
    }

    /// The settings path is shown the way a person writes it, but only when it
    /// really is under the home directory: shortening a path set elsewhere
    /// would name a directory that does not exist.
    #[test]
    fn the_build_label_names_the_product_version() {
        let label = app_build_label();
        assert!(label.contains(APP_VERSION), "{label}");
        if APP_BUILD != "local" {
            assert!(label.contains(APP_BUILD), "{label}");
        }
    }

    #[test]
    fn the_settings_path_is_shown_from_the_home_directory() {
        let _env = crate::TEST_ENV.lock().unwrap_or_else(|err| err.into_inner());
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok();
        let dir = store_dir();
        let shown = store_dir_display();
        if let Some(home) = home {
            if dir.starts_with(&home) {
                assert!(
                    shown.starts_with("~/"),
                    "a home path should be shortened: {shown}"
                );
                assert!(!shown.contains(&home), "the home directory leaked: {shown}");
            }
        }
        // Whatever the shape, it names the settings directory. It is not always
        // `myterm`: a test or an operator can point MYTERM_HOME elsewhere.
        let leaf = dir.file_name().and_then(|name| name.to_str()).unwrap_or(APP_NAME);
        assert!(shown.ends_with(leaf) || shown == "~", "{shown}");
    }

    #[test]
    fn temporary_gateway_credentials_cannot_be_written_to_the_session_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        let mut gateway = Session::new(Protocol::Ssh);
        gateway.jumpserver = true;
        gateway.password = zeroize::Zeroizing::new("temporary-gateway-secret".to_string());
        store.sessions.push(gateway);
        store.decline_encryption().unwrap();
        let text = std::fs::read_to_string(&store.sessions_path).unwrap();
        assert!(!text.contains("temporary-gateway-secret"));
        let reopened = Store::load_from(dir.path(), false);
        assert_eq!(reopened.sessions.len(), 1);
        assert_eq!(reopened.sessions[0].name, "production-secret");
    }

    fn seed(store: &mut Store) {
        let mut session = Session::new(Protocol::Ssh);
        session.name = "production-secret".into();
        session.password = zeroize::Zeroizing::new("connection-secret".to_string());
        store.sessions.push(session);
    }

    #[test]
    fn first_run_defers_offer_and_plaintext_until_first_session_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        assert!(!store.needs_encryption_prompt());
        store.save().unwrap();
        assert!(!store.sessions_path.exists());
        seed(&mut store);
        assert!(store.needs_encryption_prompt());
        store.save().unwrap();
        assert!(!store.sessions_path.exists());
        store.decline_encryption().unwrap();
        let reopened = Store::load_from(dir.path(), false);
        assert!(!reopened.needs_encryption_prompt());
        assert_eq!(reopened.sessions, store.sessions);
    }

    #[test]
    fn a_changed_session_file_is_not_overwritten_by_a_prepared_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.decline_encryption().unwrap();
        let baseline = store.session_baseline();
        let prepared = Store::prepare_encryption(
            &store.sessions_path,
            false,
            "",
            Some("new-secret"),
            baseline,
        )
        .unwrap();
        std::fs::write(&store.sessions_path, b"changed by someone else").unwrap();
        assert!(
            store.apply_encryption(prepared).is_err(),
            "an external edit was silently replaced"
        );
        assert!(!store.sessions_encrypted());
        assert!(store.sessions_conflicted());
        // The failed transition must also freeze the ordinary autosave and
        // the exit path; otherwise the next frame writes the old plaintext
        // over the file that just changed.
        store.save_async().unwrap();
        assert!(crate::persist::flush(std::time::Duration::from_secs(10)));
        assert_eq!(
            std::fs::read(&store.sessions_path).unwrap(),
            b"changed by someone else"
        );
        store.save().unwrap();
        assert_eq!(
            std::fs::read(&store.sessions_path).unwrap(),
            b"changed by someone else"
        );
    }

    #[test]
    fn a_format_flip_before_prepare_freezes_the_old_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.decline_encryption().unwrap();
        let encrypted = vault::Key::new("someone-else")
            .unwrap()
            .seal(b"[[session]]\n")
            .unwrap();
        std::fs::write(&store.sessions_path, &encrypted).unwrap();
        assert!(
            store
                .set_encryption("", Some("new-secret"))
                .is_err(),
            "a plaintext store overwrote a file another writer encrypted"
        );
        assert!(store.sessions_conflicted());
        store.save().unwrap();
        assert_eq!(std::fs::read(&store.sessions_path).unwrap(), encrypted);
    }

    #[test]
    fn an_already_queued_snapshot_does_not_overwrite_an_external_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.decline_encryption().unwrap();
        let external = b"theme = \"retro\"\n[[session]]\nname = \"external\"\n";
        std::fs::write(&store.sessions_path, external).unwrap();
        store.save_async().unwrap();
        assert!(crate::persist::flush(std::time::Duration::from_secs(10)));
        assert_eq!(std::fs::read(&store.sessions_path).unwrap(), external);
        let conflicts = crate::persist::take_conflicts();
        assert!(
            conflicts.iter().any(|path| path == &store.sessions_path),
            "the writer did not report the refused overwrite"
        );
        store.note_write_conflict();
        assert!(store.sessions_conflicted());
        store.save().unwrap();
        assert_eq!(std::fs::read(&store.sessions_path).unwrap(), external);
    }

    #[test]
    fn a_same_format_replacement_before_prepare_is_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.decline_encryption().unwrap();
        std::fs::write(
            &store.sessions_path,
            b"theme = \"retro\"\n[[session]]\nname = \"external\"\n",
        )
        .unwrap();
        let baseline = store.session_baseline();
        let prepared = Store::prepare_encryption(
            &store.sessions_path,
            false,
            "",
            Some("new-secret"),
            baseline,
        )
        .unwrap();
        assert!(store.apply_encryption(prepared).is_err());
        assert!(store.sessions_conflicted());
        store.save().unwrap();
        assert!(std::fs::read_to_string(&store.sessions_path)
            .unwrap()
            .contains("external"));
    }

    #[test]
    fn an_encrypted_replacement_with_the_same_password_is_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.set_encryption("", Some("master-one")).unwrap();

        let other_dir = tempfile::tempdir().unwrap();
        let mut other = Store::load_from(other_dir.path(), false);
        let mut session = Session::new(Protocol::Ssh);
        session.name = "external-secret".into();
        other.sessions.push(session);
        other.set_encryption("", Some("master-one")).unwrap();
        let replacement = std::fs::read(&other.sessions_path).unwrap();
        std::fs::write(&store.sessions_path, &replacement).unwrap();

        let baseline = store.session_baseline();
        let prepared = Store::prepare_encryption(
            &store.sessions_path,
            true,
            "master-one",
            Some("master-two"),
            baseline,
        )
        .unwrap();
        assert!(store.apply_encryption(prepared).is_err());
        assert!(store.sessions_conflicted());
        store.save().unwrap();
        assert_eq!(std::fs::read(&store.sessions_path).unwrap(), replacement);
    }

    #[test]
    fn finish_refuses_a_restored_session_history_pair() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.set_encryption("", Some("master-one")).unwrap();
        // Simulate an enable whose history migration is still pending.
        store.history_migration_pending = true;
        store.history_migration_old = Some(None);
        let restored_sessions = b"restored sessions".to_vec();
        let restored_history = b"restored history".to_vec();
        std::fs::write(&store.sessions_path, &restored_sessions).unwrap();
        std::fs::write(dir.path().join("history.toml"), &restored_history).unwrap();
        assert!(store.finish_encryption_pending().is_err());
        assert!(store.sessions_conflicted());
        assert_eq!(
            std::fs::read(&store.sessions_path).unwrap(),
            restored_sessions
        );
        assert_eq!(
            std::fs::read(dir.path().join("history.toml")).unwrap(),
            restored_history
        );
    }

    #[test]
    fn apply_refuses_a_restored_history_before_touching_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = crate::history::History::default();
        history.push("original history");
        history.save_to(dir.path()).unwrap();
        let _ = crate::history::History::load_from(dir.path());
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.decline_encryption().unwrap();
        let baseline = store.session_baseline();
        let prepared = Store::prepare_encryption(
            &store.sessions_path,
            false,
            "",
            Some("new-secret"),
            baseline,
        )
        .unwrap();
        let sessions_before = std::fs::read(&store.sessions_path).unwrap();
        let restored = b"restored history".to_vec();
        std::fs::write(dir.path().join("history.toml"), &restored).unwrap();
        assert!(store.apply_encryption(prepared).is_err());
        assert!(store.sessions_conflicted());
        assert_eq!(std::fs::read(&store.sessions_path).unwrap(), sessions_before);
        assert_eq!(
            std::fs::read(dir.path().join("history.toml")).unwrap(),
            restored
        );
    }

    #[test]
    fn a_wrong_current_password_is_not_a_source_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.set_encryption("", Some("master-one")).unwrap();
        let baseline = store.session_baseline();
        assert!(Store::prepare_encryption(
            &store.sessions_path,
            true,
            "wrong-password",
            Some("master-two"),
            baseline,
        )
        .is_err());
        assert!(!store.sessions_conflicted());
        store.save().unwrap();
    }

    #[test]
    fn a_file_that_appears_before_apply_is_a_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        store.config.session_encryption_prompted = true;
        let baseline = store.session_baseline();
        let prepared = Store::prepare_encryption(
            &store.sessions_path,
            false,
            "",
            Some("new-secret"),
            baseline,
        )
        .unwrap();
        std::fs::write(&store.sessions_path, b"appeared").unwrap();
        assert!(store.apply_encryption(prepared).is_err());
        assert!(store.sessions_conflicted());
        store.save().unwrap();
        assert_eq!(std::fs::read(&store.sessions_path).unwrap(), b"appeared");
    }

    #[test]
    fn a_stale_unlock_result_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.set_encryption("", Some("master-one")).unwrap();
        let mut reopened = Store::load_from(dir.path(), false);
        assert!(reopened.sessions_locked());
        let unlocked = Store::unlock_file(&reopened.sessions_path, "master-one").unwrap();
        std::fs::write(&reopened.sessions_path, b"changed after the KDF").unwrap();
        assert!(
            reopened.apply_unlock(unlocked).is_err(),
            "an unlock installed a snapshot the file no longer had"
        );
        assert!(reopened.sessions_locked());
    }

    #[test]
    fn migration_locked_writes_and_password_rotation_preserve_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        write_toml(
            &store.sessions_path,
            &SessionsFile {
                session: store.sessions.clone(),
                folder: Vec::new(),
                history_key: None,
            },
        )
        .unwrap();
        let original = std::fs::read(&store.sessions_path).unwrap();
        let mut store = Store::load_from(dir.path(), false);
        assert!(store.needs_encryption_prompt());
        store.save().unwrap();
        assert_eq!(std::fs::read(&store.sessions_path).unwrap(), original);
        store.set_encryption("", Some("master-one")).unwrap();
        let sealed = std::fs::read(&store.sessions_path).unwrap();
        assert!(vault::is_encrypted(&sealed));
        assert!(!sealed.windows(17).any(|w| w == b"connection-secret"));
        let mut locked = Store::load_from(dir.path(), false);
        assert!(locked.sessions_locked());
        assert!(!locked.needs_encryption_prompt());
        assert!(locked.sessions.is_empty());
        seed(&mut locked);
        locked.config.font_size = 20.0;
        locked.save().unwrap();
        assert_eq!(std::fs::read(&locked.sessions_path).unwrap(), sealed);
        assert!(locked.unlock("incorrect").is_err());
        assert!(locked.sessions_locked());
        assert!(locked.set_encryption("", None).is_err());
        locked.unlock("master-one").unwrap();
        assert_eq!(locked.sessions, store.sessions);
        assert!(locked
            .set_encryption("incorrect", Some("master-two"))
            .is_err());
        assert_eq!(std::fs::read(&locked.sessions_path).unwrap(), sealed);
        locked
            .set_encryption("master-one", Some("master-two"))
            .unwrap();
        let mut reopened = Store::load_from(dir.path(), false);
        assert!(reopened.unlock("master-one").is_err());
        reopened.unlock("master-two").unwrap();
        reopened.sessions[0].host = "updated.example".into();
        reopened.save().unwrap();
        let mut reopened = Store::load_from(dir.path(), false);
        reopened.unlock("master-two").unwrap();
        assert_eq!(reopened.sessions[0].host, "updated.example");
        reopened.set_encryption("master-two", None).unwrap();
        let plain = Store::load_from(dir.path(), false);
        assert!(!plain.sessions_encrypted());
        assert!(!plain.needs_encryption_prompt());
        assert_eq!(plain.sessions, reopened.sessions);
        let config = std::fs::read_to_string(plain.config_path).unwrap();
        for secret in ["master-one", "master-two", "connection-secret"] {
            assert!(!config.contains(secret));
        }
        // config.toml, sessions.toml and the last-known-good config.bak.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn the_vault_key_encrypts_history_and_survives_password_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        let mut history = crate::history::History::default();
        history.push("echo history-secret");
        history.save_to(dir.path()).unwrap();

        store.set_encryption("", Some("master-one")).unwrap();
        assert!(
            crate::history::is_encrypted(dir.path()),
            "enabling the vault left the command history in clear text"
        );
        let first_key = store.history_key().unwrap().to_hex();

        let mut locked = Store::load_from(dir.path(), false);
        assert!(locked.sessions_locked());
        assert!(locked.history_key().is_none(), "a locked vault has no key");
        locked.unlock("master-one").unwrap();
        assert_eq!(locked.history_key().unwrap().to_hex(), first_key);

        // A password change re-wraps this key inside sessions.toml; the
        // history ciphertext itself is untouched.
        locked
            .set_encryption("master-one", Some("master-two"))
            .unwrap();
        let mut reopened = Store::load_from(dir.path(), false);
        reopened.unlock("master-two").unwrap();
        assert_eq!(reopened.history_key().unwrap().to_hex(), first_key);
        let opened = crate::history::History::load_from_with_key(
            dir.path(),
            reopened.history_key().as_ref(),
        );
        assert_eq!(opened.len(), 1);
        assert_eq!(
            opened.recent().next().map(String::as_str),
            Some("echo history-secret")
        );

        reopened.set_encryption("master-two", None).unwrap();
        assert!(!crate::history::is_encrypted(dir.path()));
        assert!(reopened.history_key().is_none());
        assert_eq!(crate::history::History::load_from(dir.path()).len(), 1);
    }

    #[test]
    fn a_failed_history_rotation_never_writes_sessions_in_clear_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        // A directory at the history path makes the rotation fail after the
        // encrypted session file has already been replaced.
        std::fs::create_dir(dir.path().join("history.toml")).unwrap();

        assert!(store.set_encryption("", Some("master-one")).is_err());
        assert!(store.encryption_committed(), "the new password did not commit");
        assert!(
            store.sessions_encrypted(),
            "the store fell back to plaintext after a failed history rotation"
        );
        store.save().unwrap();
        let data = std::fs::read(&store.sessions_path).unwrap();
        assert!(vault::is_encrypted(&data), "sessions were written in clear text");
        assert!(
            !String::from_utf8_lossy(&data).contains("history_key"),
            "the history key leaked into a plaintext session file"
        );

        // Remove the obstacle and retry from a fresh Store after restarting:
        // the pending flag must be rebuilt from the plaintext history on disk,
        // even though the session key is unchanged.
        std::fs::remove_dir(dir.path().join("history.toml")).unwrap();
        let mut plain = crate::history::History::default();
        plain.push("echo history");
        plain.save_to(dir.path()).unwrap();
        let mut reopened = Store::load_from(dir.path(), false);
        assert!(reopened.sessions_locked());
        reopened.unlock("master-one").unwrap();
        assert!(reopened.history_migration_pending);
        reopened
            .set_encryption("master-one", Some("master-one"))
            .expect("the pending history migration did not retry after restart");
        assert!(crate::history::is_encrypted(dir.path()));

        let mut final_store = Store::load_from(dir.path(), false);
        assert!(final_store.sessions_locked());
        final_store.unlock("master-one").unwrap();
        assert_eq!(final_store.sessions[0].name, "production-secret");
    }

    #[test]
    fn encryption_does_not_replace_an_unreadable_config() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        // This is the state Store::load leaves when config.toml is damaged
        // and no good backup exists: settings are temporary, the file is
        // preserved for repair.
        store.config_write_blocked = true;
        store
            .set_encryption("", Some("master-one"))
            .expect("the session migration should still be allowed");
        assert!(
            !store.config_path.exists(),
            "the unreadable config was replaced with defaults"
        );
        assert!(vault::is_encrypted(&std::fs::read(&store.sessions_path).unwrap()));
    }

    #[test]
    fn a_read_only_load_does_not_queue_a_config_backup() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), b"theme = \"paper\"\n").unwrap();
        let store = Store::load_inner(dir.path(), false);
        assert!(store.is_read_only());
        assert!(
            !dir.path().join("config.toml.bak").exists(),
            "a read-only load queued a settings backup"
        );
    }

    #[test]
    fn a_read_only_window_never_writes_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.make_read_only();
        store.save().unwrap();
        store.save_async().unwrap();
        assert!(!store.sessions_path.exists(), "a read-only window wrote sessions");
        assert!(
            !store.config_path.exists(),
            "a read-only window wrote settings"
        );
    }

    #[test]
    fn a_plaintext_store_refuses_to_serialize_a_history_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        seed(&mut store);
        store.history_key = Some(vault::Key::random().unwrap());
        assert!(
            store.save().is_err(),
            "a history key was written into a plaintext sessions file"
        );
        assert!(
            !store.sessions_path.exists() || std::fs::read(&store.sessions_path).unwrap().is_empty(),
            "a plaintext session file was created"
        );
    }

    #[test]
    fn a_session_debug_does_not_print_its_password() {
        let mut session = Session::new(Protocol::Ssh);
        session.password = zeroize::Zeroizing::new("hunter2".to_string());
        let printed = format!("{session:?}");
        assert!(!printed.contains("hunter2"), "password leaked: {printed}");
    }

    #[test]
    fn a_bad_config_falls_back_to_the_last_good_copy() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.theme = Theme::Retro;
        config.font_size = 17.5;
        config.lock_password_hash = "a".repeat(64);
        config.lock_password_salt = "b".repeat(32);
        std::fs::write(
            dir.path().join("config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();

        // The first load queues the backup; wait for the worker before
        // corrupting the live file.
        let first = Store::load_from(dir.path(), false);
        assert_eq!(first.config.theme, Theme::Retro);
        assert!(crate::persist::flush_path(
            &dir.path().join("config.toml.bak"),
            std::time::Duration::from_secs(60)
        ));

        std::fs::write(
            dir.path().join("config.toml"),
            "theme = \"retro\"\n[broken",
        )
        .unwrap();

        let mut recovered = Store::load_from(dir.path(), false);
        assert_eq!(recovered.config.theme, Theme::Retro);
        assert_eq!(recovered.config.font_size, 17.5);
        assert_eq!(recovered.config.lock_password_hash, "a".repeat(64));
        assert!(recovered.config_writable());
        assert!(dir.path().join("config.toml.bad").exists());

        recovered.save().unwrap();
        let saved: Config = toml::from_str(
            &std::fs::read_to_string(dir.path().join("config.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.theme, Theme::Retro);
        assert_eq!(saved.lock_password_hash, "a".repeat(64));
    }

    #[test]
    fn a_direct_save_does_not_overwrite_a_restored_config() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.lock_after_minutes = 17;
        std::fs::write(
            dir.path().join("config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
        let mut store = Store::load_from(dir.path(), false);
        let restored = b"lock_after_minutes = 3\n".to_vec();
        std::fs::write(dir.path().join("config.toml"), &restored).unwrap();
        store.save().unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("config.toml")).unwrap(),
            restored
        );
        assert!(!store.config_writable());
    }

    #[test]
    fn a_bad_config_without_a_backup_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let broken = b"theme = \"retro\"\n[broken";
        std::fs::write(dir.path().join("config.toml"), broken).unwrap();

        let mut store = Store::load_from(dir.path(), false);
        assert!(!store.config_writable());
        assert!(store.config_error.is_some());
        assert_eq!(store.config, Config::default());

        store.save().unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("config.toml")).unwrap(),
            broken
        );
        assert!(dir.path().join("config.toml.bad").exists());
    }

    #[test]
    fn an_unknown_enum_value_does_not_discard_the_rest_of_the_config() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "theme = \"neon\"\nfont_size = 17.0\nlock_password_hash = \"abc\"\n",
        )
        .unwrap();

        let store = Store::load_from(dir.path(), false);
        assert_eq!(store.config.theme, Theme::default());
        assert_eq!(store.config.font_size, 17.0);
        assert_eq!(store.config.lock_password_hash, "abc");
        assert!(store.config_writable());
    }

    #[test]
    fn corrupt_or_unreadable_files_are_never_replaced() {
        for bytes in [
            b"password = secret\ninvalid TOML".as_slice(),
            b"myterm-session-vault\0truncated",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sessions.toml");
            std::fs::write(&path, bytes).unwrap();
            let mut store = Store::load_from(dir.path(), false);
            seed(&mut store);
            store.save().unwrap();
            assert_eq!(std::fs::read(path).unwrap(), bytes);
            assert!(!store.needs_encryption_prompt());
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sessions.toml")).unwrap();
        let mut store = Store::load_from(dir.path(), false);
        assert!(!store.sessions_writable());
        seed(&mut store);
        store.save().unwrap();
        assert!(store.sessions_path.is_dir());
    }

    /// A config written before the themes were consolidated still loads.
    ///
    /// Nine looks collapsed into four. A user's `config.toml` still says
    /// `theme = "light"` or `"midnight"`, and silently resetting that to the
    /// default would look like the setting had been forgotten.
    #[test]
    fn the_old_theme_names_still_load_as_the_nearest_look() {
        let cases = [
            ("light", Theme::Paper),
            ("sepia", Theme::Paper),
            ("midnight", Theme::Modern),
            ("dark", Theme::Plain),
            ("oled", Theme::Modern),
            ("nord", Theme::Modern),
            ("dracula", Theme::Modern),
            ("frostice", Theme::Modern),
            ("frostslate", Theme::Modern),
        ];
        for (written, expected) in cases {
            #[derive(Deserialize)]
            struct One {
                theme: Theme,
            }
            let parsed = toml::from_str::<One>(&format!("theme = \"{written}\"\n"))
                .unwrap_or_else(|e| panic!("{written}: {e}"))
                .theme;
            assert_eq!(parsed, expected, "{written} should map to {expected:?}");
        }

        // The four current names round-trip as themselves.
        for look in [Theme::Plain, Theme::Modern, Theme::Retro, Theme::Paper] {
            let text = format!("theme = \"{}\"\n", match look {
                Theme::Plain => "plain",
                Theme::Modern => "modern",
                Theme::Retro => "retro",
                Theme::Paper => "paper",
            });
            #[derive(Deserialize)]
            struct One {
                theme: Theme,
            }
            let parsed = toml::from_str::<One>(&text).unwrap().theme;
            assert_eq!(parsed, look);
        }
    }

    /// A theme and a palette of opposite brightness must not be drawn together.
    ///
    /// The two are separate settings, so `theme = "light"` with
    /// `palette = "myterm Dark"` was reachable - and produced a white sidebar
    /// beside a black terminal, which reads as two applications rather than
    /// one. The palette is swapped for the theme's own in that case.
    #[test]
    fn a_palette_of_the_wrong_brightness_is_replaced_by_the_themes_own() {
        let mut config = Config::default();

        config.theme = Theme::Paper;
        config.palette = "myterm Dark".into();
        assert!(config.palette_was_overridden(), "dark palette under a light theme");
        assert!(
            !config.palette().is_dark(),
            "the light theme has to get a light palette"
        );

        config.theme = Theme::Modern;
        config.palette = "myterm Light".into();
        assert!(config.palette_was_overridden(), "light palette under a dark theme");
        assert!(config.palette().is_dark(), "a dark theme keeps a dark ground");

        // A pair that already agrees is left exactly as chosen.
        config.theme = Theme::Modern;
        config.palette = "myterm Dark".into();
        assert!(!config.palette_was_overridden());
        assert_eq!(config.palette().background, [0x0d, 0x15, 0x20]);
    }

    /// Every built-in preset is classified by its actual background, so a
    /// palette added later is covered without being named here.
    #[test]
    fn every_palette_knows_which_ground_it_belongs_on() {
        for name in Palette::names() {
            let palette = Palette::preset(name);
            let expected_dark = palette.background[0] < 0x80 && palette.background[1] < 0x80;
            assert_eq!(
                palette.is_dark(),
                expected_dark,
                "{name} is classified against its own background"
            );
        }
    }

    /// Arguably the important half: every theme gets a palette it can live with.
    #[test]
    fn every_theme_pairs_with_a_matching_palette() {
        for theme in [Theme::Plain, Theme::Modern, Theme::Retro, Theme::Paper] {
            let palette = Palette::preset(theme.default_palette());
            assert!(
                palette.suits(theme),
                "{theme:?} is paired with a palette of the wrong brightness"
            );
        }
    }

    /// An empty folder has to survive a save and a reload.
    ///
    /// It exists only so a bookmark can be dropped into it, so if the file
    /// forgot it the drop target would vanish on the next launch.
    #[test]
    fn an_empty_folder_is_saved_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        store.ensure_folder("Clients/Production");
        store.save().unwrap();

        let reopened = Store::load_from(dir.path(), false);
        // Both levels are stored, because a child cannot be shown without its
        // parent and the store is what the tree is built from.
        assert!(reopened.folders.contains(&"Clients".to_string()));
        assert!(reopened.folders.contains(&"Clients/Production".to_string()));
        assert!(reopened.folders().contains(&"Clients/Production".to_string()));
    }

    /// Creating the same folder twice must not duplicate it.
    #[test]
    fn creating_a_folder_twice_keeps_one_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        store.ensure_folder("Ops");
        store.ensure_folder("Ops");
        store.ensure_folder("/Ops/");
        let count = store.folders.iter().filter(|f| *f == "Ops").count();
        assert_eq!(count, 1);
    }

    /// Dropping a bookmark onto a folder files it there, and doing it again
    /// reports no change so the file is not rewritten for nothing.
    #[test]
    fn a_session_moves_between_folders() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        store.sessions.push(Session::new(Protocol::Ssh));
        assert!(store.move_session(0, "Clients"));
        assert_eq!(store.sessions[0].folder, "Clients");
        assert!(!store.move_session(0, "Clients"), "already there");
        // Dropping on the blank panel takes it back to the top level.
        assert!(store.move_session(0, ""));
        assert!(store.sessions[0].folder.is_empty());
    }

    /// A drop on another bookmark moves the dragged one to that gap and into
    /// the target's folder, which is what the tree shows.
    #[test]
    fn reordering_a_session_takes_the_target_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        for name in ["first", "second", "third"] {
            let mut session = Session::new(Protocol::Ssh);
            session.name = name.to_string();
            store.sessions.push(session);
        }
        store.sessions[0].folder = "Ops".to_string();
        store.sessions[2].folder = "Ops".to_string();
        let names = |store: &Store| -> Vec<String> {
            store.sessions.iter().map(|s| s.name.clone()).collect()
        };

        // `second` is dropped after `third`: highest gap, Ops folder.
        assert!(store.reorder_session(1, 3, Some("Ops")));
        assert_eq!(names(&store), ["first", "third", "second"]);
        assert_eq!(store.sessions[2].folder, "Ops");
        // Dropping it back in the same gap and folder is not a change.
        assert!(!store.reorder_session(2, 3, Some("Ops")));
    }

    /// Deleting a folder takes its stored entry with it, and a rename moves it.
    #[test]
    fn deleting_a_folder_removes_it_and_renaming_moves_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::load_from(dir.path(), false);
        store.ensure_folder("Old/Child");
        store.rename_folder("Old", "New");
        assert!(store.folders.contains(&"New".to_string()));
        assert!(store.folders.contains(&"New/Child".to_string()));
        store.delete_folder("New");
        assert!(store.folders.is_empty(), "the folder and its child are gone");
    }
}
