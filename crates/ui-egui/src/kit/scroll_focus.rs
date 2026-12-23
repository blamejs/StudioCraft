//! Scrolls a list to the widget in it that took the keyboard focus.
//!
//! egui moves the focus to widgets that are scrolled out of view and leaves the scroll position as
//! it is.

use egui::style::ScrollAnimation;
use egui::{Id, Response, Ui};

/// Scrolls the scroll area that `ui` is the content of, just far enough to show the widget in it
/// that took the keyboard focus. It scrolls once per focus move, so a list scrolled away from its
/// focused widget stays where it is, and it does not scroll for a widget that took the focus from
/// a click.
///
/// Call it in every frame, after the widgets of the scroll area. Scroll areas shown in the same
/// frame must have parents with scope ids of their own.
pub fn scroll_to_focused(ui: &Ui) {
    let ctx = ui.ctx();
    let key = ui.scope_id().with("kit-scroll-focus");
    let focused = ctx.memory(|m| m.focused());
    if focused == ctx.data(|d| d.get_temp::<Option<Id>>(key)).flatten() {
        return;
    }
    let widget = focused.and_then(|id| ctx.read_response(id));
    if focused.is_some() && widget.is_none() {
        // The widget that asked for the focus is drawn for the first time in the next frame.
        return;
    }
    // An arrow key moves the focus after the frame is drawn, which `Response::gained_focus` does
    // not report, so the list compares the focus with what it last saw.
    ctx.data_mut(|d| {
        d.insert_temp(key, focused);
    });
    // A widget that is clicked stays under the pointer.
    let clicked = |r: &Response| {
        ctx.input(|i| {
            let p = &i.pointer;
            (p.any_down() || p.any_released()) && p.interact_pos().is_some_and(|at| r.interact_rect.contains(at))
        })
    };
    if let Some(r) = widget.filter(|r| r.layer_id == ui.layer_id() && is_inside(ui, r.id) && !clicked(r)) {
        // An animation could still run when the focus moves again, and carry the next widget away.
        ui.scroll_to_rect_animation(r.rect, None, ScrollAnimation::none());
    }
}

/// Whether the widget `id` is in `ui` or in a [`Ui`] inside it.
fn is_inside(ui: &Ui, mut id: Id) -> bool {
    // Bounded, because two widgets with the same id could make a cycle.
    for _ in 0..100 {
        let Some(r) = ui.ctx().read_response(id) else { return false };
        let parent = r.parent_id();
        if parent == ui.unique_id() {
            return true;
        }
        if parent == id {
            return false;
        }
        id = parent;
    }
    false
}

#[cfg(test)]
mod tests {
    use egui::{Event, Key, Modifiers, Pos2, RawInput, Rect, pos2, vec2};

    use super::*;

    const ROWS: usize = 10;

    /// What a frame drew: the view of the list, and the button over the list followed by the rows.
    struct Shown {
        view: Rect,
        buttons: Vec<egui::Response>,
    }

    impl Shown {
        fn focused(&self) -> Option<usize> {
            self.buttons.iter().position(egui::Response::has_focus)
        }

        fn shows(&self, button: usize) -> bool {
            self.view.contains_rect(self.buttons[button].rect)
        }
    }

