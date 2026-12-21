use crate::kit::onair::OnAirState;
use crate::settings::Tab;
use crate::streaming::{self, CheckLine, FixAct, GoLiveCheck};
use crate::{Act, StudioApp, i18n, output_bar, strip, theme};
use craft_theme::variant::Tone;
use craft_ui::buttons::Button;
use craft_ui::contract::{Props as _, Show as _};
use craft_ui::display::Text;
use craft_ui::style::TypeRole;
use egui::Ui;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use studiocraft_studio::OutputKind;

const WIDTH: f32 = 296.0;
const MAX_SPACE_AGE: Duration = Duration::from_secs(3);

pub(super) struct Readiness {
    next_refresh: Instant,
    profile: String,
    folder: String,
    recording_space: Option<(Instant, Value)>,
    check: GoLiveCheck,
}

impl StudioApp {
    pub(super) fn setup_rail(&mut self, ui: &mut Ui, acts: &mut Vec<Act>) {
        let (_, _, columns) = Self::dock_columns_of(&self.store.prefs().docks);
        if self.shown_side() != Some(output_bar::Side::SetUp) || strip::collapsed(ui.available_width() - WIDTH, columns) {
            self.setup_readiness = None;
            return;
        }
        if !craft_ui::runtime::measure::active(ui.ctx()) {
            self.refresh_setup_check(Instant::now());
        }
        let background = theme::with_root(ui.ctx(), |cx| theme::color(cx, cx.tokens.color.surface.panel));
        let mut settings = None;
        egui::Panel::right("setup-rail").exact_size(WIDTH).resizable(false).frame(egui::Frame::NONE.fill(background).inner_margin(8.0)).show(
            ui,
            |ui| {
                egui::ScrollArea::vertical().id_salt("setup-cards").auto_shrink([false, false]).show(ui, |ui| {
                    if !self.setup_tip_dismissed {
                        self.setup_recording_tip(ui, acts);
                        ui.add_space(6.0);
                    }
                    self.setup_check(ui, &mut settings, acts);
                    ui.add_space(6.0);
                    self.setup_inspector(ui, acts);
                });
            },
        );
        if let Some(tab) = settings {
            self.open_settings(tab);
        }
    }

    fn refresh_setup_check(&mut self, now: Instant) {
        let profile = self.studio.profile();
        if self.setup_readiness.as_ref().is_some_and(|saved| saved.profile != profile.name || saved.folder != profile.output.folder) {
            self.setup_readiness = None;
        }
        if self.setup_readiness.as_ref().is_some_and(|saved| now < saved.next_refresh) {
            return;
        }
        let (mut result, pending) = self.studio.golive_now();
        let delay = if pending { Duration::from_millis(150) } else { Duration::from_secs(1) };
        let last_space = self.setup_readiness.as_mut().and_then(|saved| saved.recording_space.take());
        let recording_space = setup_recording_space(&mut result, last_space, pending, now);
        let next_refresh = now + delay;
        let next_refresh = recording_space.as_ref().map_or(next_refresh, |(sampled, _)| next_refresh.min(*sampled + MAX_SPACE_AGE));
        let profile = self.studio.profile();
        self.setup_readiness = Some(Readiness {
            next_refresh,
            profile: profile.name.clone(),
            folder: profile.output.folder.clone(),
            recording_space,
            check: GoLiveCheck::of(&result),
        });
    }

