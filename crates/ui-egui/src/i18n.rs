//! The interface language.
//!
//! Every string the window shows is English source text looked up in the catalogs `build.rs`
//! embedded: StudioCraft's own from `i18n/locales`, merged with a craft-i18n checkout's when
//! `CRAFT_I18N_DIR` is set. A string without a row in the language returns the English. The
//! macros look a string up in the language of the current thread:
//!
//! - `tl!(text)`: plain text.
//! - `tlc!(context, text)`: text with a context, such as `menu`.
//! - `tid!(id, label)`: a command's label, by its command id.
//! - `tmsg!(template, name = value, …)`: a status or error [`Msg`] with `{name}` placeholders. It
//!   keeps its English and is translated when shown.
//!
//! The other crates' `message!(template, name = value, …)` makes a [`Message`], which a [`Msg`]
//! shows in the same way.

use std::cell::Cell;
use std::sync::LazyLock;

use craft_i18n::{I18n, Lang};
use studiocraft_media::message::{Message, Value};

include!(concat!(env!("OUT_DIR"), "/craft_i18n.rs"));

/// `text` in the interface language.
macro_rules! tl {
    ($s:expr) => {
        $crate::i18n::I18N.t($crate::i18n::lang(), $s)
    };
}

/// `text` with a context (`menu`, `@msg`) in the interface language.
macro_rules! tlc {
    ($ctx:expr, $s:expr) => {
        $crate::i18n::I18N.tc($crate::i18n::lang(), $ctx, $s)
    };
}

/// A command's label by its command id, in the interface language.
macro_rules! tid {
    ($id:expr, $label:expr) => {
        $crate::i18n::I18N.tid($crate::i18n::lang(), $id, $label)
    };
}

/// A status or error [`Msg`]: `tmsg!("Exported to {path}", path = p)`.
macro_rules! tmsg {
    ($t:expr $(, $k:ident = $v:expr)* $(,)?) => {
        $crate::i18n::Msg::new($t, vec![$((stringify!($k), ($v).to_string())),*])
    };
}

/// The Language setting that follows the system's preferred languages.
pub const AUTO: &str = "auto";

/// The codes the Language setting offers: English, then every locale with a StudioCraft catalog.
pub fn languages() -> Vec<&'static str> {
    std::iter::once("en").chain(APP_LOCALES.iter().copied()).collect()
}

/// The embedded catalogs.
pub static I18N: LazyLock<I18n> = LazyLock::new(|| {
    let offered = languages();
    let (i18n, problems) = I18n::new(CRAFT_I18N, &offered);
    for p in problems {
        log::warn!("translation catalog: {p}");
    }
    i18n
});

thread_local! {
    static CURRENT: Cell<Lang> = const { Cell::new(Lang::EN) };
}

/// The interface language of this thread.
pub fn lang() -> Lang {
    CURRENT.get()
}

/// Show the interface of this thread in `lang` from now on.
pub fn set_lang(lang: Lang) {
    CURRENT.set(lang);
}

/// The interface direction of this thread's language: right to left for Arabic and Hebrew.
pub fn direction() -> craft_ui::direction::Direction {
    if I18N.rtl(lang()) { craft_ui::direction::Direction::Rtl } else { craft_ui::direction::Direction::Ltr }
}

/// The language a Language setting stands for: `auto`, or a code that is not offered, follows the
/// system.
pub fn resolve(setting: &str) -> Lang {
    if setting == AUTO {
        return I18N.system_lang();
    }
    I18N.from_code(setting).unwrap_or_else(|| I18N.system_lang())
}

/// The saved Language setting as the window reads it: `auto` unless it names an offered
/// language.
pub fn normalize(setting: &str) -> &str {
    if setting != AUTO && languages().iter().any(|c| c.eq_ignore_ascii_case(setting)) { setting } else { AUTO }
}

