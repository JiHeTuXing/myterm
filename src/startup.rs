//! Desktop launch arguments, including JumpServer Client's argument templates.

use std::path::PathBuf;

use clap::{ArgGroup, Parser};
use serde::{Deserialize, Serialize};

use crate::config::{Config, Protocol, Session, APP_VERSION};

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
}

#[derive(Parser, Serialize, Deserialize)]
#[command(name = "myterm", version = APP_VERSION,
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
    /// Send SIGUSR1 to a running myterm so its watchdog writes a state dump.
    ///
    /// `myterm --dump-state` uses the pid recorded by the single-instance
    /// lock; `myterm --dump-state 1234` names one explicitly. Hidden from
    /// `--help` because it is a diagnostic tool, not a way to start a window.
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

    /// The pid a `--dump-state` request should signal, if this launch is one.
    pub fn dump_state_target(&self) -> Option<u32> {
        self.dump_state
    }

    /// Ask the desktop input method whether it can open, without putting the
    /// UI thread's Xlib connection at risk.
    ///
    /// `XOpenIM` is the one call on the startup path that can wait for ever:
    /// when fcitx (or another XIM server) is wedged it parks the caller in
    /// `ppoll` with no timeout. Doing that on the main connection is exactly
    /// the 12-04 freeze. The probe therefore runs in a forked child with its
    /// own `Display`; the parent waits a couple of seconds and kills it. A
    /// child that cannot finish in time means "do not use XIM this run", and
    /// `main` clears `XMODIFIERS` before winit ever reads it.
    ///
    /// A missing `XMODIFIERS` means no external input method was configured:
    /// the answer is `true` and there is nothing to disable.
    #[cfg(target_os = "linux")]
    pub fn input_method_answers(limit: std::time::Duration) -> bool {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::time::Instant;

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

        // SAFETY: this runs from `main` before eframe has created a thread.
        // The child only talks to its own Xlib connection and then `_exit`s;
        // it never returns into the post-fork image of a threaded program.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            // A probe that cannot be started must not disable a working IME.
            return true;
        }
        if pid == 0 {
            let code = input_method_probe_child(&display, &modifiers);
            unsafe { libc::_exit(code) };
        }

        let deadline = Instant::now() + limit;
        loop {
            let mut status = 0;
            let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if waited == pid {
                // Exit code 0: XOpenIM returned and was closed cleanly.
                return status == 0;
            }
            if waited < 0 {
                // EINTR or a vanished child: try once more on the next tick
                // unless the deadline has passed.
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                // The child is stuck in XOpenIM or in the X connection.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, &mut status, 0);
                }
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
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
            session.password = self.password.unwrap_or_default();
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
        }
    }
}

/// The child half of [`Args::input_method_answers`].
///
/// Runs after `fork`, with its own Xlib display. A return value other than 0
/// is only diagnostic; the parent treats any non-zero exit as "not usable".
#[cfg(target_os = "linux")]
fn input_method_probe_child(display: &std::ffi::CStr, modifiers: &std::ffi::CStr) -> i32 {
    use std::ptr;

    // SAFETY: the fork happened before eframe created any threads; this
    // function uses only its own display and exits without unwinding.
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
            (xlib.XCloseIM)(im);
            0
        };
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
        assert_eq!(session.password, "-token+/@=\"&");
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
        assert_eq!(session.password, "temporary");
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
