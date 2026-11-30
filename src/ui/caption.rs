//! The window's own title bar, drawn in the same strip as the menus.
//!
//! The window is created without decorations, so this module owns what the
//! platform used to draw: the drag area, the minimise / maximise / close
//! buttons, and a grab margin on every edge and corner for resizing.
//!
//! Drawing it here buys two things. The row a native caption occupied becomes
//! part of the menu strip, which is a row of terminal height on every screen.
//! And the strip looks the same on Kylin, Windows and every other desktop,
//! instead of following whatever the window manager happens to draw.
//!
//! What cannot be drawn here is the platform's own gestures - a double-click on
//! a native title bar that maximises, Aero snap, the window menu on
//! right-click. Those are handed back with [`egui::ViewportCommand`] as close as
//! egui allows: dragging starts a system move, so the window manager still owns
//! the drag itself and a drag to the screen edge still snaps on Windows.

use egui::{Align2, Color32, Context, CornerRadius, FontId, Id, Pos2, Rect, Sense, Stroke, Ui, Vec2};

use crate::ui::theme;

/// How thick the edge is that resizes the window, in points.
const RESIZE: f32 = 5.0;

/// The height of the strip itself.
pub const STRIP: f32 = 30.0;

/// What the pointer is over, when it is over one of our edges.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Edge {
    fn direction(self) -> egui::ResizeDirection {
        match self {
            Edge::Left => egui::ResizeDirection::West,
            Edge::Right => egui::ResizeDirection::East,
            Edge::Top => egui::ResizeDirection::North,
            Edge::Bottom => egui::ResizeDirection::South,
            Edge::TopLeft => egui::ResizeDirection::NorthWest,
            Edge::TopRight => egui::ResizeDirection::NorthEast,
            Edge::BottomLeft => egui::ResizeDirection::SouthWest,
            Edge::BottomRight => egui::ResizeDirection::SouthEast,
        }
    }

    fn cursor(self) -> egui::CursorIcon {
        match self {
            Edge::Left | Edge::Right => egui::CursorIcon::ResizeHorizontal,
            Edge::Top | Edge::Bottom => egui::CursorIcon::ResizeVertical,
            Edge::TopLeft | Edge::BottomRight => egui::CursorIcon::ResizeNwSe,
            Edge::TopRight | Edge::BottomLeft => egui::CursorIcon::ResizeNeSw,
        }
    }
}

/// Draw the resize margins for the whole window.
///
/// Called once per frame from inside the root panel, before its contents, so a
/// press on any edge belongs to the window rather than to whatever is drawn
/// underneath it. The edges are registered at the foreground so a panel border
/// cannot swallow them.
pub fn resize_margins(ctx: &Context) {
    let screen = ctx.content_rect();
    egui::Area::new(Id::new("resize-edges"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            for edge in [
                Edge::Left,
                Edge::Right,
                Edge::Top,
                Edge::Bottom,
                Edge::TopLeft,
                Edge::TopRight,
                Edge::BottomLeft,
                Edge::BottomRight,
            ] {
                let rect = edge_rect(screen, edge);
                let response = ui.interact(
                    rect,
                    Id::new(("resize-edge", edge as usize)),
                    Sense::click_and_drag(),
                );
                if response.hovered() {
                    ctx.set_cursor_icon(edge.cursor());
                }
                if response.drag_started() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(edge.direction()));
                }
            }
        });
}

/// The strip of `screen` that belongs to `edge`.
fn edge_rect(screen: Rect, edge: Edge) -> Rect {
    // The side bands start below the caption strip. The strip is the title and
    // the window buttons, and a five-point band over its right end would make
    // the close box's outer edge resize the window instead of closing it.
    let below_caption = screen.top() + STRIP;
    match edge {
        Edge::Left => Rect::from_min_max(
            Pos2::new(screen.left(), below_caption.min(screen.bottom() - RESIZE)),
            Pos2::new(screen.left() + RESIZE, screen.bottom() - RESIZE),
        ),
        Edge::Right => Rect::from_min_max(
            Pos2::new(screen.right() - RESIZE, below_caption.min(screen.bottom() - RESIZE)),
            Pos2::new(screen.right(), screen.bottom() - RESIZE),
        ),
        Edge::Top => Rect::from_min_max(
            Pos2::new(screen.left() + RESIZE, screen.top()),
            Pos2::new(screen.right() - RESIZE, screen.top() + RESIZE),
        ),
        Edge::Bottom => Rect::from_min_max(
            Pos2::new(screen.left() + RESIZE, screen.bottom() - RESIZE),
            Pos2::new(screen.right() - RESIZE, screen.bottom()),
        ),
        Edge::TopLeft => Rect::from_min_size(screen.min, Vec2::splat(RESIZE)),
        Edge::TopRight => Rect::from_min_size(
            Pos2::new(screen.right() - RESIZE, screen.top()),
            Vec2::splat(RESIZE),
        ),
        Edge::BottomLeft => Rect::from_min_size(
            Pos2::new(screen.left(), screen.bottom() - RESIZE),
            Vec2::splat(RESIZE),
        ),
        Edge::BottomRight => Rect::from_min_size(
            Pos2::new(screen.right() - RESIZE, screen.bottom() - RESIZE),
            Vec2::splat(RESIZE),
        ),
    }
}

