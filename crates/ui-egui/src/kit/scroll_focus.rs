//! Scrolls a list to the widget in it that took the keyboard focus.
//!
//! egui moves the focus to widgets that are scrolled out of view and leaves the scroll position as
//! it is.

use egui::style::ScrollAnimation;
use egui::{Align, Id, Response, Ui, Vec2, vec2};

/// Scrolls the scroll area that `ui` is the content of, just far enough to show the widget in it
/// that took the keyboard focus, or the start of a widget that is taller than the scroll area. It
/// scrolls once per focus move, so a list scrolled away from its focused widget stays where it is,
/// and it does not scroll for a widget that took the focus from a click.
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
    // A widget that is pressed or clicked stays under the pointer. `interact_pointer_pos` is set
    // only for the widget that the press started on.
    let clicked = |r: &Response| r.interact_pointer_pos().is_some();
    let target = widget.filter(|r| r.layer_id == ui.layer_id() && is_inside(ui, r.id) && !clicked(r));
    if target.is_some() && ctx.input(|i| i.smooth_scroll_delta() != Vec2::ZERO) {
        // A scroll area that moves with the wheel drops the scroll asked for in the same frame, so
        // the list waits until the wheel step ends. It forgets the focus it last saw, because the
        // focus can go back to that widget in the meantime.
        ctx.data_mut(|d| d.remove::<Option<Id>>(key));
        ctx.request_repaint();
        return;
    }
    // An arrow key moves the focus after the frame is drawn, which `Response::gained_focus` does
    // not report, so the list compares the focus with what it last saw.
    ctx.data_mut(|d| {
        d.insert_temp(key, focused);
    });
    if let Some(r) = target {
        let spacing = ui.spacing().item_spacing.y;
        let (rect, align) = if r.rect.height() + spacing > ui.clip_rect().height() {
            // The list has no room for the widget and the spacing egui leaves around it. Without
            // the spacing, the start of the widget is at the top of the list.
            (r.rect.translate(vec2(0.0, spacing)), Some(Align::TOP))
        } else {
            (r.rect, None)
        };
        // An animation could still run when the focus moves again, and carry the next widget away.
        ui.scroll_to_rect_animation(rect, align, ScrollAnimation::none());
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
    use egui::{Event, Key, Modifiers, Pos2, RawInput, Rect, pos2};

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
        frame_with_row(ctx, events, 0, 0.0)
    }

    /// Draws what [`frame`] draws, with row `tall` at least `height` points high.
    fn frame_with_row(ctx: &egui::Context, events: Vec<Event>, tall: usize, height: f32) -> Shown {
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(200.0, 100.0));
        let raw = RawInput { events, screen_rect: Some(screen), ..RawInput::default() };
        let mut shown = Shown { view: Rect::NOTHING, buttons: Vec::new() };
        let mut out = ctx.run_ui(raw, |ui| {
            shown.buttons = vec![ui.button("Add")];
            let area = egui::ScrollArea::vertical().animated(false).auto_shrink([false, false]);
            shown.view = area
                .show(ui, |ui| {
                    // Each row is in a `Ui` of its own, as the rows of the docks are.
                    shown.buttons.extend((0..ROWS).map(|i| {
                        let least = vec2(0.0, if i == tall { height } else { 0.0 });
                        ui.horizontal(|ui| ui.add(egui::Button::new(format!("Row {i}")).min_size(least))).inner
                    }));
                    scroll_to_focused(ui);
                })
                .inner_rect;
        });
        out.textures_delta.clear();
        shown
    }

    /// A wheel step that takes the list to its end over several frames.
    fn wheel_down() -> Event {
        Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -500.0),
            phase: egui::TouchPhase::Move,
            modifiers: Modifiers::NONE,
            source: egui::MouseWheelSource::Wheel,
        }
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
        frame(&ctx, vec![Event::PointerMoved(pos2(20.0, 60.0)), wheel_down()]);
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
    fn tab_during_a_wheel_step_scrolls_to_the_row_when_the_step_ends() {
        let ctx = egui::Context::default();
        frame(&ctx, vec![]);
        press(&ctx, Key::Tab, Modifiers::NONE);
        frame(&ctx, vec![Event::PointerMoved(pos2(20.0, 60.0)), wheel_down()]);
        frame(&ctx, vec![Event::Key { key: Key::Tab, physical_key: Some(Key::Tab), pressed: true, repeat: false, modifiers: Modifiers::NONE }]);
        assert!(ctx.input(egui::InputState::is_scrolling), "the wheel step is not over");
        let mut shown = frame(&ctx, vec![]);
        for _ in 0..60 {
            shown = frame(&ctx, vec![]);
        }
        assert_eq!(shown.focused(), Some(1));
        assert!(shown.shows(1), "the focused row is in view after the wheel step");
    }

    #[test]
    fn a_row_that_loses_the_focus_and_takes_it_back_during_a_wheel_step_is_scrolled_to() {
        let ctx = egui::Context::default();
        frame(&ctx, vec![]);
        press(&ctx, Key::Tab, Modifiers::NONE);
        assert_eq!(press(&ctx, Key::Tab, Modifiers::NONE).focused(), Some(1));
        frame(&ctx, vec![Event::PointerMoved(pos2(20.0, 60.0)), wheel_down()]);
        let tab = |modifiers| Event::Key { key: Key::Tab, physical_key: Some(Key::Tab), pressed: true, repeat: false, modifiers };
        frame(&ctx, vec![tab(Modifiers::NONE)]);
        assert_eq!(frame(&ctx, vec![]).focused(), Some(2));
        frame(&ctx, vec![tab(Modifiers::SHIFT)]);
        let mut shown = frame(&ctx, vec![]);
        assert_eq!(shown.focused(), Some(1));
        assert!(ctx.input(egui::InputState::is_scrolling), "the wheel step is not over");
        for _ in 0..60 {
            shown = frame(&ctx, vec![]);
        }
        assert!(shown.shows(1), "the row that has the focus again is in view after the wheel step");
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

    #[test]
    fn a_row_that_takes_the_focus_from_a_click_stays_under_the_pointer() {
        let ctx = egui::Context::default();
        let first = frame(&ctx, vec![]);
        let end = first.view.bottom();
        let cut = first.buttons.iter().position(|r| r.interact_rect.is_positive() && r.rect.bottom() > end);
        let cut = cut.expect("a row is cut off at the bottom of the list");
        let pos = first.buttons[cut].interact_rect.center();
        let button = |pressed| Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        frame(&ctx, vec![button(true)]);
        // The row takes the focus in the frame of the release, which reports the click.
        ctx.memory_mut(|m| m.request_focus(first.buttons[cut].id));
        assert!(frame(&ctx, vec![button(false)]).buttons[cut].clicked());
        frame(&ctx, vec![]);
        let shown = frame(&ctx, vec![]);
        assert_eq!(shown.focused(), Some(cut));
        assert_eq!(shown.buttons[cut].rect, first.buttons[cut].rect, "the clicked row did not move");
    }

    #[test]
    fn tab_scrolls_to_a_row_under_a_pointer_that_was_pressed_elsewhere() {
        let ctx = egui::Context::default();
        let first = frame(&ctx, vec![]);
        let end = first.view.bottom();
        let cut = first.buttons.iter().position(|r| r.interact_rect.is_positive() && r.rect.bottom() > end);
        let cut = cut.expect("a row is cut off at the bottom of the list");
        let pos = first.buttons[0].rect.center();
        frame(&ctx, vec![Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }]);
        frame(&ctx, vec![Event::PointerMoved(first.buttons[cut].interact_rect.center())]);
        let mut shown = frame(&ctx, vec![]);
        assert_eq!(shown.buttons[cut].rect, first.buttons[cut].rect, "the held pointer did not scroll the list");
        for _ in 0..=cut {
            shown = press(&ctx, Key::Tab, Modifiers::NONE);
        }
        assert_eq!(shown.focused(), Some(cut));
        assert!(shown.shows(cut), "the row under the held pointer is in view");
    }

    #[test]
    fn a_row_taller_than_the_list_shows_its_start_from_either_direction() {
        const TALL: usize = 5;
        // The list is 77 points high.
        for height in [60.0, 72.0, 75.0, 77.0, 80.0, 300.0] {
            for (from, modifiers) in [(TALL, Modifiers::NONE), (TALL + 2, Modifiers::SHIFT)] {
                let ctx = egui::Context::default();
                let draw = |events| frame_with_row(&ctx, events, TALL, height);
                draw(vec![]);
                let before = draw(vec![]).buttons[from].id;
                ctx.memory_mut(|m| m.request_focus(before));
                for _ in 0..3 {
                    draw(vec![]);
                }
                draw(vec![Event::Key { key: Key::Tab, physical_key: Some(Key::Tab), pressed: true, repeat: false, modifiers }]);
                draw(vec![]);
                let shown = draw(vec![]);
                assert_eq!(shown.focused(), Some(TALL + 1));
                let (row, view) = (shown.buttons[TALL + 1].rect, shown.view);
                assert!(row.top() >= view.top(), "the start of the row of {height} points is in view: {row:?} in {view:?}");
                let covered = row.bottom().min(view.bottom()) - row.top();
                assert!(covered >= row.height().min(view.height()), "as much of the row as fits is in view: {row:?} in {view:?}");
            }
        }
    }
}
