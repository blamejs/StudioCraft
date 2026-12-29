//! Messages the interface translates: an English template and the values its `{name}` placeholders
//! stand for, kept apart until the message is shown. A [`Message`] written with `{}` is the English
//! text with its values filled in, for logs and the control channel.

use std::borrow::Cow;
use std::fmt;

/// A [`Message`] from a template and its values:
/// `message!("{file} was not found", file = path.display())`. The template needs a row in the
/// interface's English catalog.
#[macro_export]
macro_rules! message {
    ($t:expr $(, $k:ident = $v:expr)* $(,)?) => {
        $crate::message::Message::new($t, vec![$((stringify!($k), $crate::message::Value::Text(($v).to_string()))),*])
    };
}

/// What a placeholder of a [`Message`] stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// A name, a number or a system's own text, shown as it is.
    Text(String),
    /// A message, translated on its own.
    Message(Message),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Text(t) => f.write_str(t),
            Value::Message(m) => m.fmt(f),
        }
    }
}

impl From<String> for Value {
    fn from(text: String) -> Value {
        Value::Text(text)
    }
}

impl From<Message> for Value {
    fn from(message: Message) -> Value {
        Value::Message(message)
    }
}

/// An English template with `{name}` placeholders and their values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    template: Cow<'static, str>,
    args: Vec<(&'static str, Value)>,
}

impl Message {
    pub fn new(template: &'static str, args: Vec<(&'static str, Value)>) -> Message {
        Message { template: Cow::Borrowed(template), args }
    }

    /// A message without placeholders, such as a system's own text. Braces in it stay as written.
    pub fn plain(text: impl Into<String>) -> Message {
        Message { template: Cow::Owned(text.into()), args: Vec::new() }
    }

    /// This message with the placeholder `name` standing for `value`, which can be a message.
    #[must_use]
    pub fn with(mut self, name: &'static str, value: impl Into<Value>) -> Message {
        self.args.push((name, value.into()));
        self
    }

    pub fn template(&self) -> &str {
        &self.template
    }

    pub fn args(&self) -> &[(&'static str, Value)] {
        &self.args
    }
}

/// The text as a message without placeholders ([`Message::plain`]).
impl From<&str> for Message {
    fn from(text: &str) -> Message {
        Message::plain(text)
    }
}

/// The text as a message without placeholders ([`Message::plain`]).
impl From<String> for Message {
    fn from(text: String) -> Message {
        Message::plain(text)
    }
}

/// The message in English. Each value goes in once and is never read as a template; a placeholder
/// without a value stays as written.
impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut rest: &str = &self.template;
        while let Some((before, after)) = rest.split_once('{') {
            f.write_str(before)?;
            let value = after.split_once('}').and_then(|(name, tail)| Some((&self.args.iter().find(|(k, _)| *k == name)?.1, tail)));
            match value {
                Some((v, tail)) => {
                    v.fmt(f)?;
                    rest = tail;
                }
                None => {
                    f.write_str("{")?;
                    rest = after;
                }
            }
        }
        f.write_str(rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_reads_in_english_with_its_values_filled_in_once() {
        let m = message!("{file} is {w} x {h} pixels", file = "{w}.png", w = 3, h = 4);
        assert_eq!(m.to_string(), "{w}.png is 3 x 4 pixels", "a value is not read as a template");
        assert_eq!(message!("{a} and {b} {", a = 1).to_string(), "1 and {b} {", "a placeholder without a value stays");
        assert_eq!(Message::plain("{file} {").to_string(), "{file} {");
    }

    #[test]
    fn a_message_in_a_message_reads_in_place() {
        let why = message!("ffmpeg at {path} was not found", path = "/x/{file}");
        let m = message!("{file} needs ffmpeg, and {error}", file = "a.ogg").with("error", why.clone());
        assert_eq!(m.to_string(), "a.ogg needs ffmpeg, and ffmpeg at /x/{file} was not found");
        assert_eq!(m.args().last(), Some(&("error", Value::Message(why))), "the inner message keeps its values apart");
    }
}
