use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixDatagram;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use calloop::ping::Ping;
use serde::{Deserialize, Serialize};
use x11_dl::xlib::{self, Display, Window, XEvent, XKeyEvent};

use super::ime::{Ime, ImeCreationError, ImeEvent};
use super::XConnection;
use crate::event::ElementState;

static ENABLED: AtomicBool = AtomicBool::new(false);
static FAILED: AtomicBool = AtomicBool::new(false);
static NOTICE: AtomicBool = AtomicBool::new(false);
const SPOT_INTERVAL: Duration = Duration::from_millis(50);
const MAX_EVENT: usize = 128 * 1024;
/// How long the helper waits for a forwarded event after a filtered key
/// before asking the server whether it consumed the key silently. The old
/// 16 ms confirmed too early: a forwarded event arriving later was then
/// applied to the next key, or to a new focus epoch.
const FORWARD_GRACE: Duration = Duration::from_millis(300);
pub(super) const KEY_WAIT_LIMIT: Duration = Duration::from_millis(200);
/// The UI gives the helper a little longer than its own grace plus the server
/// check, so a late `Confirmed` is not mistaken for a dead helper. It is still
/// finite: after this the key is replayed through the local keyboard path.
pub(super) const AWAIT_SERVER_LIMIT: Duration = Duration::from_millis(600);

pub fn configure(requested: bool, available: bool) {
    ENABLED.store(requested && available, Ordering::Release);
    if requested && !available {
        failed("startup probe");
    }
}
pub fn take_notice() -> bool {
    NOTICE.swap(false, Ordering::AcqRel)
}
pub(crate) fn unavailable() -> bool {
    FAILED.load(Ordering::Acquire)
}

