//! Desktop launch arguments, including JumpServer Client's argument templates.

use std::path::PathBuf;

use clap::{ArgGroup, Parser};
use serde::{Deserialize, Serialize};

use crate::config::{Config, Protocol, Session, APP_VERSION, APP_VERSION_LONG};

/// What to open automatically when the window appears.
/// Deliberately has no Debug implementation: connection credentials are private.
#[derive(Default, Clone)]
pub struct Startup {
    pub session: Option<String>,
    pub host: Option<String>,
    pub connection: Option<Session>,
    /// This launch is the watchdog restarting a frozen window.
    ///
    /// The layout and the list of sessions that were connected come from
    /// `recover.toml`; the ordinary args are ignored, because whatever the
    /// frozen window was showing is what has to come back.
    pub recover: bool,
    /// This launch is the safe-mode retry after the first window did not
    /// appear. It turns XIM off for this run and tells the user so.
    pub safe_mode: bool,
    /// The desktop input method was disabled for this launch: either by the
    /// setting, by safe mode, or because the startup probe could not get an
    /// answer from it.
    pub ime_disabled: bool,
    /// This window may read the profile but must not write it.
    ///
    /// JumpServer launches are exempt from the single-instance lock, and a
    /// launch that could not take the lock still opens. Either can overwrite a
    /// profile owned by another window.
    pub read_only: bool,
}

#[derive(Parser, Serialize, Deserialize)]
#[command(name = "myterm", version = APP_VERSION, long_version = APP_VERSION_LONG,
    about = "SSH / SFTP client")]
#[command(group(ArgGroup::new("destination").args(["host", "hostname"])))]
pub struct Args {
    /// Open a saved session by name on startup
    #[arg(short, long, conflicts_with = "destination")]
    session: Option<String>,
    /// Connect to [user@]host on startup
    host: Option<String>,
    /// Explicit host (for external client integrations)
    #[arg(long = "host")]
    hostname: Option<String>,
    /// Login user; overrides the user in [user@]host
    #[arg(short = 'l', long, requires = "destination")]
    username: Option<String>,
    /// SSH port
    #[arg(short, long, requires = "destination", value_parser = clap::value_parser!(u16).range(1..))]
    port: Option<u16>,
    /// OpenSSH private key file
    #[arg(short = 'i', long, requires = "destination")]
    identity: Option<PathBuf>,
    /// Connection password or temporary token (visible in the process arguments)
    #[arg(long, requires = "destination", allow_hyphen_values = true)]
    password: Option<String>,
    /// Do not try ssh-agent / Pageant
    #[arg(long, requires = "destination")]
    no_agent: bool,
    /// Tab title
    #[arg(long, requires = "destination")]
    name: Option<String>,
    /// Run with an isolated settings directory (sessions, layout, history)
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,
    /// Open the SFTP file browser instead of an interactive SSH terminal
    #[arg(long, requires = "destination")]
    sftp: bool,
    /// Temporary JumpServer gateway connection; disables agent and monitoring
    #[arg(long, requires = "destination", conflicts_with = "identity")]
    jumpserver: bool,
    /// Restart after a frozen window: restore the saved layout and reconnect.
    ///
    /// Set by the watchdog, never by a user. Hidden from `--help` because it
    /// consumes a file the user did not write.
    #[arg(long, hide = true)]
    recover: bool,
    /// Retry the window without XIM after the first attempt drew no frame.
    ///
    /// Set by the startup guard, never by a user.
    #[serde(default)]
    #[arg(long, hide = true)]
    safe_mode: bool,
    /// Internal: check whether the desktop input method answers, then exit.
    ///
    /// This is a fresh process, so it can call `XOpenIM` without forking a
    /// multithreaded GUI; the parent kills it if it does not answer.
    #[serde(default)]
    #[arg(long, hide = true)]
    probe_ime: bool,
    /// Ask a running myterm for a state dump.
    ///
    /// `myterm --dump-state` uses the pid recorded by the single-instance
    /// lock; `myterm --dump-state 1234` names one explicitly. The request is a
    /// file in the settings directory, not a signal: an older myterm has no
    /// handler and a recycled pid can be any process. Hidden from `--help`
    /// because it is a diagnostic tool, not a way to start a window.
    #[serde(default)]
    #[arg(
        long,
        hide = true,
        value_name = "PID",
        num_args = 0..=1,
        default_missing_value = "0"
    )]
    dump_state: Option<u32>,
}

