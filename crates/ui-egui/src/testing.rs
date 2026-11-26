//! The window's interface install for tests: the craft UI runtime with a window system that has no
//! OS services, the interface fonts and the root environment, as the app installs them on a real
//! window; and one frame of the whole window as the host runs it.

use craft_i18n::Direction;
use craft_ui::runtime::frame::{FrameInput, set_input, take_output};
use craft_ui::shell::embed;

/// Installs the runtime, the English interface fonts and a root environment in `direction` on
/// `ctx`.
pub(crate) fn install(ctx: &egui::Context, direction: Direction) {
    let fonts = crate::fonts::ui_fonts("en", crate::fonts::CRAFT_FONTS);
    if embed::install(ctx, craft_ui::testing::install_spec(), &fonts).is_err() {
        fonts.install(ctx);
    }
    crate::theme::install(ctx);
    set_input(ctx, FrameInput::new(crate::theme::root_env(direction)));
}

/// A context with the runtime installed, reading left to right.
pub(crate) fn context() -> egui::Context {
    let ctx = egui::Context::default();
    install(&ctx, Direction::Ltr);
    ctx
}

/// A context with the runtime installed, reading right to left.
pub(crate) fn rtl_context() -> egui::Context {
    let ctx = egui::Context::default();
    install(&ctx, Direction::Rtl);
    ctx
}

/// One frame of the window on `ctx` as the host runs it: the app gives the frame's input, the
/// window draws with `raw`, and the app runs the commands the runtime fired in the frame.
pub(crate) fn app_frame(app: &mut crate::StudioApp, ctx: &egui::Context, raw: egui::RawInput) -> egui::FullOutput {
    embed::before_input(ctx, |out| app.frame_input(ctx, out));
    let mut out = ctx.run_ui(raw, |ui| app.frame(ui));
    let _ = app.frame_input(ctx, take_output(ctx));
    out.textures_delta.clear();
    out
}
