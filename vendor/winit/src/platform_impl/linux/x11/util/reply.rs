use std::io;
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use libc::c_void;
use libloading::Library;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::cookie::Cookie;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::ConnectionExt;
use x11rb::x11_utils::TryParse;
use x11rb::xcb_ffi::XCBConnection;

static LAST_TIMEOUT: Mutex<Option<(u64, &'static str, Duration)>> = Mutex::new(None);

pub fn last_reply_timeout() -> Option<(u64, &'static str, Duration)> {
    LAST_TIMEOUT.try_lock().ok().and_then(|value| *value)
}

type Poll64 = unsafe extern "C" fn(*mut c_void, u64, *mut *mut u8, *mut *mut u8) -> libc::c_int;

type Poll32 = unsafe extern "C" fn(*mut c_void, u32, *mut *mut u8, *mut *mut u8) -> libc::c_int;
#[derive(Clone, Copy)]
enum PollReply { Wide(Poll64), Narrow(Poll32) }

fn poll_reply() -> io::Result<PollReply> {
    static API: OnceLock<Option<(Library, PollReply)>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let library = Library::new("libxcb.so.1").ok()?;
        let poll = if let Ok(symbol) = library.get::<Poll64>(b"xcb_poll_for_reply64\0") {
            PollReply::Wide(*symbol)
        } else {
            PollReply::Narrow(*library.get::<Poll32>(b"xcb_poll_for_reply\0").ok()?)
        };
        Some((library, poll))
    })
    .as_ref()
    .map(|(_, poll)| *poll)
    .ok_or_else(|| io::Error::other("libxcb reply polling unavailable"))
}

struct Allocation(*mut u8);
impl Drop for Allocation {
    fn drop(&mut self) {
        unsafe { libc::free(self.0.cast()) };
    }
}

pub(crate) fn deadline() -> Instant {
    Instant::now() + Duration::from_millis(250)
}

pub(crate) fn receive<Reply: TryParse>(
    connection: &XCBConnection,
    cookie: Cookie<'_, XCBConnection, Reply>,
    until: Instant,
) -> Result<Reply, ReplyError> {
    let result = poll_sequence(connection, cookie.sequence_number(), until, std::any::type_name::<Reply>())
        .and_then(|data| {
            if data.0.is_null() {
                return Err(io::Error::other("missing X11 reply").into());
            }
            let header = unsafe { std::slice::from_raw_parts(data.0, 32) };
            let units = u32::from_ne_bytes(header[4..8].try_into().unwrap());
            if units > 1024 * 1024 {
                return Err(io::Error::other("oversize X11 reply").into());
            }
            let bytes = unsafe { std::slice::from_raw_parts(data.0, 32 + 4 * units as usize) };
            Ok(Reply::try_parse(bytes)?.0)
        });
    cookie.discard_reply_and_errors();
    result
}

pub(crate) fn check_void(
    connection: &XCBConnection,
    cookie: super::VoidCookie<'_>,
    until: Instant,
) -> Result<(), ReplyError> {
    let result = (|| {
        let barrier = connection.get_input_focus()?;
        receive(connection, barrier, until)?;
        poll_sequence(connection, cookie.sequence_number(), until, "void request").map(drop)
    })();
    cookie.ignore_error();
    result
}

fn poll_sequence(connection: &XCBConnection, sequence: u64, until: Instant, kind: &'static str) -> Result<Allocation, ReplyError> {
    let start = Instant::now();
    let timed_out = || {
        if let Ok(mut last) = LAST_TIMEOUT.try_lock() {
            *last = Some((sequence, kind, start.elapsed()));
        }
        ReplyError::from(io::Error::from(io::ErrorKind::TimedOut))
    };
    let poll = poll_reply()?;
    if Instant::now() >= until {
        return Err(timed_out());
    }
    connection.flush()?;
    loop {
        let mut data = ptr::null_mut();
        let mut error = ptr::null_mut();
        if unsafe {
            let raw = connection.get_raw_xcb_connection().cast();
            match poll {
                PollReply::Wide(f) => f(raw, sequence, &mut data, &mut error),
                PollReply::Narrow(f) => f(raw, sequence as u32, &mut data, &mut error),
            }
        } != 0
        {
            let data = Allocation(data);
            let error = Allocation(error);
            if !error.0.is_null() {
                let bytes = unsafe { std::slice::from_raw_parts(error.0, 32) };
                return Err(ReplyError::X11Error(connection.parse_error(bytes)?));
            }
            if let Some(err) = connection.has_error() { return Err(err.into()); }
            return Ok(data);
        }
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timed_out());
        }
        let mut descriptor = libc::pollfd {
            fd: connection.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let wait = remaining.as_millis().clamp(1, 8) as i32;
        if unsafe { libc::poll(&mut descriptor, 1, wait) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err.into());
            }
        }
    }
}