impl Args {
    pub fn is_jumpserver(&self) -> bool {
        self.jumpserver
    }

    /// The isolated settings profile requested on the command line.
    pub fn profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    /// Whether this launch asks for a particular connection.
    ///
    /// A second launch with a destination is a request for *that* session, not
    /// a stray click: `myterm ssh://host` or `myterm -s prod` must open a
    /// window even when one is already running. Only a launch with nothing to
    /// say - which is what a user clicking the icon twice produces - is
    /// refused.
    pub fn asks_to_connect(&self) -> bool {
        self.session.is_some() || self.host.is_some() || self.hostname.is_some()
    }

    /// Whether the startup guard asked for a second, XIM-free attempt.
    pub fn is_safe_mode(&self) -> bool {
        self.safe_mode
    }

    /// Whether this launch is a watchdog recovery.
    pub fn is_recover(&self) -> bool {
        self.recover
    }

    /// Whether this is the short-lived input-method probe process.
    pub fn is_ime_probe(&self) -> bool {
        self.probe_ime
    }

    /// The pid a `--dump-state` request should target, if this launch is one.
    pub fn dump_state_target(&self) -> Option<u32> {
        self.dump_state
    }

    /// Probe the desktop input method in this process.
    ///
    /// Only the short-lived `--probe-ime` process calls this: it is fresh, so
    /// `XOpenIM` can block here without touching the GUI process. A missing
    /// `XMODIFIERS` means no external input method was configured.
    #[cfg(target_os = "linux")]
    pub fn probe_input_method_once() -> bool {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let Some(modifiers) = std::env::var_os("XMODIFIERS") else {
            return true;
        };
        if modifiers.is_empty() {
            return true;
        }
        let Ok(modifiers) = CString::new(modifiers.as_bytes()) else {
            return false;
        };
        let display = std::env::var_os("DISPLAY").unwrap_or_default();
        let Ok(display) = CString::new(display.as_bytes()) else {
            return false;
        };

        // Match winit's locale setup closely enough that a working desktop is
        // not reported broken just because the probe skipped it.
        unsafe {
            libc::setlocale(libc::LC_CTYPE, b"\0".as_ptr() as *const _);
        }
        let parent = unsafe { libc::getppid() };
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            // The GUI may exec into a restart while the probe is stuck; the
            // parent pid survives exec, so PDEATHSIG alone would not stop this
            // helper. A hard alarm caps it even then.
            libc::alarm(5);
        }
        if unsafe { libc::getppid() } != parent {
            return false;
        }
        input_method_probe_child(&display, &modifiers) == 0
    }

    /// Ask a fresh helper process whether the input method answers.
    ///
    /// The GUI never forks its multithreaded image: it starts a new `myterm
    /// --probe-ime`, waits a bounded time, and kills it if it is wedged. A
    /// helper that cannot be started is treated as "unknown, keep XIM" so a
    /// launcher/environment problem does not silently disable Chinese input.
    #[cfg(target_os = "linux")]
    pub fn input_method_answers(limit: std::time::Duration) -> bool {
        use std::process::{Command, Stdio};
        use std::time::Instant;

        let exe = std::env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into());
        let Ok(mut child) = Command::new(exe)
            .arg("--probe-ime")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return true;
        };
        let deadline = Instant::now() + limit;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => {}
                Err(_) => return true,
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                // SIGKILL is not guaranteed to reap a process in an
                // uninterruptible syscall. Never block the GUI on it.
                let reap_deadline = Instant::now() + std::time::Duration::from_secs(1);
                while Instant::now() < reap_deadline {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                    }
                }
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn probe_input_method_once() -> bool {
        true
    }

    #[cfg(not(target_os = "linux"))]
    pub fn input_method_answers(_limit: std::time::Duration) -> bool {
        true
    }

    pub fn into_startup(self, config: &Config) -> Startup {
        let explicit_host = self.hostname.is_some();
        let destination = self.hostname.or(self.host);
        let connection = destination.as_ref().map(|destination| {
            let mut session = config.new_session(if self.sftp {
                Protocol::Sftp
            } else {
                Protocol::Ssh
            });
            // An explicit username keeps opaque gateway usernames intact, including '@'.
            if let Some(username) = self.username {
                session.username = username;
                session.host = if explicit_host {
                    destination.clone()
                } else {
                    destination
                        .rsplit_once('@')
                        .map_or(destination.as_str(), |(_, host)| host)
                        .into()
                };
            } else if let Some((username, host)) = destination.rsplit_once('@') {
                session.username = username.into();
                session.host = host.into();
            } else {
                session.host = destination.clone();
            }
            // Bracketed IPv6 is accepted without passing brackets to the resolver.
            if session.host.starts_with('[') && session.host.ends_with(']') {
                session.host = session.host[1..session.host.len() - 1].into();
            }
            if let Some(port) = self.port {
                session.port = port;
            }
            session.private_key = self
                .identity
                .map(|p| p.to_string_lossy().into())
                .unwrap_or_default();
            session.password = zeroize::Zeroizing::new(self.password.unwrap_or_default());
            session.use_agent = !self.no_agent && !self.jumpserver;
            session.jumpserver = self.jumpserver;
            if self.jumpserver {
                session.sftp_panel = self.sftp;
                session.auto_tunnels = false;
                session.tunnels.clear();
            }
            session.name = self.name.unwrap_or_else(|| {
                if self.jumpserver {
                    format!(
                        "JumpServer {} · {}:{}",
                        session.protocol.label(),
                        session.host,
                        session.port
                    )
                } else {
                    session.target()
                }
            });
            session
        });
        Startup {
            session: self.session,
            host: None,
            connection,
            recover: self.recover,
            safe_mode: self.safe_mode,
            ime_disabled: false,
            read_only: false,
        }
    }
}

