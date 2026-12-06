//! The docked SFTP browser must never decide how wide its dock is.
//!
//! A resizable `egui::Panel` re-reads its own width from the rect its body
//! occupied on the previous frame. A browser that overflows by a pixel - a wide
//! table, a long path, a row of buttons - therefore widens the dock by a pixel
//! every frame until the terminal next to it is squeezed into a sliver.

use egui::{CentralPanel, Context, Panel, Pos2, RawInput, Rect, Vec2};
use myterm::ssh::transfer::Queue;
use myterm::ui::browser::Browser;
use myterm::ui::fill_available;

const SCREEN: Vec2 = Vec2::new(1440.0, 900.0);
/// Narrow single-pane dock through wide two-pane dock.
const DOCKS: [f32; 5] = [260.0, 360.0, 520.0, 760.0, 900.0];

/// Run `frames` frames of "dock on the right, terminal in what is left" and
/// report, per frame, (dock width, room left for the terminal, width the
/// browser actually drew itself at).
fn run(dock: f32, frames: usize) -> Vec<(f32, f32, f32)> {
    let ctx = Context::default();
    let queue = Queue::new();
    let mut browser = Browser::new();
    let mut raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)),
        predicted_dt: 1.0 / 60.0,
        ..Default::default()
    };

    let mut seen = Vec::new();
    for index in 0..frames {
        raw.time = Some(index as f64 / 60.0);
        let mut output = ctx.run_ui(raw.clone(), |root| {
            CentralPanel::default().show(root, |ui| {
                let mut asked = 0.0;
                let panel = Panel::right("sftp-panel")
                    .resizable(true)
                    .default_size(dock)
                    .size_range(260.0..=900.0)
                    .show(ui, |ui| {
                        fill_available(ui, |ui| {
                            browser.ui(ui, None, &queue);
                            asked = ui.min_rect().width();
                        });
                    });
                seen.push((panel.response.rect.width(), ui.available_width(), asked));
            });
        });
        // There is no renderer here, so drain the font atlas by hand.
        output.textures_delta.clear();
        raw.events.clear();
    }
    seen
}

#[test]
fn dock_holds_its_width_frame_after_frame() {
    for dock in DOCKS {
        let seen = run(dock, 40);
        let widths: Vec<f32> = seen.iter().map(|(width, _, _)| *width).collect();
        let widest = widths.iter().copied().fold(f32::MIN, f32::max);
        let narrowest = widths.iter().copied().fold(f32::INFINITY, f32::min);
        assert!(
            widest - narrowest <= 2.0,
            "a {dock} px dock drifted over 40 frames: {widths:?}"
        );

        let terminal = seen.last().unwrap().1;
        assert!(
            terminal > SCREEN.x - dock - 80.0,
            "a {dock} px dock ate into the terminal, leaving only {terminal} px"
        );
    }
}

#[test]
fn browser_fits_the_dock_it_was_given() {
    for dock in DOCKS {
        let seen = run(dock, 10);
        let (dock, _, asked) = *seen.last().unwrap();
        assert!(
            asked <= dock + 1.0,
            "browser drew itself {asked} px wide in a {dock} px dock - it is being clipped"
        );
    }
}

#[test]
fn follow_mode_stays_within_the_dock() {
    for dock in DOCKS {
        let ctx = Context::default();
        let queue = Queue::new();
        let mut browser = Browser::new();
        browser.follow_cwd = true;
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)),
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        };
        // Ten frames with follow mode on and no connection: the toggle has to
        // fit in whatever width the dock was given, at every width.
        for index in 0..10 {
            raw.time = Some(index as f64 / 60.0);
            let mut output = ctx.run_ui(raw.clone(), |root| {
                CentralPanel::default().show(root, |ui| {
                    let panel = Panel::right("follow-toggle-panel")
                        .resizable(true)
                        .default_size(dock)
                        .size_range(260.0..=900.0)
                        .show(ui, |ui| {
                            fill_available(ui, |ui| {
                                browser.ui(ui, None, &queue);
                            });
                        });
                    assert!(
                        panel.response.rect.width() <= dock + 1.0,
                        "follow mode pushed the {dock} px dock out to {} px",
                        panel.response.rect.width()
                    );
                });
            });
            output.textures_delta.clear();
            raw.events.clear();
        }
    }
}

