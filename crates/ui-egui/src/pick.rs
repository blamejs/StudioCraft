//! A choice among fixed options on the framework's select: the dropdowns of the settings, the
//! properties, the stream destinations and the output bar.

use craft_ui::contract::{Bind, Entry, Props as _, Show as _, Sizing};
use craft_ui::pickers::Select;
use egui::Ui;

/// One option: its value, its shown label and whether it can be picked.
pub struct Choice<T> {
    pub value: T,
    pub label: String,
    pub enabled: bool,
    /// What the closed select shows while the option is the current one, in place of its label.
    pub closed: Option<String>,
}

impl<T> Choice<T> {
    pub fn new(value: T, label: impl Into<String>) -> Choice<T> {
        Choice { value, label: label.into(), enabled: true, closed: None }
    }

    /// The option is shown but cannot be picked.
    pub fn enabled(mut self, enabled: bool) -> Choice<T> {
        self.enabled = enabled;
        self
    }

    /// The closed select shows `text` while the option is the current one.
    pub fn closed(mut self, text: impl Into<String>) -> Choice<T> {
        self.closed = Some(text.into());
        self
    }
}

/// What [`select`] returns.
pub struct Picked<T> {
    /// The value picked this frame when it differs from the current one.
    pub value: Option<T>,
    pub response: egui::Response,
}

/// A select named `name` (its accessible name) with the id salt `id`, showing `current` among
/// `choices`, `width` wide when given.
pub fn select<T>(ui: &mut Ui, id: impl egui::AsIdSalt, name: &str, current: &T, choices: Vec<Choice<T>>, width: Option<f32>) -> Picked<T>
where
    T: Clone + PartialEq + Send + Sync + 'static,
{
    select_tip(ui, id, name, current, choices, width, None)
}

/// [`select`] with a tooltip on the closed select.
pub fn select_tip<T>(
    ui: &mut Ui,
    id: impl egui::AsIdSalt,
    name: &str,
    current: &T,
    choices: Vec<Choice<T>>,
    width: Option<f32>,
    tip: Option<String>,
) -> Picked<T>
where
    T: Clone + PartialEq + Send + Sync + 'static,
{
    let entries: Vec<Entry<T>> = choices
        .into_iter()
        .map(|c| {
            let entry = Entry::new(c.value, c.label).enabled(c.enabled);
            match c.closed {
                Some(text) => entry.closed_label(text),
                None => entry,
            }
        })
        .collect();
    let name = name.to_owned();
    let show = |ui: &mut Ui| {
        let select = Select::new(name, Bind::given(current.clone()), &entries).id_salt(id);
        let select = match &tip {
            Some(text) => select.tooltip(text.clone()),
            None => select,
        };
        let select = if width.is_some() { select.sizing(Sizing::FillWidth) } else { select };
        select.show(ui)
    };
    let shown = match width {
        Some(w) => {
            let height = ui.spacing().interact_size.y;
            ui.allocate_ui_with_layout(egui::vec2(w, height), egui::Layout::left_to_right(egui::Align::Center), show).inner
        }
        None => show(ui),
    };
    let value = shown.value().cloned().filter(|v| v != current);
    Picked { value, response: shown.response }
}

/// [`select`] that writes the picked value into `value`; whether it changed.
pub fn select_into<T>(ui: &mut Ui, id: impl egui::AsIdSalt, name: &str, value: &mut T, choices: Vec<Choice<T>>, width: Option<f32>) -> bool
where
    T: Clone + PartialEq + Send + Sync + 'static,
{
    match select(ui, id, name, value, choices, width).value {
        Some(v) => {
            *value = v;
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices() -> Vec<Choice<u8>> {
        vec![Choice::new(1, "One").closed("1"), Choice::new(2, "Two"), Choice::new(3, "Three").enabled(false)]
    }

    /// One frame with `show` in a window.
    fn frame(ctx: &egui::Context, show: impl FnOnce(&mut Ui)) {
        let raw = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0))), ..Default::default() };
        let mut show = Some(show);
        let mut out = ctx.run_ui(raw, |ui| {
            if let Some(show) = show.take() {
                show(ui);
            }
        });
        out.textures_delta.clear();
    }

    #[test]
    fn a_choice_carries_its_label_state_and_closed_text() {
        let c = choices();
        assert_eq!((c[0].label.as_str(), c[0].enabled, c[0].closed.as_deref()), ("One", true, Some("1")));
        assert_eq!((c[1].enabled, c[1].closed.is_none()), (true, true));
        assert!(!c[2].enabled, "a disabled choice is shown and cannot be picked");
    }

    #[test]
    fn a_select_returns_a_value_only_when_one_is_picked() {
        let ctx = crate::testing::context();
        let (mut picked, mut changed, mut value) = (None, true, 2u8);
        for _ in 0..3 {
            frame(&ctx, |ui| {
                picked = select(ui, "kind", "Kind", &value, choices(), Some(120.0)).value;
                changed = select_into(ui, "kind-into", "Kind", &mut value, choices(), None);
            });
        }
        assert_eq!(picked, None, "nothing picked leaves the current value");
        assert!(!changed, "select_into reports no change");
        assert_eq!(value, 2);
    }
}
