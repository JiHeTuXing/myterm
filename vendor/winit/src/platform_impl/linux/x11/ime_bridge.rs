use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixDatagram;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use calloop::ping::Ping;
use serde::{Deserialize, Serialize};
use x11_dl::xlib::{self, Display, Window, XEvent, XKeyEvent};

use super::ime::{Ime, ImeCreationError, ImeEvent};
use super::XConnection;
use crate::event::ElementState;

static ENABLED: AtomicBool = AtomicBool::new(false);
static NOTICE: Mutex<Option<XimNotice>> = Mutex::new(None);
const FIRST_RETRY: Duration = Duration::from_millis(500);
const MAX_RETRY: Duration = Duration::from_secs(30);
/// Initial readiness budget. Every helper message refreshes it, because the
/// helper's own startup and per-request watchdogs (3 s + 2 s each) can exceed a
/// fixed post-spawn budget on a busy X server.
const INIT_LIMIT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy)]
pub enum XimNotice {
    StartupUnavailable,
    Retrying(&'static str),
    Restored,
}
const SPOT_INTERVAL: Duration = Duration::from_millis(50);
const MAX_EVENT: usize = 128 * 1024;
/// How long the helper waits for a forwarded event after a filtered key
/// before asking the server whether it consumed the key silently. The old
/// 16 ms confirmed too early: a forwarded event arriving later was then
/// applied to the next key, or to a new focus epoch.
fn forward_grace() -> Duration {
    let millis = std::env::var("MYTERM_XIM_FORWARD_GRACE_MS").ok()
        .and_then(|value| value.parse::<u64>().ok()).unwrap_or(50);
    Duration::from_millis(millis.clamp(20, 100))
}
pub(super) const KEY_WAIT_LIMIT: Duration = Duration::from_millis(200);
const SELECTION_LIMIT: Duration = Duration::from_secs(1);
/// The UI gives the helper a little longer than its own grace plus the server
/// check, so a late `Confirmed` is not mistaken for a dead helper. It is still
/// finite: after this the key is replayed through the local keyboard path.
pub(super) const AWAIT_SERVER_LIMIT: Duration = Duration::from_millis(2500);

pub fn configure(requested: bool, available: bool) {
    ENABLED.store(requested && available, Ordering::Release);
    if requested && !available {
        *NOTICE.lock().unwrap() = Some(XimNotice::StartupUnavailable);
    }
}
pub fn take_notice() -> Option<XimNotice> {
    NOTICE.lock().unwrap().take()
}

fn notify(notice: XimNotice, reason: &'static str) {
    *NOTICE.lock().unwrap() = Some(notice);
    let _ = std::thread::Builder::new().name("xim-notice".into()).spawn(move || {
        if let Ok(mut output) = std::fs::OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open("/proc/self/fd/2")
        {
            let _ = writeln!(output, "[myterm] XIM supervisor: {reason}");
        }
    });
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
    CheckReady,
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
    Ready,
    Ime(u64, Window, ImeEvent),
    Reply { seq: u64, decision: KeyDecision, events: Vec<(Window, ImeEvent)> },
    Confirmed(u64),
    SelectionTimedOut,
    Closed,
}

#[derive(Default)]
struct Context {
    allowed: bool,
    spot: Option<(i16, i16)>,
    sent: Option<((i16, i16), Instant)>,
}

struct Helper {
    child: Option<Child>,
    socket: UnixDatagram,
    events: super::PeekableReceiver<Message>,
}

enum Phase {
    Starting(Instant),
    Ready(Instant),
    Failed(&'static str),
    Backoff(Instant),
}

pub(super) struct Bridge {
    helper: Option<Helper>,
    phase: Phase,
    waker: Ping,
    retry_delay: Duration,
    recovering: bool,
    focused: Option<(Window, u64)>,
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

impl Helper {
    fn spawn(waker: Ping) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(256);
        let (socket, child_fd) = socket_pair()?;
        let mut child = Command::new(std::env::current_exe()?)
            .arg("--xim-helper")
            .stdin(Stdio::from(child_fd))
            .stdout(Stdio::piped())
            .spawn()?;
        let output = child.stdout.take().unwrap();
        let helper = Self {
            child: Some(child),
            socket,
            events: super::PeekableReceiver::from_recv(receiver),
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
        Ok(helper)
    }

