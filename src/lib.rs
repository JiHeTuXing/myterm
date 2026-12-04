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
pub mod history;
pub mod i18n;
pub mod icon;
#[cfg(windows)]
pub mod instance;
pub mod jumpserver;
pub mod line_drawing;
pub mod recovery;
pub mod session_state;
#[cfg(unix)]
pub mod single_instance;
pub mod shortcuts;
pub mod ssh;
pub mod startup;
pub mod terminal;
pub mod ui;
pub mod util;
pub mod watchdog;
mod vault;

/// Things every binary and UI module needs.
pub mod prelude {
    pub use crate::config::{Config, Protocol, Session, Store};
    pub use crate::ssh::client::{ConnectOptions, Connection, Prompter, TermEvent, TermSink};
    pub use crate::terminal::Emulator;
    pub use crate::util::{human_size, human_time};
}
