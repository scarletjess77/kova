//! The one YAML writer for the files Kova gives a core.
//!
//! Mihomo reads them with Go's yaml.v3, which takes more unquoted text for something other
//! than a string than Rust's readers do: `2001-12-14` is a time (and the whole config is
//! then refused), `1_000` a number, `<<` as a key a merge. So no guessing is done here:
//! every string value is double-quoted, which every YAML reader takes as that very string.
//! Only plain words stay unquoted, and only as keys.

use std::fmt::Write;

use serde::Serialize;
use serde_yaml_ng::Value;

/// A key written without `?` may be 1024 characters long at most; longer ones get it.
const MAX_SIMPLE_KEY: usize = 1000;

/// `value` as block-style YAML. Use this, never `serde_yaml_ng::to_string`, for anything a
/// core reads.
pub(crate) fn to_string<T: Serialize + ?Sized>(value: &T) -> Result<String, serde_yaml_ng::Error> {
    let value = serde_yaml_ng::to_value(value)?;
    let value = untag(&value);
    let mut out = String::new();
    if is_block(value) {
        block(&mut out, value, 0);
    } else {
        scalar(&mut out, value);
        out.push('\n');
    }
    Ok(out)
}

/// Kova refuses profiles with tags of their own before anything is written.
fn untag(value: &Value) -> &Value {
    match value {
        Value::Tagged(t) => untag(&t.value),
        v => v,
    }
}

/// Whether `value` takes lines of its own: a mapping or a list with something in it.
fn is_block(value: &Value) -> bool {
    match value {
        Value::Mapping(m) => !m.is_empty(),
        Value::Sequence(s) => !s.is_empty(),
        _ => false,
    }
}

fn pad(out: &mut String, indent: usize) {
    out.extend(std::iter::repeat_n(' ', indent));
}

fn block(out: &mut String, value: &Value, indent: usize) {
    match value {
        Value::Mapping(m) => {
            for (k, v) in m {
                pad(out, indent);
                let k = untag(k);
                let simple = (!is_block(k)).then(|| key_text(k)).filter(|k| k.chars().count() <= MAX_SIMPLE_KEY);
                match simple {
                    Some(key) => out.push_str(&key),
                    None => {
                        out.push('?');
                        child(out, k, indent);
                        pad(out, indent);
                    }
                }
                out.push(':');
                child(out, untag(v), indent);
            }
        }
        Value::Sequence(s) => {
            for item in s {
                let item = untag(item);
                if is_block(item) {
                    // The item's first line, with `- ` in place of the last of its indent.
                    let start = out.len();
                    block(out, item, indent + 2);
                    out.replace_range(start + indent..=start + indent, "-");
                } else {
                    pad(out, indent);
                    out.push('-');
                    child(out, item, indent);
                }
            }
        }
        _ => {}
    }
}

/// What follows `key:`, `-` or `?`.
fn child(out: &mut String, value: &Value, indent: usize) {
    if is_block(value) {
        out.push('\n');
        block(out, value, indent + 2);
    } else {
        out.push(' ');
        scalar(out, value);
        out.push('\n');
    }
}

/// A key that starts with a letter, holds only letters, digits, `-` and `_`, and is none
/// of the words for a boolean or null is a string to every reader, quoted or not.
fn key_text(key: &Value) -> String {
    if let Value::String(s) = key
        && s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !["true", "false", "null", "yes", "no", "on", "off", "y", "n"].iter().any(|w| s.eq_ignore_ascii_case(w))
    {
        return s.clone();
    }
    let mut out = String::new();
    scalar(&mut out, key);
    out
}

/// A value that takes no lines of its own.
fn scalar(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let _ = write!(out, "{n}");
        }
        Value::String(s) => quoted(out, s),
        Value::Sequence(_) => out.push_str("[]"),
        Value::Mapping(_) => out.push_str("{}"),
        Value::Tagged(t) => scalar(out, &t.value),
    }
}

/// `s` double-quoted, on one line.
fn quoted(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if is_literal(c) => out.push(c),
            // All the others are below U+10000.
            c => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
        }
    }
    out.push('"');
}

/// Whether `c` may stand for itself inside quotes. Control characters make Go's reader
/// refuse the file; U+0085, U+2028 and U+2029 are line breaks to it and would be folded;
/// U+FEFF is the byte order mark.
fn is_literal(c: char) -> bool {
    matches!(c, ' '..='~' | '\u{a0}'..='\u{2027}' | '\u{202a}'..='\u{d7ff}' | '\u{e000}'..='\u{fefe}' | '\u{ff00}'..='\u{fffd}' | '\u{10000}'..)
}

#[cfg(test)]
mod tests {
    use serde_yaml_ng::Mapping;

    use super::*;

    /// Strings that some YAML reader takes for something else when they are not quoted, or
    /// that quoting must escape.
    const TRICKY: &[&str] = &[
        "2001-12-14", "2001-1-2", "2001-12-14T21:59:43Z", "2001-12-14t21:59:43.10-05:00", "2001-12-14 21:59:43", "<<", "=",
        "", " ", "~", "null", "Null", "NULL", "true", "True", "FALSE", "yes", "No", "on", "OFF", "y", "N",
        "0", "-1", "+1", "007", "1_000", "+1_0", "0x1F", "0o17", "0b101", "-0b1", "1.5", ".5", "5.", "1e3", "6.8523015e+5", ".inf",
        "-.Inf", ".NaN", "190:20:30", "12:30", " leading", "trailing ", "\ttab\t", "a\nb", "a\r\nb", "\n", "a: b", "a #b",
        "#", "- a", "-", "?", ":", "[a]", "{a: b}", "&a", "*a", "!a", "!!str", "|", ">", "'", "\"", "\\", "\\n", "%", "@", "`",
        "---", "...", ",", "a\u{0}b", "\u{7}", "\u{1b}", "\u{7f}", "\u{80}", "\u{85}", "a\u{85}b", "\u{9f}", "\u{a0}",
        "\u{2028}", "a\u{2029}b", "\u{feff}", "\u{fffd}", "\u{fffe}", "\u{ffff}", "\u{1f1f3}\u{1f1f1} NL", "Москва", "中文", "سرور",
    ];

