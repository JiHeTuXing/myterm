//! myterm: an SSH / SFTP client with a tabbed terminal and an SFTP file
//! browser.
//!
//! The crate is split in three layers:
//!
//! * [`config`] - persisted sessions and settings (the session browser data).
//! * [`ssh`] - the SSH engine: connection actor, SFTP, transfers.
//! * [`terminal`] - UI-agnostic VT100 emulation, key and mouse encoding.
//! * [`icon`] - the painted application icon, shared with `build.rs`.
//! * [`line_drawing`] - the DEC special graphics set, turned into box characters.
//! * [`session_state`] - the tabs and splits that were on screen when the
//!   program last closed, so they can be put back.
//! * [`recovery`] - detecting a frozen window, saving its layout, and starting
//!   a fresh process that reconnects.
//! * [`ui`] - the egui/eframe front-end (tabs, sidebar, file browser, dialogs).

pub mod config;
#[cfg(unix)]
pub mod daemon;
#[cfg(unix)]
pub mod handoff;
pub mod history;
pub mod i18n;
pub mod icon;
#[cfg(windows)]
pub mod instance;
pub mod jumpserver;
pub mod line_drawing;
pub mod persist;
pub mod recovery;
pub mod session_state;
pub mod shortcuts;
#[cfg(unix)]
pub mod single_instance;
pub mod ssh;
pub mod startup;
pub mod terminal;
pub mod ui;
pub mod util;
mod vault;
pub mod watchdog;

/// Serialises tests that rewrite process-wide environment variables.
///
/// `MYTERM_HOME` is read by both the watchdog and the recovery layer; a test
/// in one module must not overwrite the sandbox of a test in the other while
/// it is writing a report.
#[cfg(test)]
pub(crate) static TEST_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Things every binary and UI module needs.
pub mod prelude {
    pub use crate::config::{Config, Protocol, Session, Store};
    pub use crate::ssh::client::{ConnectOptions, Connection, Prompter, TermEvent, TermSink};
    pub use crate::terminal::Emulator;
    pub use crate::util::{human_size, human_time};
}
