// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Isle's words in the user's language: English as written in the code, or Brazilian Portuguese
//! (`i18n/pt_BR.tsv`). The words are translated where they are drawn (`win/paint.rs`' `Text`), so the code keeps
//! writing English: a line found whole in the table is swapped; one with a part that changes (a number, a name)
//! matches a line with `{}` in its place; one made of pieces joined by " · " has each piece swapped. Anything not
//! in the table (a song's title, a notification, what the AI wrote) is drawn as it is. Nothing here asks Windows,
//! so its tests run anywhere.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU8;

const PT_BR: &str = include_str!("i18n/pt_BR.tsv");

/// The language the words are in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    English,
    Portuguese,
}

static LANG: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
thread_local! {
    /// Each test its own language, so one that picks Portuguese doesn't change another's words.
    static TEST_LANG: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

fn store(lang: Lang) -> u8 {
    #[cfg(test)]
    {
        TEST_LANG.with(|cell| cell.replace(lang as u8))
    }
    #[cfg(not(test))]
    {
        LANG.swap(lang as u8, std::sync::atomic::Ordering::Relaxed)
    }
}

fn load() -> u8 {
    #[cfg(test)]
    {
        TEST_LANG.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        LANG.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The language picked in Settings ("en", "pt-BR"; "" for Windows' own, `system` being Windows' language code,
/// such as "pt-BR").
pub fn choose(setting: &str, system: &str) {
    let code = if setting.trim().is_empty() {
        system
    } else {
        setting
    };
    let lang = if code.to_ascii_lowercase().starts_with("pt") {
        Lang::Portuguese
    } else {
        Lang::English
    };
    let before = store(lang);
    if before != lang as u8 {
        MEMO.with(|memo| memo.borrow_mut().clear());
    }
}

pub fn lang() -> Lang {
    if load() == Lang::Portuguese as u8 {
        Lang::Portuguese
    } else {
        Lang::English
    }
}

pub fn portuguese() -> bool {
    lang() == Lang::Portuguese
}

/// A line of the table with parts that change: its fixed pieces around each `{}`, and the translation, its `{}`
/// (or `{1}`, `{2}`…) where the parts go.
struct Template {
    pieces: Vec<String>,
    to: String,
}

struct Table {
    whole: HashMap<String, String>,
    /// Longest first: the most specific line wins.
    templates: Vec<Template>,
}

fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| parse(PT_BR))
}

fn unescape(text: &str) -> String {
    text.replace("\\n", "\n").replace("\\t", "\t")
}

fn parse(source: &str) -> Table {
    let mut whole = HashMap::new();
    let mut templates = Vec::new();
    for line in source.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let Some((from, to)) = line.split_once('\t') else {
            continue;
        };
        let (from, to) = (unescape(from), unescape(to));
        // Spaces around the English words go around the translation too (editors drop those at a line's end).
        let lead = &from[..from.len() - from.trim_start().len()];
        let trail = &from[from.trim_end().len()..];
        let to = format!("{lead}{}{trail}", to.trim());
        if from.contains("{}") {
            templates.push(Template {
                pieces: from.split("{}").map(str::to_owned).collect(),
                to,
            });
        } else {
            whole.insert(from, to);
        }
    }
    templates.sort_by_key(|t| std::cmp::Reverse(t.pieces.iter().map(String::len).sum::<usize>()));
    Table { whole, templates }
}

/// The parts of `text` that `pieces` leave, if it is made that way (each part not empty).
fn matched(pieces: &[String], text: &str) -> Option<Vec<String>> {
    let (first, rest) = pieces.split_first()?;
    let mut left = text.strip_prefix(first.as_str())?;
    let mut parts = Vec::new();
    for (i, piece) in rest.iter().enumerate() {
        let last = i + 1 == rest.len();
        let at = if last {
            if piece.is_empty() {
                left.len()
            } else {
                // The last piece ends the text.
                if !left.ends_with(piece.as_str()) || left.len() < piece.len() {
                    return None;
                }
                left.len() - piece.len()
            }
        } else if piece.is_empty() {
            return None;
        } else {
            // The first place it is found after at least one letter.
            let skip = left.chars().next()?.len_utf8();
            skip + left[skip..].find(piece.as_str())?
        };
        if at == 0 {
            return None;
        }
        parts.push(left[..at].to_owned());
        left = &left[at + piece.len()..];
    }
    if !left.is_empty() {
        return None;
    }
    Some(parts)
}

/// `to` with the `parts` in place of its `{}` (in order) or `{1}`, `{2}`… (by number).
fn filled(to: &str, parts: &[String]) -> String {
    let mut out = String::with_capacity(to.len() + 16);
    let mut next = 0;
    let mut rest = to;
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[at..]);
            rest = "";
            break;
        };
        let inside = &after[..close];
        let part = if inside.is_empty() {
            next += 1;
            parts.get(next - 1)
        } else if let Ok(n) = inside.parse::<usize>() {
            parts.get(n.saturating_sub(1))
        } else {
            None
        };
        match part {
            Some(part) => out.push_str(part),
            None => {
                out.push('{');
                out.push_str(inside);
                out.push('}');
            }
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

const SEPARATORS: [&str; 4] = [" · ", " • ", " — ", "\u{2002}·\u{2002}"];

fn translated(text: &str, depth: u8) -> Option<String> {
    if text.trim().is_empty() || depth > 3 {
        return None;
    }
    let table = table();
    if let Some(found) = table.whole.get(text) {
        return Some(found.clone());
    }
    // A line with spaces around it ("Version ", " for Windows") as its words without them.
    let trimmed = text.trim();
    if trimmed.len() != text.len()
        && let Some(found) = table.whole.get(trimmed)
    {
        let start = &text[..text.len() - text.trim_start().len()];
        let end = &text[text.trim_end().len()..];
        return Some(format!("{start}{found}{end}"));
    }
    for template in &table.templates {
        if let Some(parts) = matched(&template.pieces, text) {
            let parts: Vec<String> = parts
                .into_iter()
                .map(|part| translated(&part, depth + 1).unwrap_or(part))
                .collect();
            return Some(filled(&template.to, &parts));
        }
    }
    for separator in SEPARATORS {
        if text.contains(separator) {
            let mut any = false;
            let pieces: Vec<String> = text
                .split(separator)
                .map(|piece| match translated(piece, depth + 1) {
                    Some(done) => {
                        any = true;
                        done
                    }
                    None => piece.to_owned(),
                })
                .collect();
            return any.then(|| pieces.join(separator));
        }
    }
    None
}

thread_local! {
    /// What was translated lately, and what wasn't (a page draws the same words on every frame).
    static MEMO: RefCell<HashMap<String, Option<String>>> = RefCell::new(HashMap::new());
}

const MEMO_MOST: usize = 4000;

/// `text` in the user's language.
pub fn tr(text: &str) -> Cow<'_, str> {
    if lang() == Lang::English || text.is_empty() {
        return Cow::Borrowed(text);
    }
    let found = MEMO.with(|memo| memo.borrow().get(text).cloned());
    let found = match found {
        Some(found) => found,
        None => {
            let done = translated(text, 0);
            MEMO.with(|memo| {
                let mut memo = memo.borrow_mut();
                if memo.len() >= MEMO_MOST {
                    memo.clear();
                }
                memo.insert(text.to_owned(), done.clone());
            });
            done
        }
    };
    match found {
        Some(done) => Cow::Owned(done),
        None => Cow::Borrowed(text),
    }
}