    /// Draws a button over a list of [`ROWS`] rows that has room for a few of them.
    fn frame(ctx: &egui::Context, events: Vec<Event>) -> Shown {
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(200.0, 100.0));
        let raw = RawInput { events, screen_rect: Some(screen), ..RawInput::default() };
        let mut shown = Shown { view: Rect::NOTHING, buttons: Vec::new() };
        let mut out = ctx.run_ui(raw, |ui| {
            shown.buttons = vec![ui.button("Add")];
            let area = egui::ScrollArea::vertical().animated(false).auto_shrink([false, false]);
            shown.view = area
                .show(ui, |ui| {
                    // Each row is in a `Ui` of its own, as the rows of the docks are.
                    shown.buttons.extend((0..ROWS).map(|i| ui.horizontal(|ui| ui.button(format!("Row {i}"))).inner));
                    scroll_to_focused(ui);
                })
                .inner_rect;
        });
        out.textures_delta.clear();
        shown
    }

    /// Presses `key` and draws until the list has scrolled.
    fn press(ctx: &egui::Context, key: Key, modifiers: Modifiers) -> Shown {
        frame(ctx, vec![Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers }]);
        frame(ctx, vec![]);
        frame(ctx, vec![])
    }

    #[test]
    fn tab_and_shift_tab_scroll_the_list_to_the_focused_row() {
        let ctx = egui::Context::default();
        assert!(!frame(&ctx, vec![]).shows(ROWS), "the list is too short for its last row");
        for button in 0..=ROWS {
            let shown = press(&ctx, Key::Tab, Modifiers::NONE);
            assert_eq!(shown.focused(), Some(button));
            assert!(button == 0 || shown.shows(button), "row {button} is in view");
        }
        for button in (1..ROWS).rev() {
            let shown = press(&ctx, Key::Tab, Modifiers::SHIFT);
            assert_eq!(shown.focused(), Some(button));
            assert!(shown.shows(button), "row {button} is in view");
        }
    }

    #[test]
    fn the_down_arrow_scrolls_the_list_to_the_focused_row() {
        let ctx = egui::Context::default();
        frame(&ctx, vec![]);
        for button in 0..=ROWS {
            let key = if button == 0 { Key::Tab } else { Key::ArrowDown };
            let shown = press(&ctx, key, Modifiers::NONE);
            assert_eq!(shown.focused(), Some(button));
            assert!(button == 0 || shown.shows(button), "row {button} is in view");
        }
    }

    #[test]
    fn a_list_scrolled_by_hand_stays_until_the_focus_moves() {
        let ctx = egui::Context::default();
        frame(&ctx, vec![]);
        press(&ctx, Key::Tab, Modifiers::NONE);
        assert!(press(&ctx, Key::Tab, Modifiers::NONE).shows(1));
        let wheel = Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -500.0),
            phase: egui::TouchPhase::Move,
            modifiers: Modifiers::NONE,
            source: egui::MouseWheelSource::Wheel,
        };
        frame(&ctx, vec![Event::PointerMoved(pos2(20.0, 60.0)), wheel]);
        let mut shown = frame(&ctx, vec![]);
        // egui spreads a wheel step over several frames.
        for _ in 0..60 {
            shown = frame(&ctx, vec![]);
        }
        assert_eq!(shown.focused(), Some(1));
        assert!(shown.shows(ROWS) && !shown.shows(1), "the wheel scrolled the focused row out of view");
        let shown = press(&ctx, Key::Tab, Modifiers::NONE);
        assert_eq!(shown.focused(), Some(2));
        assert!(shown.shows(2), "the next focus move scrolls to the row");
    }

    #[test]
    fn a_focused_button_outside_the_list_does_not_scroll_it() {
        let ctx = egui::Context::default();
        let last = frame(&ctx, vec![]).buttons[ROWS].id;
        ctx.memory_mut(|m| m.request_focus(last));
        frame(&ctx, vec![]);
        assert!(frame(&ctx, vec![]).shows(ROWS));
        let shown = press(&ctx, Key::Tab, Modifiers::NONE);
        assert_eq!(shown.focused(), Some(0));
        assert!(shown.shows(ROWS), "the list stays scrolled to its end");
    }

    #[test]
    fn a_row_that_takes_the_focus_from_a_press_stays_under_the_pointer() {
        let ctx = egui::Context::default();
        let first = frame(&ctx, vec![]);
        let end = first.view.bottom();
        let cut = first.buttons.iter().position(|r| r.interact_rect.is_positive() && r.rect.bottom() > end);
        let cut = cut.expect("a row is cut off at the bottom of the list");
        let pos = first.buttons[cut].interact_rect.center();
        frame(&ctx, vec![Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }]);
        ctx.memory_mut(|m| m.request_focus(first.buttons[cut].id));
        frame(&ctx, vec![]);
        let shown = frame(&ctx, vec![]);
        assert_eq!(shown.focused(), Some(cut));
        assert_eq!(shown.buttons[cut].rect, first.buttons[cut].rect, "the pressed row did not move");
        // The keyboard moves the focus while the button is still down.
        let shown = press(&ctx, Key::Tab, Modifiers::NONE);
        assert_eq!(shown.focused(), Some(cut + 1));
        assert!(shown.shows(cut + 1), "the row after the pressed one is in view");
    }
}
