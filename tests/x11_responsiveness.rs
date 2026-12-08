#![cfg(target_os = "linux")]

use std::sync::mpsc;
use std::time::{Duration, Instant};
use winit::event::{Event, WindowEvent};
use winit::event_loop::EventLoop;
use winit::platform::{pump_events::EventLoopExtPumpEvents, x11::EventLoopBuilderExtX11};
use winit::window::Window;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, InputFocus, PropMode,
};
use x11rb::wrapper::ConnectionExt as _;

#[test]
#[ignore = "requires a private Xvfb display"]
#[allow(deprecated)]
fn focus_and_monitor_refresh_dispatch_while_replies_are_delayed() {
    assert_eq!(std::env::var("MYTERM_PRIVATE_X11_TEST").as_deref(), Ok("1"));
    let mut event_loop = EventLoop::builder()
        .with_x11()
        .with_any_thread(true)
        .build()
        .unwrap();
    let window = event_loop
        .create_window(Window::default_attributes())
        .unwrap();
    let window_id = u64::from(window.id()) as u32;
    let monitors: Vec<_> = window.available_monitors().collect();
    assert!(!monitors.is_empty());
    let (peer, screen) = x11rb::connect(None).unwrap();
    let atom = |name| peer.intern_atom(false, name).unwrap().reply().unwrap().atom;
    let protocols = atom(b"WM_PROTOCOLS");
    let delete = atom(b"WM_DELETE_WINDOW");
    let settings = atom(b"_XSETTINGS_SETTINGS");
    let marker = ClientMessageEvent::new(32, window_id, protocols, [delete, 0, 0, 0, 0]);
    peer.send_event(false, window_id, EventMask::NO_EVENT, marker)
        .unwrap()
        .check()
        .unwrap();
    let mut ready = false;
    let startup_deadline = Instant::now() + Duration::from_secs(8);
    while !ready && Instant::now() < startup_deadline {
        event_loop.pump_events(Some(Duration::from_millis(25)), |event, _| {
            ready |= matches!(
                event,
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested,
                    ..
                }
            );
        });
    }
    assert!(ready);
    let (release, dispatch) = mpsc::channel();
    let server = std::thread::spawn(move || {
        peer.grab_server().unwrap().check().unwrap();
        peer.set_input_focus(InputFocus::PARENT, window_id, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        peer.change_property8(
            PropMode::REPLACE,
            window_id,
            settings,
            AtomEnum::STRING,
            b"refresh",
        )
        .unwrap()
        .check()
        .unwrap();
        peer.send_event(false, window_id, EventMask::NO_EVENT, marker)
            .unwrap()
            .check()
            .unwrap();
        let answered = dispatch.recv_timeout(Duration::from_secs(4)).is_ok();
        peer.ungrab_server().unwrap().check().unwrap();
        (answered, peer)
    });
    let mut focused = false;
    let mut delivered = false;
    let end = Instant::now() + Duration::from_secs(8);
    while !delivered && Instant::now() < end {
        event_loop.pump_events(Some(Duration::from_millis(25)), |event, _| match event {
            Event::WindowEvent {
                event: WindowEvent::Focused(true),
                ..
            } => focused = true,
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                assert_eq!(window.available_monitors().collect::<Vec<_>>(), monitors);
                window.request_user_attention(Some(winit::window::UserAttentionType::Informational));
                let _ = release.send(());
                delivered = true;
            }
            _ => {}
        });
    }
    let (answered, peer) = server.join().unwrap();
    assert!(answered, "dispatch waited for the X server to resume");
    assert!(focused && delivered);
    peer.change_property8(
        PropMode::REPLACE,
        window_id,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::STRING,
        b"invalid hints",
    )
    .unwrap()
    .check()
    .unwrap();
    peer.change_property8(
        PropMode::REPLACE,
        peer.setup().roots[screen].root,
        AtomEnum::RESOURCE_MANAGER,
        AtomEnum::STRING,
        b"Xft.dpi: 144\n",
    )
    .unwrap()
    .check()
    .unwrap();
    peer.change_property8(
        PropMode::REPLACE,
        window_id,
        AtomEnum::RESOURCE_MANAGER,
        AtomEnum::STRING,
        b"refresh",
    )
    .unwrap()
    .check()
    .unwrap();
    let end = Instant::now() + Duration::from_secs(4);
    let mut scaled = false;
    while !scaled && Instant::now() < end {
        event_loop.pump_events(Some(Duration::from_millis(25)), |event, _| {
            if let Event::WindowEvent {
                event: WindowEvent::ScaleFactorChanged { scale_factor, .. },
                ..
            } = event
            {
                assert_eq!(window.scale_factor(), scale_factor);
                scaled |= scale_factor == 1.5;
            }
        });
    }
    assert!(scaled, "healthy DPI refresh after timeout");
}