/// `text` translated, for a place that keeps a `&'static str`.
pub fn tr_static(text: &'static str) -> &'static str {
    match tr(text) {
        Cow::Borrowed(same) => same,
        Cow::Owned(done) => kept(done),
    }
}

/// Keeps `text` for as long as Isle runs, once per distinct text.
fn kept(text: String) -> &'static str {
    static KEPT: OnceLock<std::sync::Mutex<std::collections::HashSet<&'static str>>> =
        OnceLock::new();
    let mut set = KEPT
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(have) = set.get(text.as_str()) {
        return have;
    }
    let leaked: &'static str = Box::leak(text.into_boxed_str());
    set.insert(leaked);
    leaked
}

// ===== Dates =====

const MONTHS_EN: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const MONTHS_PT: [&str; 12] = [
    "janeiro",
    "fevereiro",
    "março",
    "abril",
    "maio",
    "junho",
    "julho",
    "agosto",
    "setembro",
    "outubro",
    "novembro",
    "dezembro",
];
const MONTHS_SHORT_EN: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_SHORT_PT: [&str; 12] = [
    "jan", "fev", "mar", "abr", "mai", "jun", "jul", "ago", "set", "out", "nov", "dez",
];
const WEEKDAYS_EN: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const WEEKDAYS_PT: [&str; 7] = [
    "Domingo",
    "Segunda-feira",
    "Terça-feira",
    "Quarta-feira",
    "Quinta-feira",
    "Sexta-feira",
    "Sábado",
];
const WEEKDAYS_SHORT_EN: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const WEEKDAYS_SHORT_PT: [&str; 7] = ["Dom", "Seg", "Ter", "Qua", "Qui", "Sex", "Sáb"];