    fn send(&self, request: Request) -> bool {
        let Ok(bytes) = serde_json::to_vec(&request) else { return false };
        let sent = loop {
            let sent = unsafe { libc::send(
                self.socket.as_raw_fd(),
                bytes.as_ptr().cast(),
                bytes.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            ) };
            if sent >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted { break sent; }
        };
        sent == bytes.len() as isize
    }
}

impl Bridge {
    pub fn start(waker: Ping) -> Option<Self> {
        if !ENABLED.load(Ordering::Acquire) {
            return None;
        }
        let mut bridge = Self {
            helper: None,
            phase: Phase::Backoff(Instant::now()),
            waker,
            retry_delay: FIRST_RETRY,
            recovering: false,
            focused: None,
            windows: HashMap::new(),
        };
        bridge.launch();
        Some(bridge)
    }

    fn launch(&mut self) {
        let Ok(helper) = Helper::spawn(self.waker.clone()) else {
            self.phase = Phase::Failed("helper startup");
            return;
        };
        self.helper = Some(helper);
        self.phase = Phase::Starting(Instant::now() + INIT_LIMIT);
        let mut requests = Vec::new();
        for (&window, context) in &mut self.windows {
            requests.push(Request::Create(window));
            if context.allowed {
                requests.push(Request::Allow(window, true));
            }
            context.sent = None;
        }
        for request in requests {
            self.send(request);
        }
        if let Some((window, epoch)) = self.focused {
            self.send(Request::Focus(window, true, epoch));
        }
        self.flush_spots();
        self.send(Request::CheckReady);
    }

    pub fn deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Backoff(at) | Phase::Starting(at) => Some(at),
            _ => None,
        }
    }

    pub fn fail(&mut self, reason: &'static str) {
        if matches!(self.phase, Phase::Ready(_) | Phase::Starting(_)) {
            if matches!(self.phase, Phase::Ready(since) if since.elapsed() >= MAX_RETRY) {
                self.retry_delay = FIRST_RETRY;
            }
            self.phase = Phase::Failed(reason);
        }
    }

    pub fn is_ready(&self) -> bool {
        matches!(self.phase, Phase::Ready(_))
    }

    pub fn has_pending(&mut self) -> bool {
        matches!(self.phase, Phase::Failed(_))
            || self.helper.as_mut().is_some_and(|helper| helper.events.has_incoming())
    }

    pub fn next_message(&mut self) -> Option<Message> {
        if matches!(self.phase, Phase::Failed(_)) {
            return None;
        }
        let message = self.helper.as_mut()?.events.try_recv().ok()?;
        if matches!(self.phase, Phase::Starting(_)) {
            // A helper message is progress. The helper's own initialization and
            // per-window context calls are allowed to take several seconds; a
            // fixed spawn-time deadline would kill a healthy but busy XIM.
            self.phase = Phase::Starting(Instant::now() + INIT_LIMIT);
        }
        Some(message)
    }

    pub fn ready(&mut self) {
        if matches!(self.phase, Phase::Starting(_)) {
            self.phase = Phase::Ready(Instant::now());
            if std::mem::take(&mut self.recovering) {
                notify(XimNotice::Restored, "desktop input restored");
            }
        }
    }

    fn send(&mut self, request: Request) -> bool {
        if !matches!(self.phase, Phase::Ready(_) | Phase::Starting(_)) {
            return false;
        }
        let sent = self.helper.as_ref().is_some_and(|helper| helper.send(request));
        if !sent {
            self.fail("helper socket");
        }
        sent
    }

    pub fn send_key(&mut self, seq: u64, key: Key) -> bool {
        if !matches!(self.phase, Phase::Ready(_)) {
            return false;
        }
        self.send(Request::Key(seq, key))
    }

