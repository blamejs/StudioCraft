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
