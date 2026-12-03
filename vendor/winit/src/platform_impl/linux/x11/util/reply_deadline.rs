//! A deadline for the synchronous X replies winit waits on.
//!
//! Every `GetProperty`, `GetGeometry`, `TranslateCoordinates` and similar call
//! in this crate sends a request and then blocks in libxcb until the reply
//! arrives. libxcb's wait is `do { poll(fd, -1) } while (errno == EINTR)`, so
//! there is no timeout anywhere in the chain: an X server that stops serving
//! *this* client (which Xorg does deliberately, via `ClientSleep`/`IgnoreClient`)
//! parks the UI thread there for good.
//!
//! This module bounds the wait. The pattern is:
//!
//! ```ignore
//! let cookie = conn.get_property(...)?;
//! let reply = reply_within(conn, cookie, LIMIT)?;   // PollError on timeout
//! ```
//!
//! It works by polling the reply ourselves: `xcb_poll_for_reply64` is
//! non-blocking and returns `0` while the reply is still in flight, and `poll`
//! on the connection's descriptor with the remaining budget is what supplies
//! the wait. libxcb reads the reply into its own queue, so the data the cookie
//! expects is still there for `xcb_discard_reply64` to release.
//!
//! **Scope.** This turns a permanently wedged frame into a stale or missing
//! value, which is what the callers already handle (`is_maximized` falls back
//! to `false`, `get_property` to an empty list). It cannot recover a
//! connection that is already stuck: once the server has stopped reading this
//! client's requests, every later reply also times out, and swapping buffers is
//! still blocked inside Mesa. The recovery layer in `src/recovery.rs` is what
//! guarantees the window comes back; this only keeps one slow reply from
//! costing the whole session.
//!
//! Upstream has no equivalent (checked 2026-12-03: eframe 0.38.0, winit
//! 0.31.0-beta.4 both still call `.reply()`), so this is carried as a vendor
//! patch.

use std::os::raw::{c_int, c_void};
use std::time::{Duration, Instant};

use x11rb::connection::Connection as _;
use x11rb::xcb_ffi::XCBConnection;

/// How long a single reply may take before it is abandoned.
///
/// A healthy server answers in well under a millisecond even under load; two
/// seconds is far past "this frame is late" and short enough that a wedged
/// client still reaches the watchdog's own thresholds with time to spare. Note
/// the watchdog reports at 10 s and cuts at 20 s, so this must stay well below
/// both or the two mechanisms would race.
pub(crate) const REPLY_LIMIT: Duration = Duration::from_secs(2);

/// The reply did not arrive within the deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReplyTimeout;

impl std::fmt::Display for ReplyTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no reply within {:?}", REPLY_LIMIT)
    }
}

impl std::error::Error for ReplyTimeout {}

/// `xcb_poll_for_reply64`, resolved once.
///
/// x11rb talks to libxcb through its own private bindings, so the symbol is
/// taken with `dlsym` from the already-loaded library rather than by adding a
/// dependency on a second set of xcb bindings. `libX11-xcb` loads libxcb into
/// the process before any of this runs, so the symbol is present.
type PollForReply =
    unsafe extern "C" fn(*mut c_void, u32, *mut *mut c_void, *mut *mut c_void) -> c_int;

fn poll_for_reply_fn() -> Option<PollForReply> {
    use std::sync::OnceLock;
    static FN: OnceLock<Option<PollForReply>> = OnceLock::new();
    FN.get_or_init(|| {
        // SAFETY: `dlsym` with a NUL-terminated name; the result is only
        // transmuted after being checked for null.
        unsafe {
            let name = c"xcb_poll_for_reply64";
            let symbol = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
            if symbol.is_null() {
                tracing::warn!(
                    "xcb_poll_for_reply64 is unavailable; X replies keep their unbounded wait"
                );
                None
            } else {
                Some(std::mem::transmute::<*mut c_void, PollForReply>(symbol))
            }
        }
    })
    .as_ref()
    .copied()
}