/// A command's label as the menus and the shortcut list show it: by its command id when `label`
/// is the command's own label, else `label` as menu text (a short label such as `New…`).
pub fn command_label<'a>(id: &str, label: &'a str) -> &'a str {
    let own = crate::commands::UI_COMMANDS
        .iter()
        .find(|(c, _)| *c == id)
        .map(|(_, l)| *l)
        .or_else(|| studiocraft_engine::specs().iter().find(|s| s.id == id).map(|s| s.label));
    if own == Some(label) { I18N.tid(lang(), id, label) } else { I18N.tc(lang(), "menu", label) }
}

/// A label craft-menu writes itself (the platform's Quit, About and Settings items, the titles of
/// the menus it adds, the overflow menu), in the interface language.
pub fn menu_text(english: &'static str) -> String {
    tlc!("menu", english).to_string()
}

/// A status or error message: an English template with `{name}` placeholders and their values.
/// It is kept in English (logs, the control channel) and translated when the status bar shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Msg(Message);

impl Msg {
    pub fn new(template: &'static str, args: Vec<(&'static str, String)>) -> Msg {
        Msg(Message::new(template, args.into_iter().map(|(k, v)| (k, Value::Text(v))).collect()))
    }

    /// A message with no placeholders, such as an error text from another crate.
    pub fn plain(text: impl Into<String>) -> Msg {
        Msg(Message::plain(text))
    }

    /// The message in English.
    pub fn english(&self) -> String {
        let args = self.0.args();
        if args.is_empty() {
            return self.0.template().to_owned();
        }
        let args: Vec<_> = args.iter().map(|(k, v)| (*k, v.to_string())).collect();
        craft_i18n::fmt_plain(self.0.template(), &borrowed(&args))
    }

    /// The message in the interface language.
    pub fn shown(&self) -> String {
        self.shown_in(&I18N, lang())
    }

    /// The message in `lang` of `i18n`: its template's `@msg` row, with the values filled in. A
    /// value that is a message goes in translated.
    pub fn shown_in(&self, i18n: &I18n, lang: Lang) -> String {
        shown_in(&self.0, i18n, lang)
    }
}

fn borrowed<'a>(args: &'a [(&'static str, String)]) -> Vec<(&'a str, &'a str)> {
    args.iter().map(|(k, v)| (*k, v.as_str())).collect()
}

fn shown_in(m: &Message, i18n: &I18n, lang: Lang) -> String {
    let template = i18n.tc(lang, "@msg", m.template());
    if m.args().is_empty() {
        return template.to_owned();
    }
    let value = |name: &str, v: &Value| match v {
        // A path reads left to right in every language. One from `craft_i18n::ltr` already does.
        Value::Text(t) if matches!(name, "file" | "path" | "folder" | "session") && !t.starts_with('\u{2066}') => craft_i18n::ltr(t),
        Value::Text(t) => t.clone(),
        Value::Message(m) => shown_in(m, i18n, lang),
    };
    let args: Vec<_> = m.args().iter().map(|(k, v)| (*k, value(k, v))).collect();
    craft_i18n::fmt(template, &borrowed(&args))
}

/// An error of a source or of the system, with its values.
impl From<Message> for Msg {
    fn from(m: Message) -> Msg {
        Msg(m)
    }
}

/// A notice of the studio, with its values.
impl From<studiocraft_studio::Notice> for Msg {
    fn from(n: studiocraft_studio::Notice) -> Msg {
        Msg(n.into())
    }
}

/// Why the studio did not carry out a command, with its values.
impl From<studiocraft_studio::StudioError> for Msg {
    fn from(e: studiocraft_studio::StudioError) -> Msg {
        Msg(e.into())
    }
}

/// An error of the system, with its values.
impl From<studiocraft_platform::PlatformError> for Msg {
    fn from(e: studiocraft_platform::PlatformError) -> Msg {
        Msg(e.into())
    }
}

impl From<String> for Msg {
    fn from(text: String) -> Msg {
        Msg::plain(text)
    }
}

impl From<&str> for Msg {
    fn from(text: &str) -> Msg {
        Msg::plain(text)
    }
}

#[cfg(test)]
mod tests;
