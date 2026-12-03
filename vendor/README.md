# vendor/

Patched copies of dependencies, and nothing else. Every change is listed here
with the reason, so an upgrade can be merged by hand instead of by diff-reading
three crates.

All three are wired in through `[patch.crates-io]` in `Cargo.toml`. Nothing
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
| `winit_integration::is_invisible_or_minimized` | `window.is_minimized()` — `GetProperty(_NET_WM_STATE)` | takes a `minimized: bool`; callers pass `viewport.info.minimized` (`WinitApp::window_minimized`) |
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

**Scope:** the `PhysicalSize` cache and the IME changes are `x11` behaviour but
compile everywhere; the clipboard text change is a comment.

## `winit` 0.30.13

**1. `_NET_WM_STATE` is cached.** `SharedState.net_wm_state` is filled once on
first use and refreshed from `property_notify` (the window already subscribes
to `PROPERTY_CHANGE`). `is_minimized` and `is_maximized` read it instead of
issuing `GetProperty` — which eframe did twice per frame.

**2. `inner_size_physical()` reads `SharedState.size`.** That field is
maintained by `configure_notify`; the only time it is empty is between
`CreateWindow` and the first `ConfigureNotify`, so that one read is filled in
and written back. The old version did `GetGeometry` and `.unwrap()`d it.

**3. `inner_position_physical()` reads `SharedState.inner_position`**, falls
back to `TranslateCoordinates` and **no longer unwraps**. The old `.unwrap()`
panicked the process on a broken connection — during recovery that would replace
a controlled restart with an abort.

**4. Every synchronous reply has a deadline** (`util/reply_deadline.rs`).
`await_reply` polls `xcb_poll_for_reply64` and sleeps on the connection
descriptor for at most two seconds, then discards the reply. Without it a
server that stops serving this client parks the UI thread in libxcb's
`poll(fd, -1)` with no way out. Applied to `get_property`, `get_geometry` and
`translate_coordinates` - the three round trips on eframe's frame and event
paths. A timeout is reported as `X11Error::ReplyTimeout` /
`GetPropertyError::TimedOut`, both of which the callers already handle by
falling back to a default.

The deadline cannot rescue a wedged connection: once the server stops reading
this client, every later reply times out too, and `swap_buffers` is still
blocked inside Mesa. `src/recovery.rs` is what guarantees the window comes
back. Measured 2026-12-03 on a machine without a GPU (llvmpipe): the freeze
under both test shims happens in Mesa's swap, so this patch never fires there;
it needs a machine with a real driver to exercise.

**Removing this:** delete `vendor/winit`, drop the patch entry, rebuild — then
expect `ci/x11-roundtrips.sh` to fail with three `GetProperty(_NET_WM_STATE)`
and four `GetGeometry` per frame.

Upstream status (checked 2026-12-03): winit 0.31.0-beta.4 still reads
`_NET_WM_STATE` with `get_property(...).reply()`; there is no event-driven
version. eframe 0.38.0 (`run.rs:227/382`, `glow_integration.rs:796/895/1433/
1603/1612`) has more call sites than 0.36.2, not fewer. egui PR #7760 ("receive
window scale factor and size via events") is still an open draft.