/// Wait until `cookie`'s reply is available, giving up after `limit`.
///
/// Returns `Ok(())` when libxcb says the response has arrived (call
/// `cookie.reply()` immediately after), `Err(ReplyTimeout)` when the deadline
/// passed. On a timeout the reply is discarded so the connection's sequence
/// numbers stay usable - without that, every later reply would be matched
/// against the wrong request.
///
/// The cookie is taken by reference so the caller keeps its type; this module
/// never needs `TryParse` or the protocol crate, which winit does not depend
/// on directly.
pub(crate) fn await_reply<C>(
    conn: &C,
    sequence: u64,
    limit: Duration,
) -> Result<(), ReplyTimeout>
where
    C: std::any::Any,
{
    // libxcb's reply API is keyed by the 32-bit wire sequence number's low
    // half; x11rb carries it as `u64`. Truncating is what libxcb itself does.
    let sequence = sequence as u32;
    // `PropIterator` is generic over the connection, but only the xcb-backed
    // one has a reply queue libxcb can poll. Any other backend falls back to
    // the caller's own wait.
    let Some(conn) = (conn as &dyn std::any::Any).downcast_ref::<XCBConnection>() else {
        return Ok(());
    };
    let Some(poll_for_reply) = poll_for_reply_fn() else {
        // No symbol: behave as before and let the caller's `reply()` block.
        return Ok(());
    };
    let raw = conn.get_raw_xcb_connection();
    if conn.flush().is_err() {
        return Err(ReplyTimeout);
    }

    let started = Instant::now();
    loop {
        // SAFETY: `raw` is the live connection owned by `conn`, and the two
        // out-parameters are libxcb-owned pointers we only read for nullness.
        let mut reply: *mut c_void = std::ptr::null_mut();
        let mut error: *mut c_void = std::ptr::null_mut();
        let found = unsafe { poll_for_reply(raw, sequence, &mut reply, &mut error) };
        if found != 0 {
            return Ok(());
        }
        let elapsed = started.elapsed();
        if elapsed >= limit {
            // Release libxcb's bookkeeping for a reply that will never be
            // collected here. `discard_reply` is safe to call for a request
            // that is still in flight: the reply is dropped when it arrives.
            unsafe { discard_reply(raw, sequence) };
            tracing::warn!(
                "abandoning X reply for request {sequence} after {:?}; the server is not answering",
                elapsed
            );
            return Err(ReplyTimeout);
        }
        let remaining = limit - elapsed;
        let mut pollfd = libc::pollfd {
            // SAFETY: the descriptor comes from libxcb and is valid while the
            // connection lives.
            fd: unsafe { xcb_file_descriptor(raw) },
            events: libc::POLLIN,
            revents: 0,
        };
        if pollfd.fd < 0 {
            // A closed connection: no reply is coming.
            return Err(ReplyTimeout);
        }
        // SAFETY: one valid `pollfd`, and the timeout is bounded by `remaining`.
        unsafe {
            libc::poll(
                &mut pollfd,
                1,
                remaining.as_millis().min(i32::MAX as u128) as c_int,
            );
        }
        // Loop: the wake may have been an event rather than this reply, in
        // which case the next `poll_for_reply` returns 0 and the budget
        // carries on.
    }
}

/// `xcb_discard_reply64`, resolved once.
unsafe fn discard_reply(conn: *mut c_void, sequence: u32) {
    use std::sync::OnceLock;
    type DiscardReply = unsafe extern "C" fn(*mut c_void, u32);
    static FN: OnceLock<Option<DiscardReply>> = OnceLock::new();
    let function = FN.get_or_init(|| unsafe {
        let name = c"xcb_discard_reply64";
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if symbol.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*mut c_void, DiscardReply>(symbol))
        }
    });
    if let Some(function) = function {
        unsafe { function(conn, sequence) }
    }
}

/// `xcb_get_file_descriptor`, resolved once. Same reasoning as
/// [`poll_for_reply_fn`].
unsafe fn xcb_file_descriptor(conn: *mut c_void) -> c_int {
    use std::sync::OnceLock;
    static FN: OnceLock<Option<unsafe extern "C" fn(*mut c_void) -> c_int>> = OnceLock::new();
    let function = FN.get_or_init(|| unsafe {
        let name = c"xcb_get_file_descriptor";
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if symbol.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> c_int>(
                symbol,
            ))
        }
    });
    match function {
        Some(function) => unsafe { function(conn) },
        None => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The deadline is short enough to leave the watchdog room to act, and
    /// long enough not to abandon a merely slow frame.
    #[test]
    fn the_reply_deadline_sits_between_a_slow_frame_and_the_watchdog() {
        assert!(
            REPLY_LIMIT >= Duration::from_secs(1),
            "a busy server must not lose replies"
        );
        assert!(
            REPLY_LIMIT <= Duration::from_secs(5),
            "the watchdog acts at 10s; a longer wait would race it"
        );
    }

    /// A sequence number the server will never answer times out instead of
    /// blocking for ever.
    ///
    /// This is the shape of the field freeze: a request went out, the server
    /// stopped reading this client, and the wait had no end. The test asks for
    /// a reply to a sequence that was never sent - libxcb simply never has it -
    /// and asserts the call returns rather than parking the thread.
    #[test]
    fn an_answer_that_never_comes_times_out() {
        let Ok((conn, _screen)) = XCBConnection::connect(None) else {
            // No display on this machine: nothing to measure.
            return;
        };
        let limit = Duration::from_millis(150);
        let started = Instant::now();
        let outcome = await_reply(&conn, u64::from(u32::MAX - 1), limit);
        let took = started.elapsed();
        assert_eq!(outcome, Err(ReplyTimeout), "an unsent sequence cannot be answered");
        assert!(
            took < Duration::from_secs(2),
            "the wait must be bounded by the deadline, took {took:?}"
        );
    }

    /// A real X connection answers within the deadline.
    #[test]
    fn a_healthy_server_answers_within_the_deadline() {
        let Ok((conn, _screen)) = XCBConnection::connect(None) else {
            // No display on this machine: nothing to assert.
            return;
        };
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt;
        let cookie = conn.get_input_focus().expect("send GetInputFocus");
        let ready = await_reply(&conn, cookie.sequence_number(), REPLY_LIMIT);
        assert!(ready.is_ok(), "a live server must answer: {ready:?}");
        let reply = cookie.reply();
        assert!(reply.is_ok(), "the reply must parse after the wait: {reply:?}");
    }
}
