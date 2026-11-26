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

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::sync::{Arc, LazyLock};

use craft_host::{AppInfo, Host};
use craft_i18n::{I18n, Lang};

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

/// The same catalogs for the framework's own words. They are kept apart from [`I18N`] so that the
/// words the framework looks up are not counted as StudioCraft's own strings.
static FRAMEWORK: LazyLock<Arc<I18n>> = LazyLock::new(|| Arc::new(I18n::new(CRAFT_I18N, &languages()).0));

thread_local! {
    static CURRENT: Cell<Lang> = const { Cell::new(Lang::EN) };
    static HOST: RefCell<Option<(Lang, Arc<Host>)>> = const { RefCell::new(None) };
}

/// The framework host for this thread's interface language. Its catalogs give the framework's own
/// dialogs (the update prompt and the update check) their words, and its app info gives them the
/// app's name. The same host is returned until the language changes.
pub fn host() -> Arc<Host> {
    let now = lang();
    HOST.with_borrow_mut(|cached| match cached {
        Some((lang, host)) if *lang == now => Arc::clone(host),
        _ => {
            let app = AppInfo { id: crate::APP_ID, name: crate::APP_NAME, version: env!("CARGO_PKG_VERSION") };
            let host = Arc::new(Host::builder(app).i18n(Arc::clone(&FRAMEWORK)).lang(now).build());
            *cached = Some((now, Arc::clone(&host)));
            host
        }
    })
}

/// The interface language of this thread.
pub fn lang() -> Lang {
    CURRENT.get()
}

/// Show the interface of this thread in `lang` from now on.
pub fn set_lang(lang: Lang) {
    CURRENT.set(lang);
}

/// The interface direction of this thread's language: right to left for Arabic and Hebrew. The
/// window hands it to the runtime's root environment each frame, and components read it there.
pub fn direction() -> craft_i18n::Direction {
    if I18N.rtl(lang()) { craft_i18n::Direction::Rtl } else { craft_i18n::Direction::Ltr }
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
pub struct Msg {
    template: Cow<'static, str>,
    args: Vec<(&'static str, String)>,
}

impl Msg {
    pub fn new(template: &'static str, args: Vec<(&'static str, String)>) -> Msg {
        Msg { template: Cow::Borrowed(template), args }
    }

    /// A message with no placeholders, such as an error text from another crate.
    pub fn plain(text: impl Into<String>) -> Msg {
        Msg { template: Cow::Owned(text.into()), args: Vec::new() }
    }

    fn args(&self) -> Vec<(&str, &str)> {
        self.args.iter().map(|(k, v)| (*k, v.as_str())).collect()
    }

    /// The message in English.
    pub fn english(&self) -> String {
        if self.args.is_empty() { self.template.to_string() } else { craft_i18n::fmt_plain(&self.template, &self.args()) }
    }

    /// The message in the interface language.
    pub fn shown(&self) -> String {
        self.shown_in(&I18N, lang())
    }

    /// The message in `lang` of `i18n`: its template's `@msg` row, with the values filled in.
    pub fn shown_in(&self, i18n: &I18n, lang: Lang) -> String {
        let template = i18n.tc(lang, "@msg", &self.template);
        if self.args.is_empty() { template.to_string() } else { craft_i18n::fmt(template, &self.args()) }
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
