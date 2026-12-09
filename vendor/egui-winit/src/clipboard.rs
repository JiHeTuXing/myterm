use raw_window_handle::RawDisplayHandle;

/// Handles interfacing with the OS clipboard.
///
/// If the "clipboard" feature is off, or we cannot connect to the OS clipboard,
/// then a fallback clipboard that just works within the same app is used instead.
pub struct Clipboard {
    #[cfg(all(
        not(any(target_os = "android", target_os = "ios")),
        feature = "arboard",
    ))]
    arboard: Option<arboard::Clipboard>,

    #[cfg(all(
        any(
            target_os = "linux",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ),
        feature = "smithay-clipboard"
    ))]
    smithay: Option<smithay_clipboard::Clipboard>,

    /// Fallback manual clipboard.
    clipboard: String,

    /// A read that is still running past its deadline, with the backend handle
    /// it borrowed.
    ///
    /// The handle lives on the helper thread while the read is in flight, so it
    /// cannot simply be dropped when the deadline passes: losing it would leave
    /// `arboard`/`smithay` at `None`, and every later copy would go to the
    /// in-process fallback and never reach the desktop clipboard. The receiver
    /// is kept instead, and the next call collects the handle without waiting.
    #[cfg(all(
        any(
            target_os = "linux",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ),
        feature = "smithay-clipboard"
    ))]
    pending_smithay: Option<
        std::sync::mpsc::Receiver<(smithay_clipboard::Clipboard, Result<String, String>)>,
    >,

    #[cfg(all(
        not(any(target_os = "android", target_os = "ios")),
        feature = "arboard",
    ))]
    pending_arboard: Option<
        std::sync::mpsc::Receiver<(arboard::Clipboard, Result<String, arboard::Error>)>,
    >,
}

