//! A double-click that both clicks belong to: two clicks of the primary button on one thing.
//!
//! [`egui::Response::double_clicked`] looks at the button and the widget of the second click only.
//! A middle click followed by a primary click counts, and so do clicks on two widgets that were
//! under the pointer one after the other.

use egui::{Event, Id, PointerButton, Pos2, Response};

/// The primary clicks in a row on the widget that [`double_clicked`] last saw one on.
#[derive(Clone, Copy)]
struct Clicks {
    widget: Id,
    count: u32,
    pos: Pos2,
    /// When the last of them ended.
    time: f64,
}

/// A press of the primary button on `widget`, held at the end of a frame, that could still become a
/// click.
#[derive(Clone, Copy)]
struct Held {
    widget: Id,
    at: Pos2,
    start: f64,
}

/// Whether the widget `r` was double-clicked in this frame, with both clicks made with the primary
/// button on it. A click with another button or on something else between the two breaks the pair,
/// and a third quick click is not a second double-click. egui's click distance and delays apply.
///
/// Give a list row an id of its own from what it stands for: the ids egui numbers by position go to
/// another row when the list changes between the clicks. Call this in every frame that draws the
/// widget: it also counts the first click.
pub fn double_clicked(r: &Response) -> bool {
    let key = Id::unique("kit-double-click");
    let widget = r.id;
    let held = r.ctx.data(|d| d.get_temp::<Held>(key)).filter(|h| h.widget == widget);
    if r.is_pointer_button_down_on() {
        let press = r.ctx.input(|i| {
            let p = &i.pointer;
            p.press_origin().zip(p.press_start_time()).filter(|_| p.primary_down() && p.could_any_button_be_click())
        });
        r.ctx.data_mut(|d| match press {
            Some((at, start)) => {
                d.insert_temp(key, Held { widget, at, start });
            }
            None => d.remove::<Held>(key),
        });
    } else if held.is_some() {
        r.ctx.data_mut(|d| d.remove::<Held>(key));
    }
    // Only the widget's own clicks: in the frame of a second click, the widgets drawn before the
    // clicked one see a click that is not theirs and must leave its pair alone.
    let last = r.ctx.data(|d| d.get_temp::<Clicks>(key)).filter(|c| c.widget == widget);
    // `clicked_by` is also true for Enter, Space and a screen reader's click, which
    // `button_clicked` leaves out.
    if !r.clicked_by(PointerButton::Primary) || !r.ctx.input(|i| i.pointer.button_clicked(PointerButton::Primary)) {
        // A later click breaks the pair, whether it ended in this frame or while the widget was not
        // drawn. egui clicks only a widget that the frame before drew, so the widget gets here
        // before its next click.
        let later_click = |c: Clicks| r.ctx.input(|i| i.pointer.time_since_last_click() < (i.time - c.time) as f32);
        if last.is_some_and(later_click) {
            r.ctx.data_mut(|d| d.remove::<Clicks>(key));
        }
        return false;
    }
    let options = r.ctx.options(|o| o.input_options);
    let (delay, dist) = (options.max_double_click_delay, options.max_click_dist);
    let (clicks, held, double) = r.ctx.input(|i| {
        let mut run = last.filter(|c| i.time - c.time < delay).map(|c| (c.count, c.pos));
        let mut double = false;
        // egui reports that a click ended in this frame, but not which release it was when a slow
        // frame holds several. Then a release counts as a click only when the last press was with the
        // primary button on the widget and the pointer stayed near it, so the end of a drag is never
        // one of the two.
        // Any other release breaks the pair. A frame with one release needs no such check: egui
        // gave the click to this widget, which includes a click just beside it.
        let only_release = i.events.iter().filter(|e| matches!(e, Event::PointerButton { pressed: false, .. })).count() == 1;
        // Where the press was, and whether its release can still be a click on the widget.
        let mut press = held.map(|h| (h.at, i.time - h.start <= options.max_click_duration));
        for e in &i.events {
            match e {
                Event::PointerMoved(pos) => {
                    if let Some((at, click)) = &mut press {
                        *click &= at.distance(*pos) <= dist;
                    }
                }
                Event::PointerButton { pos, button, pressed: true, .. } => {
                    press = Some((*pos, *button == PointerButton::Primary && r.interact_rect.contains(*pos)));
                }
                Event::PointerButton { pos, button, pressed: false, .. } => {
                    let on_target = press.take().is_some_and(|(at, click)| click && at.distance(*pos) <= dist);
                    run = if *button == PointerButton::Primary && (only_release || on_target) {
                        let count = run.filter(|(_, at)| at.distance(*pos) < dist).map_or(0, |(n, _)| n).saturating_add(1);
                        double |= count == 2;
                        Some((count, *pos))
                    } else {
                        None
                    };
                }
                _ => {}
            }
        }
        // A press after the last release: `is_pointer_button_down_on` is false in a frame with a
        // release.
        let held = press.filter(|(_, click)| *click).map(|(at, _)| Held { widget, at, start: i.time });
        (run.map(|(count, pos)| Clicks { widget, count, pos, time: i.time }), held, double)
    });
    r.ctx.data_mut(|d| {
        match clicks {
            Some(c) => {
                d.insert_temp(key, c);
            }
            None => d.remove::<Clicks>(key),
        }
        if let Some(h) = held {
            d.insert_temp(key, h);
        }
    });
    double
}