/// A dock narrower than the configured column widths must not push itself
/// wider, and must not let the squeeze become the preference.
///
/// This is the regression the draggable columns introduced: `egui_extras` sums
/// `initial` columns and never shrinks them, so a 260px dock holding the
/// default 260/78 preference drew itself 354px wide - and a resizable panel
/// grows to whatever its content asks for. The second half matters just as
/// much: the widths the table reports back while the dock is narrow are the
/// dock's, not the user's, and storing them would shrink the column for good.
#[test]
fn narrow_docks_squeeze_the_columns_without_keeping_the_squeeze() {
    /// Draw the browser in a box of exactly `width` and report what it asked.
    fn frame(ctx: &Context, raw: &mut RawInput, browser: &mut Browser, width: f32) -> f32 {
        let queue = Queue::new();
        let mut asked = 0.0;
        let mut output = ctx.run_ui(raw.clone(), |root| {
            CentralPanel::default().show(root, |ui| {
                let rect = Rect::from_min_size(ui.cursor().min, Vec2::new(width, 700.0));
                myterm::ui::fill_rect(ui, rect, egui::Layout::top_down(egui::Align::Min), |ui| {
                    browser.ui(ui, None, &queue);
                    asked = ui.min_rect().width();
                });
            });
        });
        output.textures_delta.clear();
        raw.events.clear();
        asked
    }

    let ctx = Context::default();
    let mut browser = Browser::new();
    // A preference wide enough that no narrow dock can honour it.
    browser.set_column_widths(520.0, 150.0);
    let mut raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)),
        predicted_dt: 1.0 / 60.0,
        ..Default::default()
    };
    let mut clock = 0;
    let mut step = |browser: &mut Browser, width: f32| {
        let mut asked = 0.0;
        for _ in 0..8 {
            raw.time = Some(clock as f64 / 60.0);
            clock += 1;
            asked = frame(&ctx, &mut raw, browser, width);
        }
        asked
    };

    for width in [260.0f32, 300.0, 420.0] {
        let asked = step(&mut browser, width);
        assert!(
            asked <= width + 1.0,
            "a {width}px pane drew itself {asked}px wide"
        );
    }
    // Wide again: the stored preference has to come back, not the squeeze.
    let wide = step(&mut browser, 1000.0);
    assert!(
        wide > 700.0,
        "the squeeze stuck after the pane was widened again: {wide}px"
    );
    assert_eq!(
        browser.pending_columns, None,
        "a width the pane forced was stored as the user's choice"
    );
}

/// Draw the browser in a box of exactly `width`, and report the width it asked
/// for plus how many shapes it painted (a proxy for how many panes it drew).
fn step(ctx: &Context, raw: &mut RawInput, browser: &mut Browser, width: f32) -> (f32, usize) {
    let queue = Queue::new();
    let mut asked = 0.0;
    let mut out = ctx.run_ui(raw.clone(), |root| {
        CentralPanel::default().show(root, |ui| {
            let rect = Rect::from_min_size(ui.cursor().min, Vec2::new(width, 700.0));
            myterm::ui::fill_rect(ui, rect, egui::Layout::top_down(egui::Align::Min), |ui| {
                browser.ui(ui, None, &queue);
                asked = ui.min_rect().width();
            });
        });
    });
    out.textures_delta.clear();
    raw.events.clear();
    (asked, out.shapes.len())
}

/// A pane must settle on one layout and stay inside its own width.
///
/// Two things went wrong here that no unit test caught. The columns were
/// summed without ever being shrunk, so a narrow dock was pushed wider every
/// frame. And the two-pane decision read the name column, which the table
/// itself reports back - so a drag could flip the pane count from frame to
/// frame and each flip reset the table. This walks a grid of preferences and
/// dock widths and insists the shape count is constant once it has settled.
#[test]
fn a_settled_pane_does_not_keep_changing_its_layout() {
    let mut bad = Vec::new();
    for name in [260.0f32, 340.0, 420.0, 520.0, 600.0] {
        for width in [260.0f32, 300.0, 400.0, 560.0, 740.0, 760.0, 880.0, 1000.0] {
            let ctx = Context::default();
            let mut browser = Browser::new();
            browser.set_column_widths(name, 78.0);
            let mut raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1600.0, 900.0))),
                predicted_dt: 1.0 / 60.0,
                ..Default::default()
            };
            let mut counts = Vec::new();
            let mut asked = 0.0;
            // The font atlas and the first row layout can take a few frames to
            // settle on Windows. Judge the shape count after that warm-up; an
            // oscillation is still caught because it would continue.
            for i in 0..12 {
                raw.time = Some(i as f64 / 60.0);
                let (w, s) = step(&ctx, &mut raw, &mut browser, width);
                asked = w;
                counts.push(s);
            }
            let stable = counts[6..].windows(2).all(|w| w[0] == w[1]);
            if !stable || asked > width + 1.0 {
                bad.push((name, width, asked, counts));
            }
        }
    }
    assert!(bad.is_empty(), "unstable or overflowing: {bad:#?}");
}