pub(super) fn failed(reason: &'static str) {
    if !FAILED.swap(true, Ordering::AcqRel) {
        NOTICE.store(true, Ordering::Release);
        let _ = std::thread::Builder::new().name("xim-notice".into()).spawn(move || {
            if let Ok(mut output) = std::fs::OpenOptions::new()
                .append(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                .open("/proc/self/fd/2")
            {
                let _ = writeln!(output, "[myterm] desktop input method unavailable; disabled for this launch ({reason})");
            }
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Key {
    pressed: bool,
    pub(super) window: Window,
    root: Window,
    time: xlib::Time,
    modifiers: u32,
    code: u32,
}

impl From<&XKeyEvent> for Key {
    fn from(event: &XKeyEvent) -> Self {
        Self {
            pressed: event.type_ == xlib::KeyPress,
            window: event.window,
            root: event.root,
            time: event.time,
            modifiers: event.state,
            code: event.keycode,
        }
    }
}

impl Key {
    pub(super) fn keycode(self) -> u8 { self.code as u8 }

    pub(super) fn time(self) -> xlib::Time { self.time }

    pub(super) fn event(self, display: *mut Display) -> XKeyEvent {
        XKeyEvent {
            type_: if self.pressed {
                xlib::KeyPress
            } else {
                xlib::KeyRelease
            },
            window: self.window,
            root: self.root,
            time: self.time,
            state: self.modifiers,
            keycode: self.code,
            display,
            same_screen: xlib::True,
            ..unsafe { std::mem::zeroed() }
        }
    }

    pub(super) fn state(self) -> ElementState {
        if self.pressed {
            ElementState::Pressed
        } else {
            ElementState::Released
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Request {
    Create(Window),
    Remove(Window),
    Allow(Window, bool),
    Focus(Window, bool, u64),
    Spot(Window, i16, i16),
    Key(u64, Key),
}

#[derive(Serialize, Deserialize)]
pub(super) enum KeyDecision {
    Dispatch,
    Consumed,
    AwaitServer,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Message {
    Ime(u64, Window, ImeEvent),
    Reply { seq: u64, decision: KeyDecision, events: Vec<(Window, ImeEvent)> },
    Confirmed(u64),
    Closed,
}

#[derive(Default)]
struct Context {
    allowed: bool,
    spot: Option<(i16, i16)>,
    sent: Option<((i16, i16), Instant)>,
}

pub(super) struct Bridge {
    child: Option<Child>,
    socket: UnixDatagram,
    windows: HashMap<Window, Context>,
}

fn socket_pair() -> io::Result<(UnixDatagram, OwnedFd)> {
    let mut fds = [-1; 2];
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe {
        (
            UnixDatagram::from_raw_fd(fds[0]),
            OwnedFd::from_raw_fd(fds[1]),
        )
    })
}

impl Bridge {
    pub fn start(sender: mpsc::SyncSender<Message>, waker: Ping) -> Option<Self> {
        if !ENABLED.load(Ordering::Acquire) {
            return None;
        }
        Self::spawn(sender, waker).map_err(|_| failed("helper startup")).ok()
    }

    fn spawn(sender: mpsc::SyncSender<Message>, waker: Ping) -> io::Result<Self> {
        let (socket, child_fd) = socket_pair()?;
        let mut child = Command::new(std::env::current_exe()?)
            .arg("--xim-helper")
            .stdin(Stdio::from(child_fd))
            .stdout(Stdio::piped())
            .spawn()?;
        let output = child.stdout.take().unwrap();
        let bridge = Self {
            child: Some(child),
            socket,
            windows: HashMap::new(),
        };
        std::thread::Builder::new()
            .name("xim-events".into())
            .spawn(move || {
                let mut source = BufReader::new(output);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    use std::io::Read;
                    if !matches!(
                        source
                            .by_ref()
                            .take(MAX_EVENT as u64 + 1)
                            .read_until(b'\n', &mut line),
                        Ok(1..)
                    ) || line.len() > MAX_EVENT
                    {
                        break;
                    }
                    let Ok(event) = serde_json::from_slice(&line) else {
                        break;
                    };
                    if sender.send(event).is_err() {
                        return;
                    }
                    waker.ping();
                }
                let _ = sender.send(Message::Closed);
                waker.ping();
            })?;
        Ok(bridge)
    }

    fn send(&mut self, request: Request) -> bool {
        if unavailable() {
            return false;
        }
        let Ok(bytes) = serde_json::to_vec(&request) else { failed("encoding request"); return false };
        let sent = loop {
            let sent = unsafe { libc::send(
                self.socket.as_raw_fd(),
                bytes.as_ptr().cast(),
                bytes.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            ) };
            if sent >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted { break sent; }
        };
        if sent != bytes.len() as isize {
            failed("helper socket");
            return false;
        }
        true
    }

    pub fn send_key(&mut self, seq: u64, key: Key) -> bool {
        self.send(Request::Key(seq, key))
    }

    pub fn create_context(&mut self, window: Window) {
        self.windows.insert(window, Context::default());
        self.send(Request::Create(window));
    }
    pub fn remove_context(&mut self, window: Window) {
        self.windows.remove(&window);
        self.send(Request::Remove(window));
    }
    pub fn set_ime_allowed(&mut self, window: Window, allowed: bool) {
        if let Some(context) = self.windows.get_mut(&window) {
            if context.allowed == allowed {
                return;
            }
            context.allowed = allowed;
            context.sent = None;
            self.send(Request::Allow(window, allowed));
        }
    }
    pub fn is_ime_allowed(&self, window: Window) -> bool {
        !unavailable()
            && self
                .windows
                .get(&window)
                .is_some_and(|context| context.allowed)
    }
    pub fn focus(&mut self, window: Window, focus: bool, epoch: u64) {
        self.send(Request::Focus(window, focus, epoch));
    }
    pub fn send_xim_spot(&mut self, window: Window, x: i16, y: i16) {
        if let Some(context) = self.windows.get_mut(&window) {
            context.spot = Some((x, y));
        }
    }
    pub fn flush(&mut self) -> Vec<Window> {
        if unavailable() {
            self.stop();
            return self.windows.drain().map(|(window, _)| window).collect();
        }
        let mut updates = Vec::new();
        for (&window, context) in &mut self.windows {
            let Some(spot) = context.spot else { continue };
            if context.allowed
                && !context
                    .sent
                    .is_some_and(|(last, at)| last == spot || at.elapsed() < SPOT_INTERVAL)
            {
                context.sent = Some((spot, Instant::now()));
                updates.push(Request::Spot(window, spot.0, spot.1));
            }
        }
        for update in updates {
            self.send(update);
        }
        Vec::new()
    }
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = std::thread::Builder::new()
                .name("xim-reap".into())
                .spawn(move || child.wait());
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Whether XMODIFIERS names an external XIM server.
///
/// `@im=local` and an unset/empty value are Xlib's built-in input method, which
/// does not need a server selection to answer.
fn uses_external_xim() -> bool {
    let modifiers = std::env::var("XMODIFIERS").unwrap_or_default();
    modifiers
        .split('@')
        .find_map(|part| part.strip_prefix("im="))
        .is_some_and(|name| !name.is_empty() && name != "local" && name != "none")
}

struct ServerSelection {
    window: Window,
    owner: Window,
    selection: xlib::Atom,
    locales: xlib::Atom,
}

impl ServerSelection {
    fn new(connection: &XConnection) -> io::Result<Self> {
        let modifiers = std::env::var("XMODIFIERS").unwrap_or_default();
        let name = modifiers
            .split('@')
            .find_map(|part| part.strip_prefix("im="))
            .ok_or_else(|| io::Error::other("missing XIM server name"))?;
        let name = std::ffi::CString::new(format!("@server={name}"))?;
        let display = connection.display;
        let api = &connection.xlib;
        unsafe {
            let selection = (api.XInternAtom)(display, name.as_ptr(), xlib::True);
            if selection == 0 {
                return Err(io::Error::other("XIM selection unavailable"));
            }
            let owner = (api.XGetSelectionOwner)(display, selection);
            if owner == 0 { return Err(io::Error::other("XIM server has exited")); }
            let locales = (api.XInternAtom)(display, b"LOCALES\0".as_ptr().cast(), xlib::False);
            let root = (api.XDefaultRootWindow)(display);
            let window = (api.XCreateSimpleWindow)(display, root, 0, 0, 1, 1, 0, 0, 0);
            Ok(Self {
                window,
                selection,
                owner,
                locales,
            })
        }
    }

    fn check(&self, connection: &XConnection) -> io::Result<()> {
        unsafe extern "C" fn matches_reply(
            _: *mut Display,
            event: *mut XEvent,
            data: *mut libc::c_char,
        ) -> i32 {
            let probe = unsafe { &*data.cast::<ServerSelection>() };
            let event = unsafe { &*event };
            if event.get_type() != xlib::SelectionNotify {
                return 0;
            }
            let answer = unsafe { event.selection };
            i32::from(
                answer.requestor == probe.window
                    && answer.selection == probe.selection
                    && answer.target == probe.locales,
            )
        }
        let display = connection.display;
        unsafe {
            (connection.xlib.XConvertSelection)(
                display,
                self.selection,
                self.locales,
                self.locales,
                self.window,
                xlib::CurrentTime,
            );
            (connection.xlib.XFlush)(display);
            let until = Instant::now() + KEY_WAIT_LIMIT;
            let mut event = std::mem::MaybeUninit::uninit();
            while (connection.xlib.XCheckIfEvent)(
                display,
                event.as_mut_ptr(),
                Some(matches_reply),
                std::ptr::from_ref(self).cast_mut().cast(),
            ) == 0 {
                let mut fd = libc::pollfd { fd: (connection.xlib.XConnectionNumber)(display), events: libc::POLLIN, revents: 0 };
                let remaining = until.saturating_duration_since(Instant::now());
                if remaining.is_zero() { return Err(io::Error::other("XIM selection timed out")); }
                if libc::poll(&mut fd, 1, remaining.as_millis().clamp(1, 8) as i32) < 0 &&
                    io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return Err(io::Error::other("XIM selection did not answer"));
                }
            }
            if event.assume_init().selection.property == 0 {
                return Err(io::Error::other("XIM selection has no owner"));
            }
        }
        Ok(())
    }
}

fn write_message(output: &mut impl Write, message: Message) -> io::Result<()> {
    let line = serde_json::to_vec(&message)?;
    if line.len() >= MAX_EVENT {
        return Err(io::Error::other("oversize input method event"));
    }
    output.write_all(&line)?;
    output.write_all(b"\n")
}

pub fn run_helper() -> io::Result<()> {
    let socket = UnixDatagram::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    socket.peer_addr()?;
    unsafe {
        let mut signals = std::mem::zeroed();
        if libc::signal(libc::SIGALRM, libc::SIG_DFL) == libc::SIG_ERR
            || libc::sigemptyset(&mut signals) != 0
            || libc::sigaddset(&mut signals, libc::SIGALRM) != 0
            || libc::sigprocmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut()) != 0
        {
            return Err(io::Error::last_os_error());
        }
        libc::alarm(3);
        libc::setlocale(libc::LC_CTYPE, b"\0".as_ptr().cast());
    }
    let xconn = Arc::new(XConnection::new(None).map_err(io::Error::other)?);
    let server = if uses_external_xim() {
        Some(ServerSelection::new(&xconn)?)
    } else {
        None
    };
    let (sender, events) = mpsc::channel();
    let mut ime = Ime::new(xconn.clone(), sender.clone()).map_err(|err| match err {
        ImeCreationError::OpenFailure(methods) => {
            io::Error::other(format!("could not open {methods:?}"))
        }
        err => io::Error::other(format!("{err:?}")),
    })?;
    let mut focused = None;
    let mut focus_epoch = 0;
    let mut unconfirmed: Option<(u64, Key, Instant, u64)> = None;
    let mut output = io::stdout().lock();
    let mut buffer = [0; 1024];
    let mut descriptors = [
        libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: unsafe { (xconn.xlib.XConnectionNumber)(xconn.display) },
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let mut next_check = Instant::now() + Duration::from_secs(1);
    loop {
        unsafe {
            libc::alarm(2);
        }
        if descriptors[0].revents != 0 {
            let len = socket.recv(&mut buffer)?;
            if len == 0 {
                return Ok(());
            }
            match serde_json::from_slice(&buffer[..len])? {
                Request::Create(window) => {
                    ime.create_context(window, false)
                        .map_err(|err| io::Error::other(format!("{err:?}")))?;
                }
                Request::Remove(window) => {
                    let _ = ime.remove_context(window);
                }
                Request::Allow(window, allowed) => {
                    ime.set_ime_allowed(window, allowed);
                    if ime.is_ime_allowed(window) != allowed {
                        return Err(io::Error::other("could not create input context"));
                    }
                    if focused == Some(window) {
                        let _ = ime.focus(window);
                    }
                }
                Request::Focus(window, focus, epoch) => {
                    focus_epoch = epoch;
                    if focus {
                        focused = Some(window);
                        let _ = ime.focus(window);
                    } else {
                        if focused == Some(window) {
                            focused = None;
                        }
                        let _ = ime.unfocus(window);
                    }
                }
                Request::Spot(window, x, y) => ime.send_xim_spot(window, x, y),
                Request::Key(seq, key) => {
                    for (window, event) in events.try_iter() {
                        write_message(&mut output, Message::Ime(focus_epoch, window, event))?;
                    }
                    let mut event = XEvent {
                        key: key.event(xconn.display),
                    };
                    let filtered =
                        unsafe { (xconn.xlib.XFilterEvent)(&mut event, key.window) } != 0;
                    let events: Vec<_> = events.try_iter().collect();
                    let decision = if !filtered {
                        KeyDecision::Dispatch
                    } else if server.is_some() && events.is_empty() {
                        unconfirmed = Some((seq, key, Instant::now() + FORWARD_GRACE, focus_epoch));
                        KeyDecision::AwaitServer
                    } else {
                        KeyDecision::Consumed
                    };
                    write_message(&mut output, Message::Reply { seq, decision, events })?;
                    output.flush()?;
                }
            }
        }
        for _ in 0..64 {
            if unsafe { (xconn.xlib.XPending)(xconn.display) } == 0 {
                break;
            }
            let mut event = std::mem::MaybeUninit::uninit();
            unsafe {
                (xconn.xlib.XNextEvent)(xconn.display, event.as_mut_ptr());
            }
            let mut event = unsafe { event.assume_init() };
            if unsafe { (xconn.xlib.XFilterEvent)(&mut event, 0) } != 0 {
                continue;
            }
            if matches!(event.get_type(), xlib::KeyPress | xlib::KeyRelease) {
                let key = unsafe { &mut event.key };
                if key.keycode == 0 && key.type_ == xlib::KeyPress {
                    if let Some(ic) = ime.get_context(key.window) {
                        let text = xconn.lookup_utf8(ic, key);
                        if !text.is_empty() {
                            let _ = sender.send((key.window, ImeEvent::Commit(text)));
                        }
                    }
                } else if key.keycode != 0 {
                    let _ = sender.send((key.window, ImeEvent::Forward(Key::from(&*key))));
                }
            }
        }
        for (window, event) in events.try_iter() {
            let mut event_epoch = focus_epoch;
            if let Some((seq, key, _, key_epoch)) = unconfirmed {
                let confirmed = window == key.window && match &event {
                    ImeEvent::Forward(forward) => forward.code == key.code && forward.pressed == key.pressed && forward.time == key.time,
                    ImeEvent::Start | ImeEvent::Update(..) | ImeEvent::End | ImeEvent::Commit(_) => true,
                    _ => false,
                };
                if confirmed {
                    event_epoch = key_epoch;
                    write_message(&mut output, Message::Confirmed(seq))?;
                    unconfirmed = None;
                }
            }
            write_message(&mut output, Message::Ime(event_epoch, window, event))?;
        }
        output.flush()?;
        let mut timeout = -1;
        if let Some(server) = &server {
            let check_at = unconfirmed.map_or(next_check, |(_, _, at, _)| next_check.min(at));
            if Instant::now() >= check_at {
                if unsafe { (xconn.xlib.XGetSelectionOwner)(xconn.display, server.selection) } != server.owner {
                    return Err(io::Error::other("XIM server owner changed"));
                }
                server.check(&xconn)?;
                if let Some((seq, _, _, _)) = unconfirmed.take() {
                    write_message(&mut output, Message::Confirmed(seq))?;
                    output.flush()?;
                }
                next_check = Instant::now() + Duration::from_secs(1);
            }
            let wake = unconfirmed.map_or(next_check, |(_, _, at, _)| next_check.min(at));
            timeout = wake.saturating_duration_since(Instant::now()).as_millis() as i32 + 1;
        }
        let queued = unsafe { (xconn.xlib.XPending)(xconn.display) } != 0;
        unsafe {
            libc::alarm(0);
        }
        if unsafe { libc::poll(descriptors.as_mut_ptr(), 2, if queued { 0 } else { timeout }) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
}