/// The month's name, January being 0.
pub fn month(index: usize) -> &'static str {
    match lang() {
        Lang::English => MONTHS_EN[index % 12],
        Lang::Portuguese => MONTHS_PT[index % 12],
    }
}

/// The month's short name ("Nov", "nov"), January being 0.
pub fn month_short(index: usize) -> &'static str {
    match lang() {
        Lang::English => MONTHS_SHORT_EN[index % 12],
        Lang::Portuguese => MONTHS_SHORT_PT[index % 12],
    }
}

/// The weekday's name, Sunday being 0.
pub fn weekday(index: usize) -> &'static str {
    match lang() {
        Lang::English => WEEKDAYS_EN[index % 7],
        Lang::Portuguese => WEEKDAYS_PT[index % 7],
    }
}

/// The weekday's short name ("Thu", "Qui"), Sunday being 0.
pub fn weekday_short(index: usize) -> &'static str {
    match lang() {
        Lang::English => WEEKDAYS_SHORT_EN[index % 7],
        Lang::Portuguese => WEEKDAYS_SHORT_PT[index % 7],
    }
}

/// "12 December", "12 de dezembro".
pub fn day_month(day: u32, month_index: usize) -> String {
    match lang() {
        Lang::English => format!("{day} {}", month(month_index)),
        Lang::Portuguese => format!("{day} de {}", month(month_index)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(text: &str) -> String {
        let table = table();
        let _ = table;
        translated(text, 0).unwrap_or_else(|| text.to_owned())
    }

    #[test]
    fn whole_lines_are_swapped() {
        assert_eq!(pt("Settings"), "Configurações");
        assert_eq!(pt("Isle Settings"), "Configurações do Isle");
        assert_eq!(
            pt("Something that is not there"),
            "Something that is not there"
        );
    }

    #[test]
    fn parts_that_change_go_in_their_place() {
        assert_eq!(pt("{} in {} min"), "{} em {} min");
        assert_eq!(pt("Meeting in 5 min"), "Meeting em 5 min");
        assert_eq!(pt("Isle 1.9.0 is out"), "Saiu o Isle 1.9.0");
        assert_eq!(pt("resets in 2h 5m"), "renova em 2h 5m");
        assert_eq!(
            pt("Claude Code is waiting for you"),
            "Claude Code está esperando você"
        );
        assert_eq!(pt("12 new notifications"), "12 notificações novas");
    }

    #[test]
    fn pieces_joined_by_a_dot_are_each_swapped() {
        assert_eq!(pt("Week · resets in 3h"), "Semana · renova em 3h");
        assert_eq!(pt("Song · Artist"), "Song · Artist");
    }

    #[test]
    fn spaces_around_are_kept() {
        assert_eq!(pt("Version "), "Versão ");
    }

    #[test]
    fn every_line_is_well_made() {
        for line in PT_BR.lines() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let (from, to) = line
                .split_once('\t')
                .unwrap_or_else(|| panic!("no tab: {line}"));
            assert!(!to.is_empty(), "{line}");
            assert!(!to.contains('\t'), "{line}");
            let holes = from.matches("{}").count();
            let filled_holes = to.matches("{}").count()
                + (1..=9).filter(|n| to.contains(&format!("{{{n}}}"))).count();
            assert_eq!(holes, filled_holes, "{line}");
        }
    }

    #[test]
    fn the_language_follows_settings_then_windows() {
        choose("", "pt-BR");
        assert!(portuguese());
        assert_eq!(tr("Settings"), "Configurações");
        assert_eq!(day_month(14, 11), "14 de dezembro");
        choose("en", "pt-BR");
        assert!(!portuguese());
        assert_eq!(tr("Settings"), "Settings");
        assert_eq!(day_month(14, 11), "14 December");
        choose("", "en-US");
        assert!(!portuguese());
    }
}
