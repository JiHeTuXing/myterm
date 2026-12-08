use std::collections::HashSet;
use x11_dl::xlib::KeyCode as XKeyCode;
use x11rb::protocol::xproto::ConnectionExt;

/// Track which keys are modifiers, so we can properly replay them when they were filtered.
#[derive(Debug, Default)]
pub struct ModifierKeymap {
    // Maps keycodes to modifiers
    modifiers: HashSet<XKeyCode>,
}

impl ModifierKeymap {
    pub fn new() -> ModifierKeymap {
        ModifierKeymap::default()
    }

    pub fn is_modifier(&self, keycode: XKeyCode) -> bool {
        self.modifiers.contains(&keycode)
    }

    pub fn reload_from_x_connection(&mut self, xconn: &super::XConnection) {
        let conn = xconn.xcb_connection();
        let Ok(cookie) = conn.get_modifier_mapping() else { return };
        if let Ok(mapping) = super::reply::receive(conn, cookie, super::reply::deadline()) {
            self.modifiers = mapping.keycodes.into_iter().filter(|code| *code != 0).collect();
        }
    }
}