/// The four zones of the caption row: what the title gets, what the menus get,
/// what can be dragged, and where the buttons sit.
///
/// Measured from the right edge inward, because the buttons must never be
/// squeezed out - a window with no close box is worse than one with a narrow
/// title. The drag strip is reserved before the menus, so at the minimum window
/// width there is still something to grab; only the title gives way.
pub struct Zones {
    /// The logo, and the blank to its right. The whole of it drags the window.
    pub title: Rect,
    pub menus: Rect,
    pub drag: Rect,
    pub buttons: Rect,
}

/// Buttons are three 44 pt cells.
const BUTTONS: f32 = 44.0 * 3.0;
/// The narrowest strip worth grabbing to move the window.
const DRAG: f32 = 48.0;
/// Room for the logo and its left margin, and no more: the name and version
/// used to sit here too, but the About window already says both, and a caption
/// that repeats them costs a menu or two of width.
const TITLE: f32 = 34.0;

impl Zones {
    /// Split `bar` into its zones. Every rect has a non-negative width, and
    /// they never overlap, whatever the window width.
    pub fn split(bar: Rect) -> Self {
        let buttons = Rect::from_min_max(
            Pos2::new((bar.right() - BUTTONS).max(bar.left()), bar.top()),
            bar.right_bottom(),
        );
        let drag_right = (buttons.left() - DRAG).max(bar.left());
        let title = Rect::from_min_max(
            bar.min,
            Pos2::new((bar.left() + TITLE).min(drag_right), bar.bottom()),
        );
        let menus = Rect::from_min_max(
            title.right_top(),
            Pos2::new(drag_right.max(title.right()), bar.bottom()),
        );
        let drag = Rect::from_min_max(
            Pos2::new(menus.right(), bar.top()),
            Pos2::new(buttons.left(), bar.bottom()),
        );
        Self {
            title,
            menus,
            drag,
            buttons,
        }
    }
}

/// What the strip's buttons did this frame.
#[derive(Default)]
pub struct Actions {
    pub maximize: bool,
    pub minimize: bool,
    pub close: bool,
}

/// Draw the window buttons on the right of `area`, and report what they did.
///
/// `area` is the strip the buttons own - the caller hands it the right end of
/// the caption row - and the buttons are placed from its right edge inward, so
/// the close box stays outermost whatever the window width.
pub fn buttons(ui: &mut Ui, area: Rect, maximized: bool) -> Actions {
    let mut actions = Actions::default();
    let button_w = 44.0;
    let height = area.height().min(STRIP);

    let mut x = area.right();
    for (glyph, kind) in [
        ("\u{2715}", 2u8), // close
        (if maximized { "\u{2750}" } else { "\u{25a1}" }, 1), // restore / maximise
        ("\u{2500}", 0),   // minimise
    ] {
        if x - button_w < area.left() {
            break;
        }
        let box_ = Rect::from_min_size(
            Pos2::new(x - button_w, area.top()),
            Vec2::new(button_w, height),
        );
        x -= button_w;
        let response = ui.interact(box_, Id::new(("caption", kind)), Sense::click());
        let hovered = response.hovered();
        if hovered {
            // Close goes red, the others lift the strip.
            let fill = if kind == 2 {
                Color32::from_rgb(0xc4, 0x2b, 0x1c)
            } else {
                ui.visuals().widgets.hovered.weak_bg_fill
            };
            ui.painter().rect_filled(box_, CornerRadius::ZERO, fill);
        }
        let colour = if hovered && kind == 2 {
            Color32::WHITE
        } else {
            theme::muted(ui)
        };
        ui.painter().text(
            box_.center(),
            Align2::CENTER_CENTER,
            glyph,
            FontId::proportional(11.0),
            colour,
        );
        if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            match kind {
                0 => actions.minimize = true,
                1 => actions.maximize = true,
                _ => actions.close = true,
            }
        }
    }
    actions
}

/// The drag handle: the part of the caption row that neither the menus nor the
/// buttons claim.
///
/// Pressing it asks the window manager to move the window, which keeps
/// snapping, tiling and the drag itself in the platform's hands rather than
/// reimplemented here. Kept as its own name for the caption's reserved strip;
/// [`drag_strip`] is the same thing for every other empty stretch.
pub fn drag_area(ui: &mut Ui, area: Rect) -> Actions {
    drag_strip(ui, area)
}

/// The logo at the left of the strip.
///
/// The name and version used to sit beside it and were removed: the About
/// window states both, and a window title bar repeating them only took width
/// away from the menus. What is left is one mark, on a strip whose empty space
/// drags the window.
pub fn title(ui: &mut Ui, _maximized: bool) {
    ui.add_space(8.0);
    theme::logo(ui, 15.0);
}

