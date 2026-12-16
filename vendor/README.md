# vendor/

Patched copies of dependencies, and nothing else. Every change is listed here
with the reason, so an upgrade can be merged by hand instead of by diff-reading
each crate.

All six are wired in through `[patch.crates-io]` in `Cargo.toml`. Nothing
here touches `/home/lmz/vendor`, which is the offline registry for the whole
machine.

## `eframe` 0.36.2

**1. GLX-first aborts on Kylin V10 SP1 (aarch64, Mesa 20).** One line in
`src/native/glow_integration.rs`: `glutin_winit::ApiPreference::FallbackEgl`
became `PreferEgl`.

On that machine `glXCreateContext` fails and winit aborts in `XMapRaised` with
`GLXBadContextTag` before the EGL fallback runs; EGL works. `FallbackEgl`
promises a fallback it does not deliver.

**2. No X round trip on the frame path.** `winit`, `egui-winit` and eframe used
to ask the X server for state they already had, once per frame:

| Where | Was | Now |
|---|---|---|
| `winit_integration::is_invisible_or_minimized` | `window.is_minimized()` — `GetProperty(_NET_WM_STATE)` | unchanged signature; the *winit* patch below makes `is_minimized()` read a cached list instead of the server |
| `glow_integration.rs:855/929` (paint) | `window.inner_size()` — `GetGeometry` | `egui_winit::State::physical_size()` (cached from `Resized`) |
| `glow_integration.rs:1884` (immediate viewport) | same | same |
| `glow_integration.rs:1653/1662` | two `inner_size()` calls for egui#4196 | `#[cfg(feature = "wayland")]` — the issue is Wayland-only, and this build has no Wayland backend |

Each of those waits for a reply with no timeout; one unanswered reply froze the
UI thread for good. The field stack was `libxcb poll ← x11rb
GetPropertyReply ← winit PropIterator::next_window`. `ci/x11-roundtrips.sh`
measures the X traffic and fails the build if the steady-state count of
`GetGeometry`/`GetProperty`/`TranslateCoordinates` is not zero.

**3. `ViewportInfo` reads are throttled** (`refresh_viewport_info`,
`update_viewport_info_cheap`, `VIEWPORT_INFO_TTL`): the maximized/minimized
pair is re-read on the events that can change it, not on every frame.

**Scope:** glow and wgpu paths both, except the GLX preference which is
glow-only. The wgpu path is not built in this project.

**Removing this:** delete `vendor/eframe`, drop the patch entry, rebuild, and
check that (a) the window still opens on Kylin, and (b) `ci/x11-roundtrips.sh`
keeps passing on a stock eframe — it will not, which is the point.

## `egui-winit` 0.36.2

**1. `State::cached_size` / `physical_size()`.** The size comes from the last
`Resized` event instead of `window.inner_size()` (a `GetGeometry` round trip
per frame on X11, which `take_egui_input` paid on every frame).

**2. IME does not destroy its input context on focus changes.** On Linux,
`handle_platform_output` used to call `set_ime_allowed(false)` whenever egui
reported no IME demand, which is every time focus leaves a text widget — and
`XDestroyIC` + `XCreateIC` are two synchronous XIM requests each, awaited with
no timeout. The context now stays alive for as long as the window has focus.

**3. `set_ime_cursor_area` only on a real move.** It used to resend on every
key press (`|| !events.is_empty()`), which is a synchronous `XSetICValues` per
typed character. The rectangle only has to be right when it changes.

**4. Clipboard comment corrected.** `Clipboard::get`'s doc said a missed
deadline loses the backend handle; since the clipboard fix it is collected on
the next call instead. The comment now says what the code does.

**5. `Clipboard::get` caps what it returns.** The read already had a two-second
deadline, but no size limit. `get()` runs on the event-loop thread and
`on_keyboard_input` builds `Event::Paste` from its result, so a selection owner
offering hundreds of megabytes turned one `Ctrl+V` into two full copies of that
string — one here, one in the `replace("\r\n", "\n")` — before myterm's own
8 MiB check ever ran. All five return paths now go through `capped()`, which
refuses rather than truncates: half a command is worse than no command. The
`replace` is also skipped when the text holds no `\r`, which is the common case.