    pub fn create_context(&mut self, window: Window) {
        self.windows.insert(window, Context::default());
        self.send(Request::Create(window));
    }
    pub fn remove_context(&mut self, window: Window) {
        self.windows.remove(&window);
        if self.focused.is_some_and(|(focused, _)| focused == window) {
            self.focused = None;
        }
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
        matches!(self.phase, Phase::Ready(_))
            && self
                .windows
                .get(&window)
                .is_some_and(|context| context.allowed)
    }
    pub fn focus(&mut self, window: Window, focus: bool, epoch: u64) {
        if focus {
            self.focused = Some((window, epoch));
        } else if self.focused.is_some_and(|(focused, _)| focused == window) {
            self.focused = None;
        }
        self.send(Request::Focus(window, focus, epoch));
    }
    pub fn send_xim_spot(&mut self, window: Window, x: i16, y: i16) {
        if let Some(context) = self.windows.get_mut(&window) {
            context.spot = Some((x, y));
        }
    }
    pub fn flush(&mut self) -> Option<Vec<Window>> {
        match self.phase {
            Phase::Backoff(at) if Instant::now() >= at => self.launch(),
            Phase::Starting(at) if Instant::now() >= at => self.fail("helper initialization timeout"),
            Phase::Ready(_) | Phase::Starting(_) => self.flush_spots(),
            _ => (),
        }
        if let Phase::Failed(reason) = self.phase {
            if let Some(mut helper) = self.helper.take() {
                // Reap on a worker instead of holding the killed child until
                // the next launch: a large backoff must not leave a zombie or
                // /proc entry behind.
                reap_on_shutdown(helper.terminate());
            }
            self.phase = Phase::Backoff(Instant::now() + self.retry_delay);
            self.retry_delay = (self.retry_delay * 2).min(MAX_RETRY);
            self.recovering = true;
            // Report every failed generation; a later failure may have a
            // different reason than the one that started this cycle.
            notify(XimNotice::Retrying(reason), reason);
            // Every failed generation must replay whatever the UI had
            // started for it. Returning the windows on retry failures too
            // keeps a key from being stranded across a failed replacement.
            return Some(self.windows.keys().copied().collect());
        }
        None
    }

    fn flush_spots(&mut self) {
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
    }
}

impl Helper {
    fn terminate(&mut self) -> Option<Child> {
        let mut child = self.child.take()?;
        let _ = child.kill();
        Some(child)
    }
}

fn reap_on_shutdown(child: Option<Child>) {
    if let Some(mut child) = child {
        let _ = std::thread::Builder::new().name("xim-reap".into()).spawn(move || child.wait());
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        reap_on_shutdown(self.terminate());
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
    idle_window: Window,
    /// Requestor window for recovery probes. It is recreated on every
    /// suspension so a late reply to an older probe cannot resume the helper.
    recovery_window: Window,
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
            let idle_window = (api.XCreateSimpleWindow)(display, root, 0, 0, 1, 1, 0, 0, 0);
            Ok(Self {
                window,
                idle_window,
                recovery_window: 0,
                selection,
                owner,
                locales,
            })
        }
    }

    fn ensure_owner(&self, connection: &XConnection) -> io::Result<()> {
        if unsafe { (connection.xlib.XGetSelectionOwner)(connection.display, self.selection) } != self.owner {
            return Err(io::Error::other("XIM server owner changed"));
        }
        Ok(())
    }

    fn request(&self, connection: &XConnection, window: Window) {
        let display = connection.display;
        unsafe {
            (connection.xlib.XConvertSelection)(display, self.selection, self.locales, self.locales, window, xlib::CurrentTime);
            (connection.xlib.XFlush)(display);
        }
    }

    fn renew_recovery_window(&mut self, connection: &XConnection) {
        let display = connection.display;
        unsafe {
            if self.recovery_window != 0 {
                (connection.xlib.XDestroyWindow)(display, self.recovery_window);
            }
            let root = (connection.xlib.XDefaultRootWindow)(display);
            self.recovery_window = (connection.xlib.XCreateSimpleWindow)(display, root, 0, 0, 1, 1, 0, 0, 0);
            (connection.xlib.XFlush)(display);
        }
    }

    fn idle_reply(&self, connection: &XConnection, event: &XEvent, suspended: bool) -> io::Result<bool> {
        if event.get_type() != xlib::SelectionNotify { return Ok(false); }
        let expected = if suspended { self.recovery_window } else { self.idle_window };
        if expected == 0 { return Ok(false); }
        let answer = unsafe { event.selection };
        if answer.requestor != expected || answer.selection != self.selection || answer.target != self.locales {
            return Ok(false);
        }
        // A matching reply proves the server answered; whether it supports the
        // LOCALES target is a separate question. A property None can also be
        // the X server's synthesized reply when the owner has died between
        // probes, so check the owner before treating it as recovery.
        if answer.property == 0 {
            self.ensure_owner(connection)?;
        }
        Ok(true)
    }