/// A strip that moves the window when dragged.
///
/// The caption used to offer exactly one such strip, forty-eight points wide
/// between the end of the menus and the minimise button; finding it was a
/// matter of luck. This is called for every empty stretch of chrome instead -
/// the caption's blank, the tab row's tail - so dragging the window works
/// wherever the pointer happens to be over nothing in particular.
///
/// The window manager does the moving (`StartDrag`), so snapping, tiling and
/// the drag itself stay the platform's business rather than reimplemented here.
pub fn drag_strip(ui: &mut Ui, area: Rect) -> Actions {
    drag_named(ui, area, "drag-strip")
}

/// The same, under a caller-chosen name, so two strips that happen to share
/// an x coordinate do not share an id.
/// A strip that moves the window when dragged, and claims nothing else.
///
/// [`drag_named`] takes clicks as well, which is right for a strip that is
/// nothing but background. A bar full of buttons needs the other half: this one
/// only answers a drag, so a press still reaches whatever widget is under it.
pub fn drag_only(ui: &mut Ui, area: Rect, name: &str) {
    if area.width() < 8.0 || area.height() <= 0.0 {
        return;
    }
    // `Sense::DRAG`, not `Sense::drag()`.
    //
    // The latter includes `FOCUSABLE`, so a strip this wide takes keyboard
    // focus on any press inside it - and the status bar is covered by one.
    // Clicking anywhere on the status bar then took focus off the terminal,
    // and the next keystroke went nowhere: `take_shortcuts` sees egui wanting
    // the keyboard and the terminal no longer holding it. `DRAG` is the same
    // gesture without the focus claim.
    let response = ui.interact(
        area,
        Id::new((name, area.left() as i32, area.top() as i32)),
        Sense::DRAG,
    );
    if response.drag_started() {
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
}

pub fn drag_named(ui: &mut Ui, area: Rect, name: &str) -> Actions {
    let mut actions = Actions::default();
    if area.width() < 8.0 || area.height() <= 0.0 {
        return actions;
    }
    let response = ui.interact(
        area,
        Id::new((name, area.left() as i32, area.top() as i32)),
        Sense::click_and_drag(),
    );
    if response.drag_started() {
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    if response.double_clicked() {
        actions.maximize = true;
    }
    actions
}

/// True when the window is maximised, read from egui's viewport info.
pub fn is_maximized(ctx: &Context) -> bool {
    ctx.input(|input| input.viewport().maximized.unwrap_or(false))
}

/// A hairline under the strip, drawn along `bar`'s own bottom edge rather than
/// wherever the cursor happens to be next.
pub fn separator(ui: &Ui, bar: Rect) {
    ui.painter().hline(
        bar.x_range(),
        bar.bottom(),
        Stroke::new(1.0, theme::border(ui)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every edge maps to a distinct resize direction and a distinct cursor;
    /// two edges sharing either would resize the wrong way.
    #[test]
    fn each_edge_resizes_its_own_way() {
        let edges = [
            Edge::Left,
            Edge::Right,
            Edge::Top,
            Edge::Bottom,
            Edge::TopLeft,
            Edge::TopRight,
            Edge::BottomLeft,
            Edge::BottomRight,
        ];
        for (index, edge) in edges.iter().enumerate() {
            for other in edges.iter().skip(index + 1) {
                assert_ne!(
                    edge.direction() as u8,
                    other.direction() as u8,
                    "two edges resize the same way"
                );
            }
        }
        assert_eq!(Edge::Left.cursor(), egui::CursorIcon::ResizeHorizontal);
        assert_eq!(Edge::Top.cursor(), egui::CursorIcon::ResizeVertical);
    }

    /// The strip has to hold together at every width the window can be: no zone
    /// may overlap another, none may be inside-out, the buttons must stay at
    /// the right edge, and there must always be something to drag by.
    #[test]
    fn the_zones_hold_together_at_every_width() {
        for width in [760.0f32, 900.0, 1200.0, 2400.0] {
            let bar = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(width, STRIP));
            let zones = Zones::split(bar);
            assert!(zones.title.width() >= 0.0, "{width}: title inside out");
            assert!(zones.menus.width() >= 0.0, "{width}: menus inside out");
            assert!(zones.drag.width() >= 0.0, "{width}: drag inside out");
            assert!(zones.buttons.width() >= 0.0, "{width}: buttons inside out");
            assert_eq!(
                zones.buttons.right(),
                bar.right(),
                "{width}: the close box must sit at the corner"
            );
            assert_eq!(
                zones.buttons.width(),
                BUTTONS.min(width),
                "{width}: the buttons were squeezed"
            );
            // Adjacent zones abut, and never cross into each other.
            assert_eq!(zones.menus.left(), zones.title.right(), "{width}: title/menus");
            assert_eq!(zones.drag.left(), zones.menus.right(), "{width}: menus/drag");
            assert_eq!(zones.buttons.left(), zones.drag.right(), "{width}: drag/buttons");
            // A window you cannot move is worse than a cramped one.
            assert!(
                zones.drag.width() >= DRAG.min(width - BUTTONS),
                "{width}: nothing to drag the window by ({})",
                zones.drag.width()
            );
        }
    }
}