**Scope:** the `PhysicalSize` cache and the IME changes are `x11` behaviour but
compile everywhere; the clipboard changes apply to every backend.

## `winit` 0.30.13

**1. `_NET_WM_STATE` is cached.** `SharedState.net_wm_state` is filled on first
use and refreshed from `property_notify` (the window already subscribes to
`PROPERTY_CHANGE`). `is_minimized` and `is_maximized` read it instead of
issuing `GetProperty` — which eframe did twice per frame.

The cache is three-state (`NetWmState::{Unread, Known, Unavailable}`) because a
failure must be remembered too. Caching only successful reads made a display
without a window manager retry on every frame: measured by
`ci/x11-roundtrips.sh` at 1490 `GetProperty(_NET_WM_STATE)` in forty seconds,
about one per frame — the exact cost this cache exists to remove. `Unavailable`
is cleared by the next `PropertyNotify`, so a window manager that appears later
still gets picked up.

**2. `inner_size_physical()` reads `SharedState.size`.** That field is
maintained by `configure_notify`; the only time it is empty is between
`CreateWindow` and the first `ConfigureNotify`, so that one read is filled in
and written back. The old version did `GetGeometry` and `.unwrap()`d it.

**3. `inner_position_physical()` reads `SharedState.inner_position`**, falls
back to `TranslateCoordinates` and **no longer unwraps**. The old `.unwrap()`
panicked the process on a broken connection — during recovery that would replace
a controlled restart with an abort.

**4. `get_xim_servers` was removed.** It was a synchronous
`GetProperty(_XIM_SERVERS)` on the main connection during `PotentialInputMethods::new`,
and its result was stored in a field that nothing ever read. On Linux the
startup probe has a two-second budget. A separate `--xim-helper` owns the
live XIM display, contexts, filters, focus and lookup calls. With no external
XMODIFIERS (or `@im=local`), the helper runs Xlib's local input method and
skips the external-server selection check. Cursor updates are coalesced per
window at 50 ms intervals. The UI queues keys with a focus generation and sends up
to eight events ahead. Only the queue head has a decision deadline (200 ms).
A filtered key without callbacks is provisional for an external XIM: Xlib can
report it as filtered even when fcitx is stopped. A matching forward or composition
event confirms it; a matching forwarded release can also confirm a silent press
of the same physical key. Synchronous callbacks from `XFilterEvent` and callbacks
delivered later through the event channel share the same pending queue, so a
release forward confirms its silent press either way. Other keys and focus
changes cannot pass the pair.
If there is no such event after 50 ms by default, the helper probes the
server selection with a two-second budget. Idle probes use a separate requestor
window and the normal event loop. A missed idle reply gets one retry after a
second; idle timeouts and refusals are advisory and never end the helper. While
the owner survives, the helper continues handling input and can receive a late
reply. Merely owning a selection
does not prove that the input method is answering. Ordinary unfiltered keys do not
pay for a selection round trip. A key probe that times out suspends XIM instead:
accepted keys are replayed locally, subsequent keys dispatch locally, callbacks
are drained while suspended and until the next key enters the resumed path, and
one-second idle probes resume the desktop path without ending the helper. A
helper process exit, a change of selection owner, or a UI reply timeout replaces
the helper through a supervisor: the old IPC is dropped, pending keys are
replayed locally, and retries back off from 500 ms to 30 s. A replacement
receives the existing windows, allowed states, focus and spots, and reports
Ready only after XIM opens and the selection owner still matches. The UI
dismisses preedit before replaying unconfirmed keys in order. Keys invalidated
by a focus change are not
replayed into the new window, even on refocus to the same XID. The queue admits
1024 press/release events before falling back to the local keyboard. The X event loop yields to redraws after 8 ms or 128
events, checking the time between events. The helper watchdog gives a key selection
probe three seconds and other event-loop operations two seconds. The
window then displays the input-method notice and handles keys through XKB.