/// The child half of [`Args::input_method_answers`].
///
/// Runs in the short-lived `--probe-ime` process, with its own Xlib display.
/// A return value other than 0 is only diagnostic; the parent treats any
/// non-zero exit as "not usable".
#[cfg(target_os = "linux")]
fn input_method_probe_child(
    display: &std::ffi::CStr,
    modifiers: &std::ffi::CStr,
) -> i32 {
    use std::ptr;

    // SAFETY: this runs in the short-lived `--probe-ime` process, which has
    // not started any threads. It uses only its own display and exits.
    unsafe {
        let Ok(xlib) = x11_dl::xlib::Xlib::open() else {
            return 2;
        };
        let display = (xlib.XOpenDisplay)(display.as_ptr());
        if display.is_null() {
            return 3;
        }
        (xlib.XSetLocaleModifiers)(modifiers.as_ptr());
        let im = (xlib.XOpenIM)(display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        let code = if im.is_null() {
            4
        } else {
            // Exercise the call that actually froze the field build: winit's
            // `send_xim_spot` is a synchronous XSetICValues to the XIM server.
            // A server can answer XOpenIM and still be wedged here, so opening
            // an input method is not enough evidence that IME is usable.
            //
            // This runs in the short-lived helper under `alarm(5)`; if the
            // call does not answer, the alarm kills the helper and the GUI
            // starts without XIM instead of blocking on its first composition.
            let style = (x11_dl::xlib::XIMPreeditNothing | x11_dl::xlib::XIMStatusNothing) as libc::c_ulong;
            let root = (xlib.XDefaultRootWindow)(display);
            let ic = (xlib.XCreateIC)(
                im,
                x11_dl::xlib::XNInputStyle_0.as_ptr() as *const _,
                style,
                x11_dl::xlib::XNClientWindow_0.as_ptr() as *const _,
                root,
                ptr::null_mut::<()>(),
            );
            if ic.is_null() {
                // No context of this style is not evidence that the server is
                // dead; winit may still create one with a style this probe did
                // not ask for. Keep IME and let the GUI try.
                0
            } else {
                let spot = x11_dl::xlib::XPoint { x: 0, y: 0 };
                let attrs = (xlib.XVaCreateNestedList)(
                    0,
                    x11_dl::xlib::XNSpotLocation_0.as_ptr() as *const _,
                    &spot,
                    ptr::null_mut::<()>(),
                );
                if attrs.is_null() {
                    // Allocation failed in the helper, not in the server.
                    0
                } else {
                    // The return value is an XIM error string, but a reply of
                    // any kind proves the server is answering. A hang never
                    // reaches this line; alarm(5) ends the helper.
                    (xlib.XSetICValues)(
                        ic,
                        x11_dl::xlib::XNPreeditAttributes_0.as_ptr() as *const _,
                        attrs,
                        ptr::null_mut::<()>(),
                    );
                    (xlib.XFree)(attrs as *mut _);
                    (xlib.XDestroyIC)(ic);
                    0
                }
            }
        };
        if !im.is_null() {
            (xlib.XCloseIM)(im);
        }
        (xlib.XCloseDisplay)(display);
        code
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jumpserver_template_passes_gateway_and_token_without_saved_session() {
        let args = Args::try_parse_from([
            "myterm",
            "--jumpserver",
            "--host=2001:db8::1",
            "--port=2222",
            "--username=JMS-token@domain",
            "--password=-token+/@=\"&",
        ])
        .unwrap();
        let startup = args.into_startup(&Config::default());
        assert!(startup.session.is_none());
        assert!(startup.host.is_none());
        let session = startup.connection.unwrap();
        assert_eq!(session.host, "2001:db8::1");
        assert_eq!(session.port, 2222);
        assert_eq!(session.username, "JMS-token@domain");
        assert_eq!(session.password.as_str(), "-token+/@=\"&");
        assert!(session.jumpserver);
        assert!(!session.sftp_panel);
        assert!(!session.use_agent);
        assert!(!session.auto_tunnels);
        assert!(!toml::to_string(&session).unwrap().contains("jumpserver"));
    }

    #[test]
    fn jumpserver_sftp_opens_file_browser_with_temporary_credentials() {
        let session = Args::try_parse_from([
            "myterm",
            "--jumpserver",
            "--sftp",
            "--host=gateway",
            "--username=JMS-token",
            "--password=temporary",
            "--port=2222",
        ])
        .unwrap()
        .into_startup(&Config::default())
        .connection
        .unwrap();
        assert_eq!(session.protocol, Protocol::Sftp);
        assert!(session.sftp_panel);
        assert!(session.jumpserver);
        assert!(!session.use_agent);
        assert!(!session.auto_tunnels);
        assert_eq!(session.password.as_str(), "temporary");
    }

    #[test]
    fn existing_modes_and_custom_port_key_still_work() {
        let config = Config::default();
        assert_eq!(
            Args::try_parse_from(["myterm", "--session", "Production"])
                .unwrap()
                .into_startup(&config)
                .session
                .as_deref(),
            Some("Production")
        );
        let session = Args::try_parse_from([
            "myterm",
            "user@[::1]",
            "-p",
            "2200",
            "-i",
            "key with spaces",
        ])
        .unwrap()
        .into_startup(&config)
        .connection
        .unwrap();
        assert_eq!(
            (
                session.username.as_str(),
                session.host.as_str(),
                session.port
            ),
            ("user", "::1", 2200)
        );
        assert_eq!(session.private_key, "key with spaces");
        assert!(!session.jumpserver);
        let session = Args::try_parse_from(["myterm", "old@host", "-l", "new"])
            .unwrap()
            .into_startup(&config)
            .connection
            .unwrap();
        assert_eq!(
            (session.username.as_str(), session.host.as_str()),
            ("new", "host")
        );
    }

    #[test]
    fn rejects_ambiguous_modes_and_invalid_ports() {
        for args in [
            vec!["myterm", "--session", "saved", "--host=h"],
            vec!["myterm", "h", "--host=h"],
            vec!["myterm", "--jumpserver"],
            vec!["myterm", "--password=token"],
            vec!["myterm", "h", "--port=0"],
            vec!["myterm", "h", "--port=65536"],
            vec!["myterm", "h", "--jumpserver", "-i", "key"],
        ] {
            assert!(Args::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn the_safe_retry_and_dump_switches_parse_without_opening_a_window() {
        let args = Args::try_parse_from(["myterm", "--safe-mode"]).unwrap();
        assert!(args.is_safe_mode());
        assert_eq!(args.dump_state_target(), None);

        let args = Args::try_parse_from(["myterm", "--dump-state"]).unwrap();
        assert_eq!(
            args.dump_state_target(),
            Some(0),
            "a bare --dump-state must mean the pid in the instance lock"
        );

        let args = Args::try_parse_from(["myterm", "--dump-state", "4321"]).unwrap();
        assert_eq!(args.dump_state_target(), Some(4321));
    }
}
