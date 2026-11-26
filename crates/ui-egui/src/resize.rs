//! The dividers of the dock strip: a focusable handle with pointer, arrow-key and accessibility
//! resizing that reports a movement for the caller to apply.

use std::ops::RangeInclusive;

use egui::{Color32, EventFilter, Id, Key, Modifiers, Rect, Response, Sense, Ui, Vec2, accesskit};

/// The direction a handle moves in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitAxis {
    /// Side by side panes; the handle is a vertical line that moves left and right.
    Horizontal,
    /// Stacked panes; the handle is a horizontal line that moves up and down.
    Vertical,
}

/// Colors for a resize handle. The ordinary, unfocused handle does not paint a fill.
#[derive(Clone, Copy, Debug)]
pub struct ResizeHandleStyle {
    pub hovered: Color32,
    pub dragged: Color32,
    pub focused: Color32,
}

/// What the handle did this frame; the caller applies `delta` with its own minimum sizes.
pub struct ResizeResponse {
    /// Includes the ordinary egui drag-start/stop and focus lifecycle.
    pub response: Response,
    /// Requested movement this frame in logical points along the split axis.
    pub delta: f32,
}

/// A focusable divider with pointer, arrow-key and accessibility resizing.
///
/// The handle never stores or changes a pane size. Ids and labels are separate, so translated
/// labels do not change identity. A pointer drag holds the focus only for the gesture (see
/// [`drag_focus`]). Only arrows along the split axis are consumed, while the handle has focus,
/// and Tab moves the focus on as usual.
pub struct ResizeHandle<'a> {
    id: Id,
    axis: SplitAxis,
    rect: Rect,
    label: &'a str,
    style: ResizeHandleStyle,
    hit_margin: f32,
    step: f32,
    value: Option<(f32, RangeInclusive<f32>)>,
    reversed: bool,
}

impl<'a> ResizeHandle<'a> {
    pub fn new(id: Id, axis: SplitAxis, rect: Rect, label: &'a str, style: ResizeHandleStyle) -> Self {
        Self { id, axis, rect, label, style, hit_margin: 3.0, step: 8.0, value: None, reversed: false }
    }

    /// Expand the hit rectangle along the movement axis, in logical points. Default: 3.
    pub fn hit_margin(mut self, margin: f32) -> Self {
        self.hit_margin = margin;
        self
    }

    /// Expose the current size and bounds to accessibility, and support its SetValue action.
    /// The caller updates this value when it accepts a delta.
    pub fn value(mut self, value: f32, range: RangeInclusive<f32>) -> Self {
        self.value = Some((value, range));
        self
    }

    /// The value grows against the axis, as for a strip docked at the bottom that grows as its
    /// top edge moves up. Accessibility actions then work on the value; the pointer and arrow keys
    /// stay physical, and `delta` stays along the axis.
    pub fn reversed(mut self, reversed: bool) -> Self {
        self.reversed = reversed;
        self
    }