**5. Property and geometry reply budgets.** The backend loads
`xcb_poll_for_reply64` (or its 32-bit sequence counterpart) from `libxcb.so.1`. Each geometry lookup,
window hierarchy walk and paged property read has a 250 ms reply budget.
Window creation and fullscreen changes also use a bounded `GetInputFocus`
barrier before polling a void request's sequence on the same connection. A
successful void request sends no reply: without a later response, polling it
alone need not make progress. Both waits share one deadline.
Window creation releases its X window on failure and configures keyboard
auto-repeat through a bounded XKB reply.
Missing geometry falls back to border metrics. Other X calls, socket writes
and Mesa buffer swaps retain the process-level watchdog and recovery path.
`ci/x11-ime.sh` stops a dedicated fcitx on a private display and checks the
terminal input stream across fallback and recovery.

**Removing this:** delete `vendor/winit`, drop the patch entry, rebuild — then
expect `ci/x11-roundtrips.sh` to fail with three `GetProperty(_NET_WM_STATE)`
and four `GetGeometry` per frame.

Upstream status (checked 2026-12-03): winit 0.31.0-beta.4 still reads
`_NET_WM_STATE` with `get_property(...).reply()`; there is no event-driven
version. eframe 0.38.0 (`run.rs:227/382`, `glow_integration.rs:796/895/1433/
1603/1612`) has more call sites than 0.36.2, not fewer. egui PR #7760 ("receive
window scale factor and size via events") is still an open draft.

## `russh-sftp` 3.0.1

**1. `read_dir_limited`.** The upstream `read_dir` collects every NAME page
before returning, so a server can make the client allocate an unbounded
directory. The new method stops after `max` visible entries and reports
whether there was another one.

- `.` and `..` do not count against the cap: a directory with exactly `max`
  real entries is not reported as truncated just because the server also sent
  its dot entries.
- The handle is closed on every exit, including a read error, a truncated
  listing and a server that returns empty NAME pages without progress. The
  close is bounded by a five second timeout.
- A server that answers `READDIR` with an endless run of empty NAME pages is
  stopped after 1024 pages instead of spinning forever. Only pages with at
  least one non-dot entry reset that progress counter.
- A future dropped while waiting for READDIR still closes the handle: a
  `Drop` guard calls the existing synchronous `close_nowait`. Normal completion
  uses a bounded five second CLOSE wait and re-checks that the reply is an OK
  STATUS; a failed or malformed acknowledgement is returned to the caller.
- OPENDIR runs in a small task with a oneshot back to the caller. If the
  caller is cancelled before receiving the HANDLE, the late HANDLE is closed
  with `close_nowait` instead of being discarded. OPENDIR has a per-request
  180 second timeout; if it expires, or the HANDLE can no longer be
  attributed, the SFTP subsystem is closed and marked so the connection actor
  opens a fresh one.
- The listing keeps at most 10,000 visible entries and 16 MiB of names and
  metadata. Exceeding either cap reports `truncated`, which recursive callers
  already treat as an incomplete listing.
- `read_dir_limited_cancellable` checks a transfer's cancel flag between
  pages; `list_with_status_cancellable` uses it for recursive downloads.
- `close_nowait` carries `#[allow(deprecated)]` for `Atomic::fetch_update`; the
  alternative name is newer than this crate's MSRV, and this is the only
  change in `rawsession.rs`.

Callers that only need the cap use `read_dir_limited`; recursive copy/delete
still refuse to treat a truncated list as complete. Removing this: delete
`vendor/russh-sftp`, drop the patch entry, and restore the `sftp::list` cap in
`src/ssh/sftp.rs` to the upstream whole-directory `read_dir` (which loses the
memory bound).

## `russh` 0.64.1

**1. `ChannelOpener` and global requests.** `Handle::channel_opener()` returns a
clonable sender for opening session and direct-tcpip channels, plus
`tcpip_forward`/`cancel_tcpip_forward`, from a detached task. myterm uses it so
a slow or unanswered `CHANNEL_OPEN` or forward request can time out without
disconnecting the whole SSH connection, and channel opens no longer block the
connection actor. `ChannelOpener` keeps a cleanup guard for a still-pending
open; if its future is dropped, `Client::Session` receives
`Msg::ChannelOpenCancel` and removes the pending entries from both channel maps
(closing the channel if confirmation had already arrived).