impl Clipboard {
    /// Construct a new instance
    pub fn new(_raw_display_handle: Option<RawDisplayHandle>) -> Self {
        Self {
            #[cfg(all(
                not(any(target_os = "android", target_os = "ios")),
                feature = "arboard",
            ))]
            arboard: init_arboard(),

            #[cfg(all(
                any(
                    target_os = "linux",
                    target_os = "dragonfly",
                    target_os = "freebsd",
                    target_os = "netbsd",
                    target_os = "openbsd"
                ),
                feature = "smithay-clipboard"
            ))]
            smithay: init_smithay_clipboard(_raw_display_handle),

            clipboard: Default::default(),

            #[cfg(all(
                any(
                    target_os = "linux",
                    target_os = "dragonfly",
                    target_os = "freebsd",
                    target_os = "netbsd",
                    target_os = "openbsd"
                ),
                feature = "smithay-clipboard"
            ))]
            pending_smithay: None,

            #[cfg(all(
                not(any(target_os = "android", target_os = "ios")),
                feature = "arboard",
            ))]
            pending_arboard: None,
        }
    }

    /// The largest clipboard read handed to the application.
    ///
    /// `get()` runs on the event-loop thread and `Event::Paste` is built from
    /// its result, so an unbounded selection owner turned one `Ctrl+V` into two
    /// full copies of an arbitrarily large string (one read here, one
    /// `replace` in `on_keyboard_input`) before the application ever saw it.
    /// The application caps what it accepts, but that check runs after this
    /// allocation has already happened.
    pub const MAX_CLIPBOARD_BYTES: usize = 8 * 1024 * 1024;

    /// Refuse an oversized read rather than truncating it: half a command is
    /// worse than no command.
    fn capped(text: String) -> Option<String> {
        if text.len() > Self::MAX_CLIPBOARD_BYTES {
            log::warn!(
                "refusing a {}-byte clipboard read; the limit is {}",
                text.len(),
                Self::MAX_CLIPBOARD_BYTES
            );
            return None;
        }
        Some(text)
    }

    /// What the clipboard holds, or `None` if it did not answer in time.
    ///
    /// The read has a deadline, and it runs off the calling thread.
    ///
    /// Both backends can wait a long time for the clipboard owner and neither
    /// bounds the wait usefully: arboard's X11 path allows four seconds per
    /// format across several formats (up to ~24 s), and smithay's `load` sits in
    /// a blocking receive. This is called from `on_keyboard_input`, i.e. on the
    /// event-loop thread, so a wedged clipboard owner froze the whole window -
    /// and a compositor keeps painting the last frame, so it looked alive.
    /// Plain `Ctrl+V` reaches this anywhere in the application.
    ///
    /// The backend handle is moved to a helper thread and handed back when it
    /// answers, so the deadline can be enforced without giving up the
    /// connection. Missing the deadline does **not** lose it: the receiver is
    /// kept in `pending_*`, and the next call collects the handle without
    /// waiting. Losing it would silently downgrade every later copy to the
    /// in-process fallback - text that never reached the desktop clipboard.
    pub fn get(&mut self) -> Option<String> {
        const DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
        let fallback = self.clipboard.clone();

        #[cfg(all(
            any(
                target_os = "linux",
                target_os = "dragonfly",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd"
            ),
            feature = "smithay-clipboard"
        ))]
        {
            // A read from an earlier paste that outlived its deadline: collect
            // the handle if it has finished, otherwise do not start another and
            // do not wait. The clipboard is wedged; blocking again would only
            // repeat the freeze.
            if let Some(pending) = self.pending_smithay.take() {
                match pending.try_recv() {
                    Ok((back, loaded)) => {
                        self.smithay = Some(back);
                        match loaded {
                            Ok(text) => return Self::capped(text),
                            Err(err) => log::error!("smithay paste error: {err}"),
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        self.pending_smithay = Some(pending);
                        return None;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
                }
            }

            if let Some(clipboard) = self.smithay.take() {
                let (tx, rx) = std::sync::mpsc::channel();
                let spawned = std::thread::Builder::new()
                    .name("myterm-clipboard".into())
                    .spawn(move || {
                        let loaded = clipboard.load().map_err(|err| err.to_string());
                        // The handle always travels back, even when the read
                        // failed, so a single bad paste does not disable the
                        // clipboard for the rest of the session.
                        let _ = tx.send((clipboard, loaded));
                    });
                if spawned.is_ok() {
                    match rx.recv_timeout(DEADLINE) {
                        Ok((back, loaded)) => {
                            self.smithay = Some(back);
                            match loaded {
                                Ok(text) => return Self::capped(text),
                                Err(err) => log::error!("smithay paste error: {err}"),
                            }
                        }
                        Err(_) => {
                            log::warn!("the clipboard did not answer within {DEADLINE:?}");
                            self.pending_smithay = Some(rx);
                            return None;
                        }
                    }
                } else {
                    log::error!("could not start a clipboard reader");
                }
            }
        }

        #[cfg(all(
            not(any(target_os = "android", target_os = "ios")),
            feature = "arboard",
        ))]
        {
            if let Some(pending) = self.pending_arboard.take() {
                match pending.try_recv() {
                    Ok((back, text)) => {
                        self.arboard = Some(back);
                        match text {
                            Ok(text) => return Self::capped(text),
                            Err(err) => log::error!("arboard paste error: {err}"),
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        self.pending_arboard = Some(pending);
                        return None;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
                }
            }

            if let Some(mut clipboard) = self.arboard.take() {
                let (tx, rx) = std::sync::mpsc::channel();
                let spawned = std::thread::Builder::new()
                    .name("myterm-clipboard".into())
                    .spawn(move || {
                        let text = clipboard.get_text();
                        let _ = tx.send((clipboard, text));
                    });
                if spawned.is_ok() {
                    match rx.recv_timeout(DEADLINE) {
                        Ok((back, text)) => {
                            self.arboard = Some(back);
                            match text {
                                Ok(text) => return Self::capped(text),
                                Err(err) => log::error!("arboard paste error: {err}"),
                            }
                        }
                        Err(_) => {
                            log::warn!("the clipboard did not answer within {DEADLINE:?}");
                            self.pending_arboard = Some(rx);
                            return None;
                        }
                    }
                } else {
                    log::error!("could not start a clipboard reader");
                }
            }
        }

        Self::capped(fallback)
    }

    pub fn set_text(&mut self, text: String) {
        #[cfg(all(
            any(
                target_os = "linux",
                target_os = "dragonfly",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd"
            ),
            feature = "smithay-clipboard"
        ))]
        if let Some(clipboard) = &mut self.smithay {
            clipboard.store(text);
            return;
        }

        #[cfg(all(
            not(any(target_os = "android", target_os = "ios")),
            feature = "arboard",
        ))]
        if let Some(clipboard) = &mut self.arboard {
            if let Err(err) = clipboard.set_text(text) {
                log::error!("arboard copy/cut error: {err}");
            }
            return;
        }

        self.clipboard = text;
    }

    pub fn set_image(&mut self, image: &egui::ColorImage) {
        #[cfg(all(
            not(any(target_os = "android", target_os = "ios")),
            feature = "arboard",
        ))]
        if let Some(clipboard) = &mut self.arboard {
            if let Err(err) = clipboard.set_image(arboard::ImageData {
                width: image.width(),
                height: image.height(),
                bytes: std::borrow::Cow::Borrowed(bytemuck::cast_slice(&image.pixels)),
            }) {
                log::error!("arboard copy/cut error: {err}");
            }
            log::debug!("Copied image to clipboard");
            return;
        }

        log::error!(
            "Copying images is not supported. Enable the 'clipboard' feature of `egui-winit` to enable it."
        );
        _ = image;
    }
}