    fn string(s: &str) -> Value {
        Value::String(s.into())
    }

    /// What is written must read back as it was, hold nothing Go's reader refuses or takes
    /// for a line break, and have every string value in quotes.
    fn check(value: &Value) -> String {
        let text = to_string(value).unwrap();
        let back: Value = serde_yaml_ng::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text:?}"));
        assert_eq!(&back, value, "{text:?}");
        assert!(text.chars().all(|c| c == '\n' || is_literal(c)), "{text:?}");
        text
    }

    #[test]
    fn tricky_strings_are_quoted_and_read_back() {
        for s in TRICKY {
            let mut quoted_form = String::new();
            quoted(&mut quoted_form, s);
            let mut m = Mapping::new();
            m.insert(string("name"), string(s));
            m.insert(string("list"), Value::Sequence(vec![string(s), string(s)]));
            assert_eq!(check(&Value::Mapping(m)), format!("name: {quoted_form}\nlist:\n  - {quoted_form}\n  - {quoted_form}\n"));
            // As a key too.
            let mut m = Mapping::new();
            m.insert(string(s), string(s));
            let text = check(&Value::Mapping(m));
            assert!(text.starts_with('"'), "{s:?} was left unquoted as a key: {text:?}");
        }
    }

    #[test]
    fn known_text() {
        let doc: Value = serde_yaml_ng::from_str(
            "mixed-port: 7890\nipv6: false\nratio: 1.5\nbig: 18446744073709551615\nneg: -3\nnothing: null\nempty: []\nnone: {}\n\
             proxies:\n  - name: '2001-12-14'\n    alpn: [h2]\n    deep:\n      - [a, [b]]\n      - {}\n'true': 1\n'a b': 2\n7: 3\n",
        )
        .unwrap();
        assert_eq!(
            check(&doc),
            "mixed-port: 7890\nipv6: false\nratio: 1.5\nbig: 18446744073709551615\nneg: -3\nnothing: null\nempty: []\nnone: {}\n\
             proxies:\n  - name: \"2001-12-14\"\n    alpn:\n      - \"h2\"\n    deep:\n      - - \"a\"\n        - - \"b\"\n      - {}\n\"true\": 1\n\"a b\": 2\n7: 3\n"
        );
        assert_eq!(to_string(&Value::Mapping(Mapping::new())).unwrap(), "{}\n");
        let floats = to_string(&[f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 1.0, 1e30]).unwrap();
        assert_eq!(floats, "- .inf\n- -.inf\n- .nan\n- 1.0\n- 1e30\n");
    }

    #[test]
    fn long_and_collection_keys_read_back() {
        for len in [998, 999, 1022, 1023, 5000] {
            let mut inner = Mapping::new();
            inner.insert(string(&"k".repeat(len)), string("v"));
            inner.insert(string(&"\u{1}".repeat(len)), Value::Sequence(vec![string("v")]));
            let mut m = Mapping::new();
            m.insert(string(&"é ".repeat(len)), Value::Mapping(inner.clone()));
            m.insert(Value::Sequence(vec![string("a"), string("b")]), string("v"));
            m.insert(Value::Mapping(inner.clone()), Value::Mapping(inner.clone()));
            check(&Value::Mapping(m));
            check(&Value::Sequence(vec![Value::Mapping(inner)]));
        }
    }

    /// Random trees of random strings: a fixed seed, so a failure repeats.
    #[test]
    fn random_documents_read_back() {
        struct Random(u64);
        impl Random {
            fn below(&mut self, n: usize) -> usize {
                // xorshift64
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                (self.0 % n as u64) as usize
            }
            fn string(&mut self) -> String {
                if self.below(3) == 0 {
                    return TRICKY[self.below(TRICKY.len())].into();
                }
                let alphabet: Vec<char> = "aZ09 -_.:#<=>?!&*|%@`'\"\\[]{},~+\t\n\r\u{0}\u{7f}\u{85}\u{a0}\u{2028}\u{2029}\u{feff}\u{fffe}é中\u{1f600}".chars().collect();
                (0..self.below(12)).map(|_| alphabet[self.below(alphabet.len())]).collect()
            }
            fn value(&mut self, depth: usize) -> Value {
                match self.below(if depth > 3 { 4 } else { 6 }) {
                    0 => Value::Bool(self.below(2) == 0),
                    1 => Value::Number((self.below(100_000) as i64 - 50_000).into()),
                    2 | 3 => Value::String(self.string()),
                    4 => Value::Sequence((0..self.below(5)).map(|_| self.value(depth + 1)).collect()),
                    _ => Value::Mapping((0..self.below(5)).map(|_| (Value::String(self.string()), self.value(depth + 1))).collect()),
                }
            }
        }
        let mut random = Random(0x4b6f_7661);
        for _ in 0..3000 {
            check(&random.value(0));
        }
    }
}
