// SPDX-License-Identifier: GPL-3.0-or-later
//! Interface language. The texts in the code are Russian; `t()` returns the
//! English version (from `i18n_en.rs`) unless macOS prefers Russian.
//! `IBINDLE_LANG=en|ru` overrides the system choice (handy for testing).

// Off macOS only the tests use this module.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Ru,
    En,
}

pub fn lang() -> Lang {
    static LANG: OnceLock<Lang> = OnceLock::new();
    *LANG.get_or_init(|| {
        let pick = |s: &str| {
            if s.to_lowercase().starts_with("ru") {
                Lang::Ru
            } else {
                Lang::En
            }
        };
        if let Ok(v) = std::env::var("IBINDLE_LANG") {
            return pick(&v);
        }
        if let Some(l) = saved_choice() {
            return l;
        }
        system_lang()
    })
}

/// The language macOS prefers, ignoring the app's own choice.
pub fn system_lang() -> Lang {
    match system_language() {
        Some(l) if l.to_lowercase().starts_with("ru") => Lang::Ru,
        _ => Lang::En,
    }
}

/// Key in the app's user defaults: "en" or "ru"; absent = as in macOS.
#[cfg(target_os = "macos")]
const LANGUAGE_KEY: &str = "Language";

/// The language chosen in the app's settings, if any.
pub fn saved_choice() -> Option<Lang> {
    #[cfg(target_os = "macos")]
    {
        let d = objc2_foundation::NSUserDefaults::standardUserDefaults();
        match d
            .stringForKey(&objc2_foundation::NSString::from_str(LANGUAGE_KEY))?
            .to_string()
            .as_str()
        {
            "ru" => Some(Lang::Ru),
            "en" => Some(Lang::En),
            _ => None,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Saves the language choice (None = as in macOS). It takes effect after a
/// restart. AppleLanguages is set too, so that the standard macOS panels
/// (open folder, Keychain prompts) use the same language.
#[cfg(target_os = "macos")]
pub fn save_choice(choice: Option<Lang>) {
    use objc2_foundation::{NSArray, NSString, NSUserDefaults};
    let d = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str(LANGUAGE_KEY);
    let apple = NSString::from_str("AppleLanguages");
    match choice {
        None => {
            d.removeObjectForKey(&key);
            d.removeObjectForKey(&apple);
        }
        Some(l) => {
            let code = NSString::from_str(if l == Lang::Ru { "ru" } else { "en" });
            let list = NSArray::from_slice(&[&*code]);
            // SAFETY: NSString and NSArray of NSString are property-list objects.
            unsafe {
                d.setObject_forKey(Some(&code), &key);
                d.setObject_forKey(Some(&list), &apple);
            }
        }
    }
}

/// The first of the user's preferred languages in macOS ("ru-KZ", "en-US", …).
fn system_language() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let langs = objc2_foundation::NSLocale::preferredLanguages();
        langs.iter().next().map(|l| l.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

pub fn is_ru() -> bool {
    lang() == Lang::Ru
}

fn table() -> &'static HashMap<&'static str, &'static str> {
    static T: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    T.get_or_init(|| crate::i18n_en::EN.iter().copied().collect())
}

/// The text in the interface language. `ru` is the Russian text as written in
/// the code (it is also the key of the English table).
pub fn t(ru: &'static str) -> &'static str {
    if is_ru() {
        return ru;
    }
    table().get(ru).copied().unwrap_or(ru)
}

/// Fills `{}` (in order) or `{0}`, `{1}`… (by position) in a template.
pub fn fill(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut next = 0;
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find('}') else {
            out.push_str(&rest[i..]);
            return out;
        };
        let inner = &after[..j];
        let index = if inner.is_empty() {
            let k = next;
            next += 1;
            Some(k)
        } else {
            inner.parse::<usize>().ok()
        };
        match index.and_then(|k| args.get(k)) {
            Some(a) => out.push_str(&a.to_string()),
            None => out.push_str(&rest[i..i + 2 + j]),
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    out
}

/// `tr!("Папка {} не пуста", path)`: translated template, filled.
#[macro_export]
macro_rules! tr {
    ($template:literal $(, $arg:expr)* $(,)?) => {
        $crate::i18n::fill($crate::i18n::t($template), &[$(&$arg as &dyn ::std::fmt::Display),*])
    };
}

/// strftime formats: date and time / date / day and month.
pub fn date_time_format() -> &'static str {
    if is_ru() {
        "%d.%m.%Y %H:%M"
    } else {
        "%Y-%m-%d %H:%M"
    }
}

pub fn date_format() -> &'static str {
    if is_ru() { "%d.%m.%Y" } else { "%b %-d, %Y" }
}

pub fn day_format() -> &'static str {
    if is_ru() { "%d.%m" } else { "%b %-d" }
}

/// "99,9 ГБ" / "99.9 GB".
pub fn size(bytes: u64) -> String {
    let s = ibindle_core::util::human(bytes);
    if is_ru() { size_ru(&s) } else { s }
}

fn size_ru(s: &str) -> String {
    let (n, unit) = s.split_once(' ').unwrap_or((s, ""));
    let unit = match unit {
        "KB" => "КБ",
        "MB" => "МБ",
        "GB" => "ГБ",
        "TB" => "ТБ",
        _ => "Б",
    };
    format!("{} {unit}", n.replace('.', ","))
}

/// "1 файл", "3 файла", "5 файлов" / "1 file", "5 files".
pub fn n_files(n: u64) -> String {
    if !is_ru() {
        return if n == 1 {
            "1 file".into()
        } else {
            format!("{n} files")
        };
    }
    let word = match (n % 10, n % 100) {
        (1, r) if r != 11 => "файл",
        (2..=4, r) if !(12..=14).contains(&r) => "файла",
        _ => "файлов",
    };
    format!("{n} {word}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn russian_sizes() {
        assert_eq!(super::size_ru("99.9 GB"), "99,9 ГБ");
        assert_eq!(super::size_ru("512 B"), "512 Б");
    }

    #[test]
    fn fill_in_order_and_by_index() {
        assert_eq!(fill("a {} b {}", &[&1, &"x"]), "a 1 b x");
        assert_eq!(fill("{1} then {0}", &[&1, &2]), "2 then 1");
        assert_eq!(fill("no args", &[]), "no args");
    }
}

#[cfg(test)]
mod coverage {
    const SOURCES: [&str; 7] = [
        include_str!("ui.rs"),
        include_str!("state.rs"),
        include_str!("settings.rs"),
        include_str!("restore.rs"),
        include_str!("window.rs"),
        include_str!("prefs.rs"),
        include_str!("schedule.rs"),
    ];

    /// Russian literals in a source file, with the code right before each.
    fn literals(src: &str) -> Vec<(String, String)> {
        let mut out = vec![];
        let b: Vec<char> = src.chars().collect();
        let mut i = 0;
        while i < b.len() {
            if b[i] == '"' {
                let mut s = String::new();
                let mut j = i + 1;
                while j < b.len() && b[j] != '"' {
                    if b[j] == '\\' {
                        match b[j + 1] {
                            'n' => s.push('\n'),
                            '"' => s.push('"'),
                            '\\' => s.push('\\'),
                            '\n' => {
                                j += 2;
                                while b[j].is_whitespace() {
                                    j += 1;
                                }
                                continue;
                            }
                            c => s.push(c),
                        }
                        j += 2;
                        continue;
                    }
                    s.push(b[j]);
                    j += 1;
                }
                if s.chars().any(|c| {
                    ('а'..='я').contains(&c.to_ascii_lowercase())
                        || "АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯё".contains(c)
                }) {
                    let before: String = b[i.saturating_sub(120)..i].iter().collect();
                    out.push((before.trim_end().to_string(), s));
                }
                i = j + 1;
                continue;
            }
            // skip line comments (they may contain quotes)
            if b[i] == '/' && b.get(i + 1) == Some(&'/') {
                while i < b.len() && b[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            // char literals like '"'
            if b[i] == '\'' && b.get(i + 2) == Some(&'\'') {
                i += 3;
                continue;
            }
            i += 1;
        }
        out
    }

    #[test]
    fn every_russian_text_has_an_english_one() {
        let table: std::collections::HashMap<_, _> = crate::i18n_en::EN.iter().copied().collect();
        let mut missing = vec![];
        for src in SOURCES {
            for (_, l) in literals(src) {
                match table.get(l.as_str()) {
                    None => missing.push(l),
                    Some(en) => assert_eq!(
                        l.matches("{}").count(),
                        en.matches("{}").count()
                            + (0..9).filter(|i| en.contains(&format!("{{{i}}}"))).count(),
                        "placeholders differ: {l:?} / {en:?}"
                    ),
                }
            }
        }
        assert!(missing.is_empty(), "no English text for: {missing:#?}");
    }

    /// A text that is not passed to t() would be shown in Russian to everyone.
    #[test]
    fn every_russian_text_goes_through_t() {
        for src in SOURCES {
            // Tables of texts are translated where they are used.
            let mut code = src.to_string();
            while let Some(i) = code.find("\nconst ")
                && let Some(len) = code[i..].find(";\n")
            {
                code.replace_range(i..i + len + 1, "");
            }
            for (before, l) in literals(&code) {
                // "t(", but not "ask_text(".
                let through_t = before
                    .strip_suffix("t(")
                    .is_some_and(|b| !b.ends_with(|c: char| c.is_alphanumeric() || c == '_'));
                assert!(
                    through_t || before.ends_with("tr!(") || l == "Русский",
                    "not translated: {l:?} after {before:?}"
                );
            }
        }
    }
}