#[cfg(all(
    not(any(target_os = "android", target_os = "ios")),
    feature = "arboard",
))]
fn init_arboard() -> Option<arboard::Clipboard> {
    profiling::function_scope!();

    log::trace!("Initializing arboard clipboard…");
    match arboard::Clipboard::new() {
        Ok(clipboard) => Some(clipboard),
        Err(err) => {
            log::warn!("Failed to initialize arboard clipboard: {err}");
            None
        }
    }
}

#[cfg(all(
    any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ),
    feature = "smithay-clipboard"
))]
fn init_smithay_clipboard(
    raw_display_handle: Option<RawDisplayHandle>,
) -> Option<smithay_clipboard::Clipboard> {
    #![expect(clippy::undocumented_unsafe_blocks)]

    profiling::function_scope!();

    if let Some(RawDisplayHandle::Wayland(display)) = raw_display_handle {
        log::trace!("Initializing smithay clipboard…");
        #[expect(unsafe_code)]
        Some(unsafe { smithay_clipboard::Clipboard::new(display.display.as_ptr()) })
    } else {
        #[cfg(feature = "wayland")]
        log::debug!("Cannot init smithay clipboard without a Wayland display handle");
        #[cfg(not(feature = "wayland"))]
        log::debug!(
            "Cannot init smithay clipboard: the 'wayland' feature of 'egui-winit' is not enabled"
        );
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `get()` runs on the event-loop thread, so the size cap has to apply
    /// before the string is handed on. Without it a selection owner that
    /// offers hundreds of megabytes turns one `Ctrl+V` into two full copies
    /// before the application's own limit is ever consulted.
    #[test]
    fn an_oversized_clipboard_read_is_refused() {
        let oversized = "x".repeat(Clipboard::MAX_CLIPBOARD_BYTES + 1);
        assert!(
            Clipboard::capped(oversized).is_none(),
            "an oversized read was handed to the application"
        );
    }

    #[test]
    fn a_read_at_the_limit_is_kept() {
        let at_limit = "x".repeat(Clipboard::MAX_CLIPBOARD_BYTES);
        assert_eq!(
            Clipboard::capped(at_limit.clone()).as_deref(),
            Some(at_limit.as_str()),
            "a read exactly at the limit was refused"
        );
    }

    #[test]
    fn an_ordinary_read_is_kept() {
        assert_eq!(
            Clipboard::capped("hello".to_owned()).as_deref(),
            Some("hello")
        );
    }

    /// The cap is a size limit, not a content filter: multi-byte text under
    /// the limit must survive intact, because `len()` counts bytes.
    #[test]
    fn multibyte_text_under_the_limit_survives() {
        let text = "中".repeat(100);
        assert!(text.len() < Clipboard::MAX_CLIPBOARD_BYTES);
        assert_eq!(Clipboard::capped(text.clone()).as_deref(), Some(text.as_str()));
    }
}
