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