#[cfg(test)]
mod tests {
    use egui::{Modifiers, RawInput, Rect, Sense, pos2, vec2};

    use super::*;

    const A: Pos2 = pos2(50.0, 10.0);
    const PRIMARY: PointerButton = PointerButton::Primary;
    const MIDDLE: PointerButton = PointerButton::Middle;

    fn button(pos: Pos2, button: PointerButton, pressed: bool) -> Event {
        Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE }
    }

    fn click_at(pos: Pos2, b: PointerButton) -> Vec<Event> {
        vec![Event::PointerMoved(pos), button(pos, b, true), button(pos, b, false)]
    }

    fn click(b: PointerButton) -> Vec<Event> {
        click_at(A, b)
    }

    /// Draws a widget for each of `ids`, one below the other and 20 points high, at `time` with
    /// `events`; the ids of those [`double_clicked`] reports.
    fn rows<'a>(ctx: &egui::Context, time: f64, ids: &[&'a str], events: Vec<Event>) -> Vec<&'a str> {
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(200.0, 100.0));
        let raw = RawInput { events, time: Some(time), screen_rect: Some(screen), ..RawInput::default() };
        let mut seen = vec![];
        let mut out = ctx.run_ui(raw, |ui| {
            for (i, id) in ids.iter().enumerate() {
                let rect = Rect::from_min_size(pos2(0.0, 20.0 * i as f32), vec2(100.0, 20.0));
                if double_clicked(&ui.interact(rect, Id::unique(id), Sense::click())) {
                    seen.push(*id);
                }
            }
        });
        out.textures_delta.clear();
        seen
    }

    /// Draws the widget with the id `id` at `time` with `events`; what [`double_clicked`] reports.
    fn frame(ctx: &egui::Context, time: f64, id: &str, events: Vec<Event>) -> bool {
        rows(ctx, time, &[id], events) == [id]
    }

    /// Runs one frame for each time, widget id and events; what each frame reports.
    fn frames(steps: &[(f64, &str, Vec<Event>)]) -> Vec<bool> {
        let ctx = egui::Context::default();
        frame(&ctx, 0.5, "a", vec![]);
        steps.iter().map(|(time, id, events)| frame(&ctx, *time, id, events.clone())).collect()
    }

    #[test]
    fn two_primary_clicks_on_one_widget_are_a_double_click() {
        assert_eq!(frames(&[(1.0, "a", click(PRIMARY)), (1.125, "a", click(PRIMARY))]), [false, true]);
        assert_eq!(frames(&[(1.0, "a", click(PRIMARY)), (1.5, "a", click(PRIMARY))]), [false, false], "too far apart");
        let four = [1.0, 1.125, 1.25, 1.375].map(|t| (t, "a", click(PRIMARY)));
        assert_eq!(frames(&four), [false, true, false, false], "more quick clicks do not repeat the double-click");
    }

    #[test]
    fn a_first_click_with_another_button_does_not_count() {
        for first in [MIDDLE, PointerButton::Secondary, PointerButton::Extra1] {
            assert_eq!(frames(&[(1.0, "a", click(first)), (1.125, "a", click(PRIMARY))]), [false, false], "{first:?}");
        }
        assert_eq!(frames(&[(1.0, "a", click(PRIMARY)), (1.125, "a", click(MIDDLE)), (1.25, "a", click(PRIMARY))]), [false, false, false]);
    }

    #[test]
    fn two_primary_clicks_right_after_a_middle_click_are_a_double_click() {
        assert_eq!(frames(&[(1.0, "a", click(MIDDLE)), (1.125, "a", click(PRIMARY)), (1.25, "a", click(PRIMARY))]), [false, false, true]);
    }

    #[test]
    fn a_first_click_on_another_widget_does_not_count() {
        // The second widget takes the first one's place, and egui finds it there from the next frame on.
        assert_eq!(frames(&[(1.0, "a", click(PRIMARY)), (1.0625, "b", vec![]), (1.125, "b", click(PRIMARY))]), [false, false, false]);
    }

    #[test]
    fn an_intervening_click_breaks_the_pair_when_the_first_widget_is_absent() {
        // Another widget is in its place, or none is drawn. The frames without events let egui find
        // what the frame before drew.
        for other in [vec!["b"], vec![]] {
            let ctx = egui::Context::default();
            rows(&ctx, 0.5, &["a"], vec![]);
            assert_eq!(rows(&ctx, 1.0, &["a"], click(PRIMARY)), [""; 0]);
            rows(&ctx, 1.03125, &other, vec![]);
            assert_eq!(rows(&ctx, 1.0625, &other, click(MIDDLE)), [""; 0]);
            rows(&ctx, 1.09375, &["a"], vec![]);
            assert_eq!(rows(&ctx, 1.125, &["a"], click(PRIMARY)), [""; 0], "the middle click is between the two, over {other:?}");
            assert_eq!(rows(&ctx, 1.1875, &["a"], click(PRIMARY)), ["a"], "over {other:?}");
        }
    }

    #[test]
    fn a_widget_is_double_clicked_wherever_it_is_drawn_among_others() {
        let ids = ["a", "b", "c"];
        // The heights of the two clicks. Those of the last two are close together, on either side of
        // the border between two rows.
        for (heights, double) in
            [([10.0, 10.0], Some("a")), ([30.0, 30.0], Some("b")), ([50.0, 50.0], Some("c")), ([18.0, 22.0], None), ([22.0, 18.0], None)]
        {
            let ctx = egui::Context::default();
            rows(&ctx, 0.5, &ids, vec![]);
            let [first, second] = heights.map(|y| click_at(pos2(50.0, y), PRIMARY));
            assert_eq!(rows(&ctx, 1.0, &ids, first), [""; 0], "{heights:?}: one click");
            assert_eq!(rows(&ctx, 1.125, &ids, second), Vec::from_iter(double), "{heights:?}");
        }
    }

    #[test]
    fn a_middle_press_on_the_widget_does_not_stand_in_for_a_primary_one() {
        let (outside, at) = (pos2(50.0, 24.0), pos2(50.0, 19.0));
        let chord = vec![button(outside, PRIMARY, true), button(at, MIDDLE, true), button(at, PRIMARY, false)];
        assert_eq!(frames(&[(1.0, "a", [chord, vec![button(at, PRIMARY, true), button(at, PRIMARY, false)]].concat())]), [false]);
    }

    #[test]
    fn both_clicks_can_arrive_in_one_frame() {
        assert_eq!(frames(&[(1.0, "a", [click(PRIMARY), click(PRIMARY)].concat())]), [true]);
        assert_eq!(frames(&[(1.0, "a", [click(MIDDLE), click(PRIMARY)].concat())]), [false]);
    }

    #[test]
    fn a_first_click_that_began_in_the_frame_before_counts() {
        let press = vec![Event::PointerMoved(A), button(A, PRIMARY, true)];
        let release_and_click = [vec![button(A, PRIMARY, false)], click(PRIMARY)].concat();
        assert_eq!(frames(&[(1.0, "a", press.clone()), (1.125, "a", release_and_click.clone())]), [false, true]);
        assert_eq!(frames(&[(1.0, "a", press), (2.0, "a", release_and_click)]), [false, false], "held too long for a click");
    }

    #[test]
    fn a_second_press_in_the_frame_of_the_first_release_counts() {
        let press = vec![Event::PointerMoved(A), button(A, PRIMARY, true)];
        let release_and_press = vec![button(A, PRIMARY, false), button(A, PRIMARY, true)];
        let release_and_click = [vec![button(A, PRIMARY, false)], click(PRIMARY)].concat();
        assert_eq!(frames(&[(1.0, "a", press), (1.0625, "a", release_and_press), (1.125, "a", release_and_click)]), [false, false, true]);
    }

    #[test]
    fn a_click_that_began_beside_the_widget_does_not_count() {
        let (outside, inside) = (pos2(50.0, 22.0), pos2(50.0, 18.0));
        let first = vec![Event::PointerMoved(outside), button(outside, PRIMARY, true), button(inside, PRIMARY, false)];
        let second = vec![button(inside, PRIMARY, true), button(inside, PRIMARY, false)];
        assert_eq!(frames(&[(1.0, "a", [first, second].concat())]), [false]);
    }

    #[test]
    fn a_drag_that_ends_in_the_frame_of_a_click_does_not_count() {
        let press = vec![Event::PointerMoved(pos2(5.0, 60.0)), button(pos2(5.0, 60.0), PRIMARY, true)];
        let release_and_click = [vec![Event::PointerMoved(A), button(A, PRIMARY, false)], click(PRIMARY)].concat();
        assert_eq!(frames(&[(1.0, "a", press.clone()), (1.125, "a", release_and_click.clone())]), [false, false]);
        assert_eq!(frames(&[(1.0, "a", [press, release_and_click].concat())]), [false], "the whole drag is in the frame too");
    }
}