    fn setup_recording_tip(&mut self, ui: &mut Ui, acts: &mut Vec<Act>) {
        let recording = output_bar::face(OutputKind::Recording, self.studio.output(OutputKind::Recording).as_ref());
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            setup_title(ui, tl!("Getting started"));
            let mut source_added = self.studio.collection().scenes.iter().any(|scene| !scene.items.is_empty());
            let mut destination_enabled = self.studio.profile().stream.destinations.iter().any(|destination| destination.enabled);
            ui.add_enabled(false, egui::Checkbox::new(&mut source_added, tl!("Add a source")));
            ui.add_enabled(false, egui::Checkbox::new(&mut destination_enabled, tl!("Enable a streaming destination")));
            ui.label(tl!("Make a short test recording."));
            i18n::horizontal(ui, |ui| {
                let label = match recording.state {
                    OnAirState::Starting => tl!("Cancel Recording Start").to_owned(),
                    OnAirState::Running => tl!("Stop Recording").to_owned(),
                    _ => recording.label,
                };
                let enabled = !matches!(recording.state, OnAirState::Stopping | OnAirState::Disabled);
                if Button::new(label).id_salt("record.toggle").enabled(enabled).tooltip(recording.tip).show(ui).clicked() {
                    acts.push(Act::run("record.toggle", json!({})));
                }
                if Button::new(tl!("Dismiss")).id_salt("dismiss-setup-tip").show(ui).clicked() {
                    self.setup_tip_dismissed = true;
                }
            });
        });
    }

    fn setup_check(&self, ui: &mut Ui, settings: &mut Option<Tab>, acts: &mut Vec<Act>) {
        let streaming_closed = self.streaming.is_none();
        let check = self.setup_readiness.as_ref().map(|ready| &ready.check);
        let has_streaming_fix = check.is_some_and(|check| check.problems.iter().any(|line| line.fix.as_deref() == Some("view.streaming")));
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            setup_title(ui, tl!("Go-live check"));
            if let Some(check) = check {
                if let Some(error) = &check.error {
                    let _ = Text::new(error.shown()).tone(Tone::Warn).show(ui);
                } else if check.problems.is_empty() && check.unknown.is_empty() && check.more_sources == 0 {
                    let _ = Text::new(tl!("Ready")).tone(Tone::Good).show(ui);
                }
                for (index, line) in check.problems.iter().enumerate() {
                    ui.push_id(("setup-problem", index), |ui| Self::setup_check_problem(ui, line, streaming_closed, settings, acts));
                }
                if !check.unknown.is_empty() {
                    ui.label(tl!("Not confirmed yet"));
                    for line in &check.unknown {
                        ui.label(line.text());
                    }
                }
                let other_sources = usize::try_from(check.more_sources).unwrap_or(usize::MAX);
                let remaining = check.more_problems.saturating_add(check.more_unknown).saturating_add(other_sources);
                if remaining > 0 {
                    ui.label(craft_i18n::fmt(tl!("And {n} more"), &[("n", &remaining.to_string())]));
                }
            }
            i18n::horizontal(ui, |ui| {
                if !has_streaming_fix {
                    setup_action(ui, tl!("Streaming…"), "view.streaming", streaming_closed, acts);
                }
                setup_action(ui, tl!("Stats"), "view.stats", !self.store.prefs().stats, acts);
            });
        });
    }

    fn setup_check_problem(ui: &mut Ui, line: &CheckLine, streaming_closed: bool, settings: &mut Option<Tab>, acts: &mut Vec<Act>) {
        let _ = Text::new(line.text()).tone(Tone::Warn).show(ui);
        if line.fix.as_deref() == Some("view.streaming") {
            setup_action(ui, tl!("Streaming…"), "view.streaming", streaming_closed, acts);
        } else if let (Some(label), Some(fix)) = (line.fix.as_deref().and_then(streaming::fix_label), streaming::fix_act(line))
            && Button::new(label).id_salt("setup-fix").show(ui).clicked()
        {
            match fix {
                FixAct::Settings(tab) => *settings = Some(tab),
                FixAct::Act(act) => acts.push(act),
            }
        }
    }

    fn setup_inspector(&self, ui: &mut Ui, acts: &mut Vec<Act>) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            setup_title(ui, tl!("Inspector"));
            let selection = self.selection();
            if let Some((_, source, _)) = selection {
                if let Some(source) = self.studio.collection().source(source) {
                    ui.strong(&source.name);
                }
            } else {
                ui.label(tl!("Select a source to inspect its transform."));
            }
            setup_title(ui, tl!("Transform"));
            let transform = selection.map(|(_, _, transform)| transform);
            let size = selection.and_then(|(_, source, transform)| {
                let (width, height) = self.studio.source_size(source)?;
                let (width, height) = transform.crop.apply(width, height);
                Some((width as f32 * transform.scale.x, height as f32 * transform.scale.y))
            });
            egui::Grid::new("setup-transform").show(ui, |ui| {
                setup_readout(ui, tl!("X"), transform.map(|t| format!("{:.1}", t.position.x)), 72.0);
                setup_readout(ui, tl!("Y"), transform.map(|t| format!("{:.1}", t.position.y)), 72.0);
                ui.end_row();
                setup_readout(ui, tl!("W"), size.map(|(width, _)| format!("{width:.1}")), 72.0);
                setup_readout(ui, tl!("H"), size.map(|(_, height)| format!("{height:.1}")), 72.0);
                ui.end_row();
            });
            i18n::horizontal(ui, |ui| setup_readout(ui, tl!("Rotate"), transform.map(|t| format!("{:.1}°", t.rotation)), 72.0));
            i18n::horizontal(ui, |ui| {
                setup_readout(
                    ui,
                    tl!("Crop"),
                    transform.map(|t| format!("{} {} {} {}", t.crop.left, t.crop.top, t.crop.right, t.crop.bottom)),
                    164.0,
                );
            });
            let can_transform = size.is_some();
            i18n::horizontal(ui, |ui| {
                setup_action(ui, tl!("Fit"), "selection.fit", can_transform, acts);
                setup_action(ui, tl!("Fill"), "selection.fill", can_transform, acts);
                setup_action(ui, tl!("Stretch"), "selection.stretch", can_transform, acts);
                setup_action(ui, tl!("Center"), "selection.center", can_transform, acts);
            });
            i18n::horizontal(ui, |ui| {
                setup_action(ui, tl!("Reset Transform"), "selection.reset", can_transform, acts);
            });
            i18n::horizontal(ui, |ui| {
                setup_action(ui, tl!("Rotate left"), "selection.rotate_ccw", can_transform, acts);
                setup_action(ui, tl!("Rotate right"), "selection.rotate_cw", can_transform, acts);
            });
            i18n::horizontal(ui, |ui| {
                setup_action(ui, tl!("Properties"), "selection.properties", selection.is_some(), acts);
                setup_action(ui, tl!("Filters"), "selection.filters", selection.is_some(), acts);
            });
        });
    }
}