    /// Show the handle and return the movement for the caller to apply.
    ///
    /// Invalid geometry or values make the handle inert. The accessibility role is `Splitter`,
    /// oriented across the movement axis, with Increment and Decrement actions, and SetValue with
    /// a numeric value when [`value`](Self::value) is set.
    pub fn show(self, ui: &mut Ui) -> ResizeResponse {
        let hit = self.rect.expand2(match self.axis {
            SplitAxis::Horizontal => Vec2::new(self.hit_margin, 0.0),
            SplitAxis::Vertical => Vec2::new(0.0, self.hit_margin),
        });
        let valid = valid_rect(self.rect)
            && self.rect.width() > 0.0
            && self.rect.height() > 0.0
            && valid_rect(hit)
            && self.hit_margin.is_finite()
            && (0.0..=4096.0).contains(&self.hit_margin)
            && self.step.is_finite()
            && self.step > 0.0
            && self.value.as_ref().is_none_or(|(value, range)| {
                value.is_finite() && range.start().is_finite() && range.end().is_finite() && range.start() <= range.end()
            });
        let inert = Rect::from_min_size(ui.min_rect().min, Vec2::ZERO);
        let mut response = ui.interact(if valid { hit } else { inert }, self.id, if valid { Sense::drag() } else { Sense::hover() });
        let enabled = valid && response.enabled();
        let mut delta = 0.0;
        if enabled {
            drag_focus(ui, &response);
            if response.dragged() {
                let drag = response.drag_delta();
                delta = match self.axis {
                    SplitAxis::Horizontal => drag.x,
                    SplitAxis::Vertical => drag.y,
                };
            }
            if response.has_focus() {
                ui.memory_mut(|memory| {
                    memory.set_focus_lock_filter(
                        response.id,
                        EventFilter {
                            horizontal_arrows: self.axis == SplitAxis::Horizontal,
                            vertical_arrows: self.axis == SplitAxis::Vertical,
                            ..Default::default()
                        },
                    );
                });
                let (back, forward) = match self.axis {
                    SplitAxis::Horizontal => (Key::ArrowLeft, Key::ArrowRight),
                    SplitAxis::Vertical => (Key::ArrowUp, Key::ArrowDown),
                };
                ui.input_mut(|input| {
                    if input.consume_key(Modifiers::NONE, back) {
                        delta -= self.step;
                    }
                    if input.consume_key(Modifiers::NONE, forward) {
                        delta += self.step;
                    }
                });
            }
            let mut change = 0.0;
            ui.input_mut(|input| {
                input.consume_accesskit_action_requests(response.id, |request| match request.action {
                    accesskit::Action::Increment => {
                        change += self.step;
                        true
                    }
                    accesskit::Action::Decrement => {
                        change -= self.step;
                        true
                    }
                    accesskit::Action::SetValue => {
                        if let (Some((value, range)), Some(accesskit::ActionData::NumericValue(new_value))) = (&self.value, &request.data)
                            && new_value.is_finite()
                        {
                            change = (new_value.clamp(f64::from(*range.start()), f64::from(*range.end())) - f64::from(*value)) as f32;
                            delta = 0.0;
                        }
                        true
                    }
                    _ => false,
                });
            });
            delta += if self.reversed { -change } else { change };
        }
        if !delta.is_finite() {
            delta = 0.0;
        }
        if delta != 0.0 {
            response.mark_changed();
        }
        response.widget_info(|| {
            if let Some((value, _)) = &self.value
                && valid
            {
                egui::WidgetInfo::slider(enabled, f64::from(*value), self.label)
            } else {
                egui::WidgetInfo::labeled(egui::Role::Unknown, enabled, self.label)
            }
        });
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(accesskit::Role::Splitter);
            // The orientation describes the divider itself, across its movement axis.
            node.set_orientation(match self.axis {
                SplitAxis::Horizontal => accesskit::Orientation::Vertical,
                SplitAxis::Vertical => accesskit::Orientation::Horizontal,
            });
            if enabled {
                node.add_action(accesskit::Action::Increment);
                node.add_action(accesskit::Action::Decrement);
                if let Some((value, range)) = &self.value {
                    node.set_numeric_value(f64::from(*value));
                    node.set_min_numeric_value(f64::from(*range.start()));
                    node.set_max_numeric_value(f64::from(*range.end()));
                    node.set_numeric_value_step(f64::from(self.step));
                    node.add_action(accesskit::Action::SetValue);
                }
            }
        });
        if enabled {
            let fill = if response.dragged() {
                Some(self.style.dragged)
            } else if response.has_focus() {
                Some(self.style.focused)
            } else if response.hovered() {
                Some(self.style.hovered)
            } else {
                None
            };
            if let Some(fill) = fill {
                ui.painter().rect_filled(self.rect, 0.0, fill);
            }
            if response.hovered() || response.dragged() {
                ui.ctx().set_cursor_icon(match self.axis {
                    SplitAxis::Horizontal => egui::CursorIcon::ResizeHorizontal,
                    SplitAxis::Vertical => egui::CursorIcon::ResizeVertical,
                });
            }
        }
        ResizeResponse { response, delta }
    }
}

/// A pointer drag focuses its handle for the gesture only and gives the focus up on release, so
/// the app's shortcuts and arrow keys work again. A handle focused from the keyboard before the
/// drag keeps its focus.
fn drag_focus(ui: &Ui, response: &Response) {
    let key = response.id.with("pointer-focus");
    if response.drag_started() {
        if !response.has_focus() {
            ui.ctx().data_mut(|d| d.insert_temp(key, ()));
        }
        response.request_focus();
    }
    if response.drag_stopped() && ui.ctx().data_mut(|d| d.remove_temp::<()>(key)).is_some() {
        response.surrender_focus();
    }
}

/// Whether every corner and side of `rect` is a finite number.
fn valid_rect(rect: Rect) -> bool {
    rect.min.is_finite() && rect.max.is_finite() && rect.width().is_finite() && rect.height().is_finite()
}

#[cfg(test)]
mod tests {
    use super::*;

    const STYLE: ResizeHandleStyle = ResizeHandleStyle { hovered: Color32::RED, dragged: Color32::GREEN, focused: Color32::BLUE };

    fn press(key: Key) -> Vec<egui::Event> {
        let event = |pressed| egui::Event::Key { key, physical_key: Some(key), pressed, repeat: false, modifiers: Modifiers::NONE };
        vec![event(true), event(false)]
    }

    /// One frame of a side-by-side divider at x 100 that holds the keyboard focus, with `events`;
    /// returns the movement it reported.
    fn moved(ctx: &egui::Context, events: Vec<egui::Event>) -> f32 {
        let id = Id::unique("divider");
        ctx.memory_mut(|memory| memory.request_focus(id));
        let raw = egui::RawInput { events, screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 300.0))), ..Default::default() };
        let mut delta = 0.0;
        let mut out = ctx.run_ui(raw, |ui| {
            let rect = Rect::from_min_max(egui::pos2(100.0, 0.0), egui::pos2(102.0, 300.0));
            delta = ResizeHandle::new(id, SplitAxis::Horizontal, rect, "Divider", STYLE).value(100.0, 50.0..=200.0).show(ui).delta;
        });
        out.textures_delta.clear();
        delta
    }

    #[test]
    fn a_focused_divider_moves_a_step_for_each_arrow_along_its_axis() {
        let ctx = crate::testing::context();
        for _ in 0..2 {
            assert_eq!(moved(&ctx, vec![]), 0.0);
        }
        assert_eq!(moved(&ctx, press(Key::ArrowRight)), 8.0);
        assert_eq!(moved(&ctx, press(Key::ArrowLeft)), -8.0);
        assert_eq!(moved(&ctx, press(Key::ArrowDown)), 0.0, "an arrow across the axis does not move it");
    }
}
