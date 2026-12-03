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
        }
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
    /// connection. If it misses the deadline the handle is gone: the backends
    /// are cheap to recreate and refusing to keep reading is the point.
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
        if let Some(clipboard) = self.smithay.take() {
            let (tx, rx) = std::sync::mpsc::channel();
            if std::thread::Builder::new()
                .name("myterm-clipboard".into())
                .spawn(move || {
                    let loaded = clipboard.load();
                    // Hand the handle back so the next paste does not pay for a
                    // fresh connection; a send error means the caller gave up,
                    // and dropping it here is fine.
                    let _ = tx.send((clipboard, loaded));
                })
                .is_ok()
            {
                if let Ok((back, loaded)) = rx.recv_timeout(DEADLINE) {
                    self.smithay = Some(back);
                    match loaded {
                        Ok(text) => return Some(text),
                        Err(err) => log::error!("smithay paste error: {err}"),
                    }
                } else {
                    log::warn!("the clipboard did not answer within {DEADLINE:?}");
                    return None;
                }
            }
        }

        #[cfg(all(
            not(any(target_os = "android", target_os = "ios")),
            feature = "arboard",
        ))]
        if let Some(mut clipboard) = self.arboard.take() {
            let (tx, rx) = std::sync::mpsc::channel();
            if std::thread::Builder::new()
                .name("myterm-clipboard".into())
                .spawn(move || {
                    let text = clipboard.get_text();
                    let _ = tx.send((clipboard, text));
                })
                .is_ok()
            {
                if let Ok((back, text)) = rx.recv_timeout(DEADLINE) {
                    self.arboard = Some(back);
                    match text {
                        Ok(text) => return Some(text),
                        Err(err) => log::error!("arboard paste error: {err}"),
                    }
                } else {
                    log::warn!("the clipboard did not answer within {DEADLINE:?}");
                    return None;
                }
            }
        }

        Some(fallback)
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