fn setup_recording_space(result: &mut Value, last: Option<(Instant, Value)>, pending: bool, now: Instant) -> Option<(Instant, Value)> {
    let items = result.get_mut("items")?.as_array_mut()?;
    let space = items.iter_mut().find(|item| item.get("id").and_then(Value::as_str) == Some("recording_space"))?;
    if !pending {
        return Some((now, space.clone()));
    }
    let last = last.filter(|(sampled, _)| now.duration_since(*sampled) < MAX_SPACE_AGE)?;
    *space = last.1.clone();
    let problems = items.iter().filter(|item| !matches!(item.get("state").and_then(Value::as_str), Some("pass" | "unknown"))).count();
    result["problems"] = json!(problems);
    Some(last)
}

fn setup_title(ui: &mut Ui, title: &'static str) {
    let _ = Text::new(title).role(TypeRole::Title).show(ui);
}

fn setup_readout(ui: &mut Ui, label: &str, value: Option<String>, width: f32) {
    let mut value = value.unwrap_or_default();
    let description = ui.label(label);
    let field = egui::TextEdit::singleline(&mut value).min_size(egui::vec2(width, 0.0));
    ui.add_enabled(false, field).labelled_by(description.id);
}

fn setup_action(ui: &mut Ui, label: &'static str, id: &str, enabled: bool, acts: &mut Vec<Act>) {
    if Button::new(label).id_salt(id).enabled(enabled).show(ui).clicked() {
        acts.push(Act::run(id, json!({})));
    }
}