**2. Late confirmation cleanup and sender-map bookkeeping.** When a server
confirms a channel after its opener future was dropped, `client/encrypted.rs`
sends `CHANNEL_CLOSE` and removes the channel instead of leaving it open on the
server. A confirmation for an already-cancelled pending id is likewise closed
rather than treated as a protocol error (`Inconsistent`) that killed the whole
connection. Normal client- and server-initiated `close()` calls remove the
sender entry from `Session.channels`, and the `CHANNEL_CLOSE` handlers remove it
even when the protocol-side channel was already removed by the local close.

**3. Cancellation-safe confirmation window updates.** `WindowSizeRef` uses a
`std::sync::Mutex` instead of `tokio::sync::Mutex` across `channels/mod.rs`,
`channels/io/tx.rs`, `client/{mod,encrypted,session}.rs` and
`server/{session,encrypted}.rs`. Its critical sections never await; the old
async lock could be dropped between receiving `ChannelMsg::Open` and handing the
returned `Channel` to its owner. The late-open cancellation/confirmation cleanup
is on the client side, which is what myterm opens; server-side outbound-channel
confirmation handling is otherwise left upstream-compatible.

Removing this: delete `vendor/russh`, revert the `ChannelOpener`/reply-closed
usage in `src/ssh/client.rs` back to `Handle`-based opens, and drop the `russh`
entry in `[patch.crates-io]`; then rebuild. Expect slow channel opens and
forward requests to block the connection loop or tear down the whole connection
again, and late channel confirmations to leak server-side channels. The
upstream crate is Apache-2.0 licensed; the repository's `LICENSE` is kept
alongside the source.

## `vt100` 0.16.2

**1. Scrollback can be trimmed after a resize.** `Screen::set_scrollback_len`
and `Grid::set_scrollback_len` are new. The crate counts scrollback by rows and
only resizes the visible rows on `set_size`; new rows use the new column count.
A narrower resize additionally clips existing scrollback rows and clears stale
wrap flags (see section 5).
A 64 MB budget therefore has to lower the row count when the window becomes
wider, and the original public API had no setter.

**2. OSC 8 hyperlinks.** `Screen` keeps a bounded table of link targets and
each `Cell` stores a small index, so a hyperlink scrolls with its text and
`link_at` can prefer the application-declared URL over text scanning. The
table is capped at 4096 targets; an over-cap link is simply not clickable.
Only `http`, `https` and `ftp` targets are opened.

**3. Alternate-screen generation.** `Screen::alternate_generation` counts
entries and exits so the UI can discard a command line even when a full-screen
program entered and left between two draws.

**4. OSC 8 parameter overflow.** A target that reaches vte's 16-parameter
limit is rejected rather than stored truncated.

**5. Wide-character boundary cleanup on resize.** `Row::resize` and
`Row::truncate` now clear a trailing wide-cell base (or orphan continuation)
left after the other half is cut off, and `Row`/`Screen::text` guard their
cell access and size arithmetic instead of unwrapping a missing neighbour.
Debug builds also validate the row wide-pair invariant after resize/truncate.
`Grid` cell accessors return `None` outside the current grid size, and
narrowing a grid truncates scrollback rows to the new width and clears stale
wrap flags, so old history cannot expose or paint a half-wide character past
the new edge. The alternate screen has no scrollback.
A wide character at the last columns used to leave an orphan when a panel was
narrowed; the next write at that column panicked in `screen.rs`. The `Row`
boundary tests and randomized resize/write invariant tests live in
`src/terminal.rs`. `Emulator::new`, `reset_screen` and `resize` share the same
2x2 minimum-size rule.

`src/screen.rs`, `src/grid.rs`, `src/row.rs`, `src/cell.rs` and
`src/perform.rs` changed. Removing this: delete `vendor/vt100`, drop the patch
entry, rebuild, and expect wide-window scrollback memory to exceed the budget
again, OSC 8 links to be ignored, and resize across a wide character to panic
again. The upstream crate is MIT licensed; its `LICENSE` is kept alongside the
source.