    fn check_key(&self, connection: &XConnection) -> io::Result<()> {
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
        self.request(connection, self.window);
        unsafe {
            let until = Instant::now() + SELECTION_LIMIT * 2;
            let mut event = std::mem::MaybeUninit::uninit();
            while (connection.xlib.XCheckIfEvent)(
                display,
                event.as_mut_ptr(),
                Some(matches_reply),
                std::ptr::from_ref(self).cast_mut().cast(),
            ) == 0 {
                let mut fd = libc::pollfd { fd: (connection.xlib.XConnectionNumber)(display), events: libc::POLLIN, revents: 0 };
                let remaining = until.saturating_duration_since(Instant::now());
                if remaining.is_zero() { return Err(io::Error::new(io::ErrorKind::TimedOut, "XIM selection timed out")); }
                if libc::poll(&mut fd, 1, remaining.as_millis().max(1) as i32) < 0 &&
                    io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return Err(io::Error::other("XIM selection did not answer"));
                }
            }
            // A SelectionNotify with property None is still an answer: the
            // server is alive but cannot convert LOCALES. The old probe treated
            // that as success, and killing the helper over it would be a new
            // launch-wide outage for IMs that do not implement this target.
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

struct PendingFilter {
    seq: u64,
    key: Key,
    deadline: Instant,
    ready: Option<Message>,
}

impl PendingFilter {
    fn accepts_release_key(&self, key: &Key) -> bool {
        self.key.pressed && !key.pressed && self.key.code == key.code && self.key.window == key.window
    }

    fn accepts_release(&self, request: &Request) -> bool {
        matches!(request, Request::Key(_, key) if self.accepts_release_key(key))
    }

    fn matches(&self, window: Window, event: &ImeEvent) -> bool {
        self.ready.is_none() && self.key.window == window && match event {
            ImeEvent::Forward(key) => self.key.code == key.code && self.key.pressed == key.pressed && self.key.time == key.time,
            ImeEvent::Start | ImeEvent::Update(..) | ImeEvent::End | ImeEvent::Commit(_) => true,
            _ => false,
        }
    }
}

fn deliver_ready(pending: &mut VecDeque<PendingFilter>, output: &mut impl Write) -> io::Result<()> {
    let mut wrote = false;
    while let Some(reply) = pending.front_mut().and_then(|key| key.ready.take()) {
        pending.pop_front();
        write_message(output, reply)?;
        wrote = true;
    }
    // The UI's key deadline runs from the moment the key was sent. Deliver a
    // ready decision before the caller pumps X events: an XIM call in that pump
    // can wait for the server, and a reply sitting in stdout's buffer for that
    // long looks exactly like a stalled helper.
    if wrote {
        output.flush()?;
    }
    Ok(())
}

/// Feed XIM callbacks through the ordered pending queue.
///
/// A callback can arrive synchronously from `XFilterEvent` or later through the
/// helper's callback channel. Both paths must resolve keys in the same order:
/// entries before the matching one are consumed silently, the matching entry is
/// consumed with the callback attached, and anything that matches no pending
/// key belongs to an already-confirmed key and is forwarded as-is.
fn dispatch_events(
    pending: &mut VecDeque<PendingFilter>,
    events: impl Iterator<Item = (Window, ImeEvent)>,
    focus_epoch: u64,
    output: &mut impl Write,
) -> io::Result<()> {
    for (window, event) in events {
        if let Some(index) = pending.iter().position(|key| key.matches(window, &event)) {
            for _ in 0..index {
                let press = pending.pop_front().unwrap();
                write_message(output, Message::Reply {
                    seq: press.seq, decision: KeyDecision::Consumed, events: Vec::new(),
                })?;
            }
            let key = pending.pop_front().unwrap();
            write_message(output, Message::Reply {
                seq: key.seq, decision: KeyDecision::Consumed, events: vec![(window, event)],
            })?;
            deliver_ready(pending, output)?;
        } else {
            write_message(output, Message::Ime(focus_epoch, window, event))?;
        }
    }
    Ok(())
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
    let mut server = if uses_external_xim() {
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
    let mut pending = VecDeque::<PendingFilter>::with_capacity(2);
    let mut deferred = None;
    let forward_grace = forward_grace();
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
    let mut idle_attempts = 0;
    let mut queued = false;
    // A selection probe can fail while the XIM itself is only slow. In that
    // state the helper must not kill the launch: every key is dispatched
    // locally and idle probes keep looking for the server. Once one answers,
    // reset the XIM focus and resume the normal path.
    let mut suspended = false;
    // After a resume, callbacks that belong to the ambiguous suspended key must
    // not be applied on top of its local Dispatch. Suppress them until the next
    // key enters the normal path.
    let mut awaiting_key = false;
    // Window/context traffic must not touch a server that has not answered a
    // selection probe. Queue it for the resume, and keep only the latest spot
    // per window (the cursor can move many times during a suspension).
    let mut suspended_requests: Vec<Request> = Vec::new();
    let mut suspended_spots: HashMap<Window, (i16, i16)> = HashMap::new();
    loop {
        unsafe {
            libc::alarm(2);
        }
        if descriptors[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            return Ok(());
        }
        if descriptors[0].revents & libc::POLLIN != 0 {
            let len = socket.recv(&mut buffer)?;
            if len == 0 {
                return Ok(());
            }
            deferred = Some(serde_json::from_slice(&buffer[..len])?);
        }
        let request = deferred.take_if(|request| !queued && (pending.is_empty()
            || (pending.len() == 1 && pending[0].accepts_release(request))));
        if let Some(request) = request {
            match request {
                Request::CheckReady => {
                    if ime.is_destroyed() {
                        return Err(io::Error::other("desktop XIM unavailable"));
                    }
                    if let Some(server) = &server {
                        server.ensure_owner(&xconn)?;
                        if ime.using_fallback() {
                            return Err(io::Error::other("desktop XIM unavailable"));
                        }
                    }
                    write_message(&mut output, Message::Ready)?;
                    output.flush()?;
                }
                Request::Create(window) => {
                    if suspended {
                        if suspended_requests.len() < 256 {
                            suspended_requests.push(Request::Create(window));
                        }
                    } else {
                        ime.create_context(window, false)
                            .map_err(|err| io::Error::other(format!("{err:?}")))?;
                    }
                }
                Request::Remove(window) => {
                    if suspended {
                        if suspended_requests.len() < 256 {
                            suspended_requests.push(Request::Remove(window));
                        }
                    } else {
                        let _ = ime.remove_context(window);
                    }
                }
                Request::Allow(window, allowed) => {
                    if suspended {
                        if suspended_requests.len() < 256 {
                            suspended_requests.push(Request::Allow(window, allowed));
                        }
                    } else {
                        ime.set_ime_allowed(window, allowed);
                        if ime.is_ime_allowed(window) != allowed {
                            return Err(io::Error::other("could not create input context"));
                        }
                        if focused == Some(window) {
                            let _ = ime.focus(window);
                        }
                    }
                }
                Request::Focus(window, focus, epoch) => {
                    // Anything already delivered belongs to the old focus
                    // generation. Tag it before the epoch advances: the UI
                    // must not apply a late commit to the window that is
                    // regaining focus under a new epoch.
                    if suspended || awaiting_key {
                        for _ in events.try_iter() {}
                    } else {
                        dispatch_events(&mut pending, events.try_iter(), focus_epoch, &mut output)?;
                    }
                    output.flush()?;
                    focus_epoch = epoch;
                    if focus {
                        focused = Some(window);
                        if !suspended {
                            let _ = ime.focus(window);
                        }
                    } else {
                        if focused == Some(window) {
                            focused = None;
                        }
                        if !suspended {
                            let _ = ime.unfocus(window);
                        }
                    }
                }
                Request::Spot(window, x, y) => {
                    if suspended {
                        suspended_spots.insert(window, (x, y));
                    } else {
                        ime.send_xim_spot(window, x, y);
                    }
                }
                Request::Key(seq, key) => {
                    if suspended {
                        // Do not feed keys to an unverified IM. The UI sees a
                        // normal Dispatch and types them while the idle probe
                        // keeps checking whether the server is answering again.
                        for _ in events.try_iter() {}
                        write_message(&mut output, Message::Reply {
                            seq, decision: KeyDecision::Dispatch, events: Vec::new(),
                        })?;
                        output.flush()?;
                    } else {
                        if awaiting_key {
                            // Discard callbacks that arrived after the resume
                            // but before this first key; they belong to the
                            // ambiguous suspended key. Only then start the
                            // resumed path and let this key's callbacks through.
                            for _ in events.try_iter() {}
                            awaiting_key = false;
                        }
                        // Callbacks left over from the previous request belong to
                        // earlier keys. Route them through the pending queue before
                        // feeding this key, so a delayed forward still confirms its
                        // own press rather than the key behind it.
                        dispatch_events(&mut pending, events.try_iter(), focus_epoch, &mut output)?;
                        let mut event = XEvent {
                            key: key.event(xconn.display),
                        };
                        let filtered =
                            unsafe { (xconn.xlib.XFilterEvent)(&mut event, key.window) } != 0;
                        let mut synchronous: Vec<_> = events.try_iter().collect();
                        // Xlib can invoke the IM callback synchronously inside
                        // XFilterEvent. A pending press cannot see that callback
                        // through the channel, so route a synchronous callback that
                        // matches the press here; otherwise it would wait for the
                        // full forward grace and probe even though XIM just spoke.
                        if pending.len() == 1 && pending[0].ready.is_none() {
                            if let Some(index) = synchronous
                                .iter()
                                .position(|(window, event)| pending[0].matches(*window, event))
                            {
                                let (window, event) = synchronous.remove(index);
                                let press = pending.pop_front().unwrap();
                                write_message(&mut output, Message::Reply {
                                    seq: press.seq, decision: KeyDecision::Consumed, events: vec![(window, event)],
                                })?;
                                output.flush()?;
                            }
                        }
                        // A pinyin engine can consume the press silently and
                        // forward only the release. When that release callback is
                        // synchronous, the pair is already decided: deliver the
                        // press and then the release in order instead of waiting
                        // for the grace timer.
                        let release_confirms_press = filtered
                            && pending.len() == 1
                            && pending[0].ready.is_none()
                            && pending[0].accepts_release_key(&key)
                            && synchronous.iter().any(|(window, event)| {
                                matches!(event, ImeEvent::Forward(forward)
                                    if *window == key.window && forward.code == key.code
                                        && !forward.pressed && forward.time == key.time)
                            });
                        if release_confirms_press {
                            let press = pending.pop_front().unwrap();
                            write_message(&mut output, Message::Reply {
                                seq: press.seq, decision: KeyDecision::Consumed, events: Vec::new(),
                            })?;
                            write_message(&mut output, Message::Reply {
                                seq, decision: KeyDecision::Consumed, events: synchronous,
                            })?;
                            output.flush()?;
                        } else {
                            let ready = if filtered && server.is_some() && synchronous.is_empty() { None } else {
                                let decision = if filtered { KeyDecision::Consumed } else { KeyDecision::Dispatch };
                                Some(Message::Reply { seq, decision, events: synchronous })
                            };
                            pending.push_back(PendingFilter { seq, key, deadline: Instant::now() + forward_grace, ready });
                            deliver_ready(&mut pending, &mut output)?;
                        }
                    }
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
            if let Some(server) = &server {
                if server.idle_reply(&xconn, &event, suspended)? {
                    if suspended {
                        // A matching selection reply proves the server is
                        // answering again. Apply the window/context traffic
                        // that arrived while suspended, reset the XIM focus so
                        // the old preedit cannot survive, discard callbacks
                        // generated by the reset, then take the normal path.
                        // Keep suspended set until the reset is drained so a
                        // late callback cannot be applied to the local key.
                        for request in suspended_requests.drain(..) {
                            match request {
                                Request::Create(window) => {
                                    let _ = ime.create_context(window, false);
                                }
                                Request::Remove(window) => {
                                    let _ = ime.remove_context(window);
                                }
                                Request::Allow(window, allowed) => {
                                    ime.set_ime_allowed(window, allowed);
                                }
                                _ => {}
                            }
                        }
                        for (window, (x, y)) in suspended_spots.drain() {
                            ime.send_xim_spot(window, x, y);
                        }
                        if let Some(window) = focused {
                            let _ = ime.unfocus(window);
                            let _ = ime.focus(window);
                        }
                        for _ in events.try_iter() {}
                        suspended = false;
                        awaiting_key = true;
                        eprintln!("[myterm] XIM probe answered; resuming desktop input");
                    }
                    idle_attempts = 0;
                    next_check = Instant::now() + SELECTION_LIMIT;
                    continue;
                }
            }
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
        if suspended || awaiting_key {
            for _ in events.try_iter() {}
        } else {
            dispatch_events(&mut pending, events.try_iter(), focus_epoch, &mut output)?;
        }
        output.flush()?;
        let mut timeout = -1;
        if let Some(server) = &mut server {
            let check_at = pending.front().map_or(next_check, |key| key.deadline);
            if Instant::now() >= check_at {
                if let Some(key) = pending.front() {
                    let seq = key.seq;
                    tracing::debug!(seq, "XIM await_server: filtered key without a forward or composition event");
                    write_message(&mut output, Message::Reply {
                        seq, decision: KeyDecision::AwaitServer, events: Vec::new(),
                    })?;
                    output.flush()?;

                    // The forward can arrive between the grace expiring and the
                    // selection round trip. A live callback decides the key
                    // without asking the server, and must not be left for the
                    // pump to attach to the key behind it.
                    dispatch_events(&mut pending, events.try_iter(), focus_epoch, &mut output)?;
                    output.flush()?;
                    if pending.front().map_or(true, |key| key.seq != seq) {
                        idle_attempts = 0;
                    } else {
                        unsafe { libc::alarm(3); }
                        server.ensure_owner(&xconn)?;
                        let check = server.check_key(&xconn);
                        // Callbacks generated while the probe blocked are still
                        // authoritative. Drain them before deciding the key, so
                        // a late press cannot be delivered after its release or
                        // masked by a selection timeout.
                        dispatch_events(&mut pending, events.try_iter(), focus_epoch, &mut output)?;
                        output.flush()?;
                        if pending.front().map_or(true, |key| key.seq != seq) {
                            idle_attempts = 0;
                        } else if let Err(error) = check {
                            if error.kind() == io::ErrorKind::TimedOut {
                                // The server owns the selection but did not
                                // answer this probe in two seconds. Do not take
                                // the whole launch down: tell the UI, replay the
                                // keys this helper already accepted locally,
                                // and keep probing from the idle path. Late
                                // callbacks for this key are discarded while
                                // suspended and until the next key enters the
                                // resumed path.
                                write_message(&mut output, Message::SelectionTimedOut)?;
                                while let Some(key) = pending.pop_front() {
                                    write_message(&mut output, Message::Reply {
                                        seq: key.seq, decision: KeyDecision::Dispatch, events: Vec::new(),
                                    })?;
                                }
                                output.flush()?;
                                for _ in events.try_iter() {}
                                server.renew_recovery_window(&xconn);
                                suspended = true;
                                idle_attempts = 0;
                                eprintln!("[myterm] XIM probe timed out; using local input until the server answers");
                            } else {
                                return Err(error);
                            }
                        } else {
                            pending.pop_front();
                            write_message(&mut output, Message::Confirmed(seq))?;
                            deliver_ready(&mut pending, &mut output)?;
                            output.flush()?;
                            idle_attempts = 0;
                        }
                    }
                } else {
                    if suspended {
                        // Recovery probes are advisory and repeat every second;
                        // they never decide a key or end the helper. Recreate the
                        // requestor so a reply already queued for the failed
                        // probe cannot count as a fresh answer, and verify the
                        // original owner before sending.
                        server.ensure_owner(&xconn)?;
                        server.request(&xconn, server.recovery_window);
                        idle_attempts = 0;
                    } else {
                        server.ensure_owner(&xconn)?;
                        if idle_attempts < 2 {
                            server.request(&xconn, server.idle_window);
                            idle_attempts += 1;
                        }
                    }
                }
                next_check = Instant::now() + SELECTION_LIMIT;
            }
            let wake = pending.front().map_or(next_check, |key| key.deadline);
            timeout = wake.saturating_duration_since(Instant::now()).as_millis() as i32 + 1;
        }
        queued = unsafe { (xconn.xlib.XPending)(xconn.display) } != 0;
        let read_request = deferred.is_none() && (pending.is_empty() || (pending.len() == 1 && pending[0].key.pressed));
        descriptors[0].events = if !queued && read_request { libc::POLLIN } else { 0 };
        let buffered = deferred.is_some() && pending.is_empty();
        unsafe {
            libc::alarm(0);
        }
        if unsafe { libc::poll(descriptors.as_mut_ptr(), 2, if queued || buffered { 0 } else { timeout }) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
}
