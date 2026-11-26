//! The interface's flow direction as egui layouts: rows that start at the reading start, trailing
//! groups at the reading end, and popups aligned to the start edge. The direction comes from the
//! craft UI runtime's environment, which the window sets from the interface language each frame.

use craft_ui::runtime::env::{Direction, Env};
use egui::{Align, Layout, Rect, RectAlign, Ui};

/// Whether the interface at `ui` reads right to left.
pub fn is_rtl(ui: &Ui) -> bool {
    Env::of(ui).view().direction() == Direction::Rtl
}

/// Whether the window's interface reads right to left.
pub fn is_rtl_root(ctx: &egui::Context) -> bool {
    Env::of_root(ctx).view().direction() == Direction::Rtl
}

/// A row that starts at the reading start, items centered in its height.
pub fn row(ui: &Ui) -> Layout {
    if is_rtl(ui) { Layout::right_to_left(Align::Center) } else { Layout::left_to_right(Align::Center) }
}

/// A row that starts at the reading end: the trailing group of a row.
pub fn trailing(ui: &Ui) -> Layout {
    if is_rtl(ui) { Layout::left_to_right(Align::Center) } else { Layout::right_to_left(Align::Center) }
}

/// A column whose items line up at the reading start.
pub fn column(ui: &Ui) -> Layout {
    Layout::top_down(if is_rtl(ui) { Align::Max } else { Align::Min })
}

/// Runs `add` in a [`row`].
pub fn horizontal<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let layout = row(ui);
    ui.with_layout(layout, add).inner
}

/// The x of `rect`'s reading-start edge.
pub fn start_x(ui: &Ui, rect: Rect) -> f32 {
    if is_rtl(ui) { rect.right() } else { rect.left() }
}

/// The x of `rect`'s reading-end edge.
pub fn end_x(ui: &Ui, rect: Rect) -> f32 {
    if is_rtl(ui) { rect.left() } else { rect.right() }
}

/// A popup below its button, lined up with the button's reading-start edge.
pub fn below(ui: &Ui) -> RectAlign {
    if is_rtl(ui) { RectAlign::BOTTOM_END } else { RectAlign::BOTTOM_START }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Pos2, RawInput, Vec2, pos2};

    /// Runs `check` inside one frame of a window on `ctx`.
    fn in_ui(ctx: &egui::Context, check: impl FnOnce(&mut Ui)) {
        let raw = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))), ..RawInput::default() };
        let mut check = Some(check);
        let mut out = ctx.run_ui(raw, |ui| {
            if let Some(check) = check.take() {
                check(ui);
            }
        });
        out.textures_delta.clear();
    }

    #[test]
    fn the_helpers_follow_a_left_to_right_interface() {
        in_ui(&crate::testing::context(), |ui| {
            assert!(!is_rtl(ui));
            assert!(!is_rtl_root(ui.ctx()));
            assert_eq!(row(ui), Layout::left_to_right(Align::Center));
            assert_eq!(trailing(ui), Layout::right_to_left(Align::Center));
            assert_eq!(column(ui), Layout::top_down(Align::Min));
            let rect = Rect::from_min_max(pos2(10.0, 0.0), pos2(30.0, 5.0));
            assert_eq!((start_x(ui, rect), end_x(ui, rect)), (10.0, 30.0));
            assert_eq!(below(ui), RectAlign::BOTTOM_START);
            let first = horizontal(ui, |ui| ui.label("a").rect.min.x);
            let second = horizontal(ui, |ui| ui.label("b").rect.min.x);
            assert_eq!(first, second, "a row starts at the left edge");
        });
    }

    #[test]
    fn the_helpers_follow_a_right_to_left_interface() {
        in_ui(&crate::testing::rtl_context(), |ui| {
            assert!(is_rtl(ui));
            assert!(is_rtl_root(ui.ctx()));
            assert_eq!(row(ui), Layout::right_to_left(Align::Center));
            assert_eq!(trailing(ui), Layout::left_to_right(Align::Center));
            assert_eq!(column(ui), Layout::top_down(Align::Max));
            let rect = Rect::from_min_max(pos2(10.0, 0.0), pos2(30.0, 5.0));
            assert_eq!((start_x(ui, rect), end_x(ui, rect)), (30.0, 10.0));
            assert_eq!(below(ui), RectAlign::BOTTOM_END);
            let edge = ui.max_rect().right();
            let label = horizontal(ui, |ui| ui.label("a").rect.max.x);
            assert!((label - edge).abs() < 1.0, "a row starts at the right edge: {label} against {edge}");
        });
    }
}
