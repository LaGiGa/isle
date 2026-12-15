// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Online calendars read by their iCal links (RFC 5545), as Google Calendar's "secret address in iCal format"
//! gives them: each event of a span, its repeats worked out (the RRULEs Google writes: daily, weekly on some days,
//! monthly on a day or on the nth weekday, yearly), with the days left out (EXDATE) and the ones moved or called off
//! (RECURRENCE-ID). Times in a named zone are read in it (jiff's own copy of the zones); floating ones are local.
//! Nothing here asks Windows, so its tests run anywhere.

use std::collections::{HashMap, HashSet};

use jiff::civil::{Date, DateTime, Weekday};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};

/// When an occurrence starts or ends: a whole day (all-day events), or an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum When {
    Day(Date),
    At(Timestamp),
}

/// One occurrence of an event in the span asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct Occurrence {
    /// The event's UID and its start: one id per occurrence.
    pub id: String,
    pub title: String,
    pub start: When,
    /// Its end (a day after the last for all-day events, as iCal has it).
    pub end: When,
    /// Where a meeting link may be: the conference's own, the event's URL, its place, its notes.
    pub texts: Vec<String>,
}

/// Whether `link` can be an online calendar's link.
pub fn link_ok(link: &str) -> bool {
    let link = link.trim();
    (link.starts_with("https://") || link.starts_with("http://") || link.starts_with("webcal://"))
        && link.len() > 12
        && link.len() < 2048
        && !link.chars().any(char::is_whitespace)
}

/// The link as it is fetched (webcal:// is https://).
pub fn fetch_url(link: &str) -> String {
    let link = link.trim();
    match link.strip_prefix("webcal://") {
        Some(rest) => format!("https://{rest}"),
        None => link.to_owned(),
    }
}

/// A short name for the link in Settings: Google's calendar id ("Google · ana@gmail.com"), else its site.
pub fn link_name(link: &str) -> String {
    let url = fetch_url(link);
    let rest = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
    let host = rest.split('/').next().unwrap_or(rest);
    if host.ends_with("google.com")
        && let Some(after) = rest.split("/ical/").nth(1)
    {
        let id = percent_decoded(after.split('/').next().unwrap_or(after));
        if !id.is_empty() {
            return format!("Google \u{b7} {id}");
        }
    }
    host.to_owned()
}

fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
            && let Ok(byte) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A property: its name, its parameters, its value.
#[derive(Debug, Clone)]
struct Property {
    name: String,
    params: Vec<(String, String)>,
    value: String,
}

impl Property {
    fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// The lines of an iCalendar file, unfolded (a line that starts with a space or a tab goes on the one before).
fn unfolded(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = raw.strip_prefix(' ').or_else(|| raw.strip_prefix('\t'))
            && let Some(last) = lines.last_mut()
        {
            last.push_str(rest);
            continue;
        }
        if !raw.is_empty() {
            lines.push(raw.to_owned());
        }
    }
    lines
}

fn property(line: &str) -> Option<Property> {
    // The value starts after the first colon outside quotes.
    let mut quoted = false;
    let mut colon = None;
    for (at, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ':' if !quoted => {
                colon = Some(at);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let (head, value) = (&line[..colon], &line[colon + 1..]);
    let mut parts = head.split(';');
    let name = parts.next()?.trim().to_ascii_uppercase();
    let params = parts
        .filter_map(|part| {
            let (key, value) = part.split_once('=')?;
            Some((
                key.trim().to_ascii_uppercase(),
                value.trim_matches('"').to_owned(),
            ))
        })
        .collect();
    Some(Property {
        name,
        params,
        value: value.to_owned(),
    })
}

/// A text value with iCal's escapes undone.
fn text_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A time as iCal writes it: a date, a floating or zoned local time, or a universal one.
#[derive(Debug, Clone)]
enum Stamp {
    Day(Date),
    Local(DateTime, TimeZone),
    Universal(Timestamp),
}

impl Stamp {
    fn instant(&self, local: &TimeZone) -> When {
        match self {
            Stamp::Day(date) => When::Day(*date),
            Stamp::Local(at, zone) => When::At(
                zone.to_ambiguous_timestamp(*at)
                    .compatible()
                    .or_else(|_| local.to_ambiguous_timestamp(*at).compatible())
                    .unwrap_or(Timestamp::UNIX_EPOCH),
            ),
            Stamp::Universal(at) => When::At(*at),
        }
    }
}

fn zone_named(name: &str, local: &TimeZone) -> TimeZone {
    let name = name.trim();
    if name.is_empty() {
        return local.clone();
    }
    // Some calendars write the zone as a path ("/mozilla.org/…/America/Sao_Paulo").
    let tail: Vec<&str> = name.trim_matches('/').split('/').collect();
    for take in [2, 3, 1] {
        if tail.len() >= take {
            let tried = tail[tail.len() - take..].join("/");
            if let Ok(zone) = jiff::tz::db().get(&tried) {
                return zone;
            }
        }
    }
    local.clone()
}

fn date_of(text: &str) -> Option<Date> {
    if text.len() < 8 {
        return None;
    }
    let year: i16 = text.get(0..4)?.parse().ok()?;
    let month: i8 = text.get(4..6)?.parse().ok()?;
    let day: i8 = text.get(6..8)?.parse().ok()?;
    Date::new(year, month, day).ok()
}

fn stamp_of(value: &str, zone: Option<&str>, date_only: bool, local: &TimeZone) -> Option<Stamp> {
    let value = value.trim();
    let date = date_of(value)?;
    if date_only || value.len() == 8 {
        return Some(Stamp::Day(date));
    }
    let time = value.get(9..15)?;
    let hour: i8 = time.get(0..2)?.parse().ok()?;
    let minute: i8 = time.get(2..4)?.parse().ok()?;
    let second: i8 = time.get(4..6)?.parse().ok()?;
    let at = date.at(hour, minute, second.min(59), 0);
    if value.ends_with('Z') || value.ends_with('z') {
        return TimeZone::UTC
            .to_ambiguous_timestamp(at)
            .compatible()
            .ok()
            .map(Stamp::Universal);
    }
    let zone = zone.map_or_else(|| local.clone(), |name| zone_named(name, local));
    Some(Stamp::Local(at, zone))
}

fn stamp(prop: &Property, local: &TimeZone) -> Option<Stamp> {
    let date_only = prop
        .param("VALUE")
        .is_some_and(|v| v.eq_ignore_ascii_case("DATE"));
    stamp_of(&prop.value, prop.param("TZID"), date_only, local)
}

/// Every stamp of a list property (EXDATE, RDATE: comma-separated).
fn stamps(prop: &Property, local: &TimeZone) -> Vec<Stamp> {
    let date_only = prop
        .param("VALUE")
        .is_some_and(|v| v.eq_ignore_ascii_case("DATE"));
    prop.value
        .split(',')
        .filter_map(|value| stamp_of(value, prop.param("TZID"), date_only, local))
        .collect()
}

/// An event as written: one VEVENT.
#[derive(Debug, Clone, Default)]
struct Written {
    uid: String,
    title: String,
    start: Option<Stamp>,
    end: Option<Stamp>,
    duration: Option<jiff::SignedDuration>,
    rule: Option<String>,
    excluded: Vec<Stamp>,
    extra: Vec<Stamp>,
    moved_from: Option<Stamp>,
    cancelled: bool,
    texts: Vec<String>,
}

/// An iCal DURATION ("PT1H30M", "P1D", "-PT15M").
fn duration_of(text: &str) -> Option<jiff::SignedDuration> {
    let text = text.trim();
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let text = text.strip_prefix('P')?;
    let mut seconds: i64 = 0;
    let mut number = String::new();
    let mut in_time = false;
    for c in text.chars() {
        match c {
            'T' => in_time = true,
            '0'..='9' => number.push(c),
            unit => {
                let n: i64 = number.parse().ok()?;
                number.clear();
                seconds += n * match (unit, in_time) {
                    ('W', false) => 7 * 86_400,
                    ('D', false) => 86_400,
                    ('H', true) => 3600,
                    ('M', true) => 60,
                    ('S', true) => 1,
                    _ => return None,
                };
            }
        }
    }
    let seconds = if negative { -seconds } else { seconds };
    Some(jiff::SignedDuration::from_secs(seconds))
}

fn written(text: &str, local: &TimeZone) -> Vec<Written> {
    let mut events = Vec::new();
    let mut current: Option<Written> = None;
    let mut depth = 0u32;
    for line in unfolded(text) {
        let Some(prop) = property(&line) else {
            continue;
        };
        match (
            prop.name.as_str(),
            prop.value.trim().to_ascii_uppercase().as_str(),
        ) {
            ("BEGIN", "VEVENT") => {
                current = Some(Written::default());
                depth = 0;
                continue;
            }
            ("END", "VEVENT") => {
                if let Some(event) = current.take()
                    && event.start.is_some()
                {
                    events.push(event);
                }
                continue;
            }
            // A VALARM inside an event: its lines are not the event's.
            ("BEGIN", _) if current.is_some() => {
                depth += 1;
                continue;
            }
            ("END", _) if current.is_some() => {
                depth = depth.saturating_sub(1);
                continue;
            }
            _ => {}
        }
        let Some(event) = current.as_mut() else {
            continue;
        };
        if depth > 0 {
            continue;
        }
        match prop.name.as_str() {
            "UID" => event.uid = prop.value.trim().to_owned(),
            "SUMMARY" => event.title = text_value(&prop.value).trim().to_owned(),
            "DTSTART" => event.start = stamp(&prop, local),
            "DTEND" => event.end = stamp(&prop, local),
            "DURATION" => event.duration = duration_of(&prop.value),
            "RRULE" => event.rule = Some(prop.value.trim().to_owned()),
            "EXDATE" => event.excluded.extend(stamps(&prop, local)),
            "RDATE" => event.extra.extend(stamps(&prop, local)),
            "RECURRENCE-ID" => event.moved_from = stamp(&prop, local),
            "STATUS" => event.cancelled = prop.value.trim().eq_ignore_ascii_case("CANCELLED"),
            "X-GOOGLE-CONFERENCE" | "URL" => event.texts.insert(0, text_value(&prop.value)),
            "LOCATION" | "DESCRIPTION" => event.texts.push(text_value(&prop.value)),
            _ => {}
        }
    }
    events
}

/// An RRULE, as far as Isle follows it.
#[derive(Debug, Clone, Default)]
struct Rule {
    freq: String,
    interval: i64,
    count: Option<u32>,
    until: Option<Stamp>,
    /// BYDAY: the weekday, and which one of the month (1, 2, -1…) or none for every one.
    by_day: Vec<(Option<i8>, Weekday)>,
    by_month_day: Vec<i8>,
    by_month: Vec<i8>,
}

fn weekday_of(code: &str) -> Option<Weekday> {
    Some(match code {
        "MO" => Weekday::Monday,
        "TU" => Weekday::Tuesday,
        "WE" => Weekday::Wednesday,
        "TH" => Weekday::Thursday,
        "FR" => Weekday::Friday,
        "SA" => Weekday::Saturday,
        "SU" => Weekday::Sunday,
        _ => return None,
    })
}

fn rule_of(text: &str, local: &TimeZone) -> Option<Rule> {
    let mut rule = Rule {
        interval: 1,
        ..Rule::default()
    };
    for part in text.split(';') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_uppercase().as_str() {
            "FREQ" => rule.freq = value.to_ascii_uppercase(),
            "INTERVAL" => rule.interval = value.parse().unwrap_or(1).max(1),
            "COUNT" => rule.count = value.parse().ok(),
            "UNTIL" => rule.until = stamp_of(value, None, false, local),
            "BYDAY" => {
                for day in value.split(',') {
                    let day = day.trim().to_ascii_uppercase();
                    if day.len() < 2 {
                        continue;
                    }
                    let (nth, code) = day.split_at(day.len() - 2);
                    if let Some(weekday) = weekday_of(code) {
                        rule.by_day.push((nth.parse().ok(), weekday));
                    }
                }
            }
            "BYMONTHDAY" => {
                rule.by_month_day = value
                    .split(',')
                    .filter_map(|d| d.trim().parse().ok())
                    .collect()
            }
            "BYMONTH" => {
                rule.by_month = value
                    .split(',')
                    .filter_map(|d| d.trim().parse().ok())
                    .collect()
            }
            _ => {}
        }
    }
    matches!(
        rule.freq.as_str(),
        "DAILY" | "WEEKLY" | "MONTHLY" | "YEARLY"
    )
    .then_some(rule)
}

/// The `nth` `weekday` of `year`/`month` (1 the first, -1 the last).
fn nth_weekday(year: i16, month: i8, nth: i8, weekday: Weekday) -> Option<Date> {
    let first = Date::new(year, month, 1).ok()?;
    first.nth_weekday_of_month(nth, weekday).ok()
}

/// Every day of `year`/`month` that is `weekday`.
fn every_weekday(year: i16, month: i8, weekday: Weekday) -> Vec<Date> {
    (1..=5)
        .filter_map(|nth| nth_weekday(year, month, nth, weekday))
        .collect()
}

/// The days a repeating event falls on from its first (`first`), in order, up to `last` (and the rule's own end).
fn days(rule: &Rule, first: Date, last: Date, until: Option<Date>) -> Vec<Date> {
    const MOST: usize = 5000;
    let mut out: Vec<Date> = Vec::new();
    let end = until.map_or(last, |until| until.min(last));
    let mut produced: u32 = 0;
    let count = rule.count;
    let mut push = |day: Date, out: &mut Vec<Date>| -> bool {
        if day < first {
            return true;
        }
        if day > end || count.is_some_and(|count| produced >= count) {
            return false;
        }
        produced += 1;
        out.push(day);
        out.len() < MOST
    };
    let month_ok = |day: Date| rule.by_month.is_empty() || rule.by_month.contains(&day.month());
    match rule.freq.as_str() {
        "DAILY" => {
            let mut day = first;
            for _ in 0..MOST * 10 {
                if month_ok(day) && !push(day, &mut out) {
                    break;
                }
                let Ok(next) = day.checked_add(rule.interval.days()) else {
                    break;
                };
                day = next;
            }
        }
        "WEEKLY" => {
            let weekdays: Vec<Weekday> = if rule.by_day.is_empty() {
                vec![first.weekday()]
            } else {
                let mut list: Vec<Weekday> = rule.by_day.iter().map(|(_, day)| *day).collect();
                list.sort_by_key(|day| day.to_monday_zero_offset());
                list.dedup();
                list
            };
            let monday = first
                .checked_sub(i64::from(first.weekday().to_monday_zero_offset()).days())
                .unwrap_or(first);
            'weeks: for week in 0..MOST as i64 {
                let Ok(start) = monday.checked_add((week * 7 * rule.interval).days()) else {
                    break;
                };
                if start > end {
                    break;
                }
                for weekday in &weekdays {
                    let Ok(day) =
                        start.checked_add(i64::from(weekday.to_monday_zero_offset()).days())
                    else {
                        break 'weeks;
                    };
                    if month_ok(day) && !push(day, &mut out) {
                        break 'weeks;
                    }
                }
            }
        }
        "MONTHLY" => {
            'months: for step in 0..MOST as i64 {
                let Ok(month_start) = first
                    .first_of_month()
                    .checked_add((step * rule.interval).months())
                else {
                    break;
                };
                if month_start > end {
                    break;
                }
                let (year, month) = (month_start.year(), month_start.month());
                let mut found: Vec<Date> = Vec::new();
                for (nth, weekday) in &rule.by_day {
                    match nth {
                        Some(nth) => found.extend(nth_weekday(year, month, *nth, *weekday)),
                        None => found.extend(every_weekday(year, month, *weekday)),
                    }
                }
                for day in &rule.by_month_day {
                    let length = month_start.days_in_month();
                    let day = if *day < 0 { length + 1 + day } else { *day };
                    found.extend(Date::new(year, month, day).ok());
                }
                if rule.by_day.is_empty() && rule.by_month_day.is_empty() {
                    found.extend(Date::new(year, month, first.day()).ok());
                }
                found.sort();
                found.dedup();
                for day in found {
                    if !push(day, &mut out) {
                        break 'months;
                    }
                }
            }
        }
        "YEARLY" => {
            for step in 0..MOST as i64 {
                let year = i64::from(first.year()) + step * rule.interval;
                let Ok(year) = i16::try_from(year) else {
                    break;
                };
                let months: Vec<i8> = if rule.by_month.is_empty() {
                    vec![first.month()]
                } else {
                    rule.by_month.clone()
                };
                let mut found: Vec<Date> = Vec::new();
                for month in months {
                    if rule.by_day.is_empty() {
                        found.extend(Date::new(year, month, first.day()).ok());
                    } else {
                        for (nth, weekday) in &rule.by_day {
                            match nth {
                                Some(nth) => found.extend(nth_weekday(year, month, *nth, *weekday)),
                                None => found.extend(every_weekday(year, month, *weekday)),
                            }
                        }
                    }
                }
                found.sort();
                let mut stop = false;
                for day in found {
                    if !push(day, &mut out) {
                        stop = true;
                        break;
                    }
                }
                if stop || Date::new(year, 1, 1).is_ok_and(|start| start > end) {
                    break;
                }
            }
        }
        _ => {}
    }
    out
}

fn same_moment(a: &When, b: &When) -> bool {
    match (a, b) {
        (When::Day(a), When::Day(b)) => a == b,
        (When::At(a), When::At(b)) => a == b,
        (When::Day(a), When::At(b)) | (When::At(b), When::Day(a)) => {
            TimeZone::UTC.to_datetime(*b).date() == *a
        }
    }
}

fn key(when: &When) -> String {
    match when {
        When::Day(day) => day.to_string(),
        When::At(at) => at.as_second().to_string(),
    }
}

/// The occurrences of the events in `text` (an iCalendar file) that overlap `from`..`to`, `local` the zone of
/// times with none.
pub fn occurrences(
    text: &str,
    from: Timestamp,
    to: Timestamp,
    local: &TimeZone,
) -> Vec<Occurrence> {
    let events = written(text, local);
    // The occurrences moved or called off, by their event and where they were.
    let mut moved: HashMap<String, Vec<When>> = HashMap::new();
    for event in &events {
        if let Some(from) = &event.moved_from {
            moved
                .entry(event.uid.clone())
                .or_default()
                .push(from.instant(local));
        }
    }
    let first_day = local
        .to_datetime(from)
        .date()
        .yesterday()
        .unwrap_or(Date::MIN);
    let last_day = local.to_datetime(to).date().tomorrow().unwrap_or(Date::MAX);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for event in &events {
        if event.cancelled {
            continue;
        }
        let Some(start) = &event.start else {
            continue;
        };
        // How long each occurrence lasts.
        let length: Length = match (start, &event.end) {
            (Stamp::Day(first), Some(Stamp::Day(last))) => Length::Days(
                first
                    .until(*last)
                    .map_or(1, |span| span.get_days() as i64)
                    .max(1),
            ),
            (Stamp::Day(_), _) => {
                Length::Days(event.duration.map_or(1, |d| (d.as_secs() / 86_400).max(1)))
            }
            (_, Some(end)) => {
                let (a, b) = (start.instant(local), end.instant(local));
                match (a, b) {
                    (When::At(a), When::At(b)) => {
                        Length::Time(b.duration_since(a).max(jiff::SignedDuration::ZERO))
                    }
                    _ => Length::Time(jiff::SignedDuration::ZERO),
                }
            }
            (_, None) => Length::Time(event.duration.unwrap_or(jiff::SignedDuration::ZERO)),
        };
        let mut starts: Vec<When> = Vec::new();
        match event.rule.as_deref().and_then(|rule| rule_of(rule, local)) {
            Some(rule) if event.moved_from.is_none() => {
                let (first, time, zone) = match start {
                    Stamp::Day(day) => (*day, None, local.clone()),
                    Stamp::Local(at, zone) => (at.date(), Some(at.time()), zone.clone()),
                    Stamp::Universal(at) => {
                        let there = local.to_datetime(*at);
                        (there.date(), Some(there.time()), local.clone())
                    }
                };
                let until = rule.until.as_ref().map(|until| match until.instant(local) {
                    When::Day(day) => day,
                    When::At(at) => zone.to_datetime(at).date(),
                });
                for day in days(&rule, first, last_day, until) {
                    starts.push(match time {
                        None => When::Day(day),
                        Some(time) => {
                            let at = day.to_datetime(time);
                            When::At(
                                zone.to_ambiguous_timestamp(at)
                                    .compatible()
                                    .unwrap_or(Timestamp::UNIX_EPOCH),
                            )
                        }
                    });
                }
                if let Some(rule_until) = &rule.until
                    && let When::At(limit) = rule_until.instant(local)
                {
                    starts.retain(|when| match when {
                        When::At(at) => *at <= limit,
                        When::Day(_) => true,
                    });
                }
            }
            _ => starts.push(start.instant(local)),
        }
        starts.extend(event.extra.iter().map(|extra| extra.instant(local)));
        let excluded: Vec<When> = event.excluded.iter().map(|ex| ex.instant(local)).collect();
        let moved_here = if event.moved_from.is_none() {
            moved.get(&event.uid)
        } else {
            None
        };
        for begin in starts {
            if excluded.iter().any(|ex| same_moment(ex, &begin)) {
                continue;
            }
            if moved_here.is_some_and(|list| list.iter().any(|m| same_moment(m, &begin))) {
                continue;
            }
            let end = match (begin, length) {
                (When::Day(day), Length::Days(n)) => {
                    When::Day(day.checked_add(n.days()).unwrap_or(day))
                }
                (When::At(at), Length::Time(span)) => When::At(at.checked_add(span).unwrap_or(at)),
                (When::Day(day), Length::Time(_)) => When::Day(day.tomorrow().unwrap_or(day)),
                (When::At(at), Length::Days(n)) => When::At(
                    at.checked_add(jiff::SignedDuration::from_hours(24 * n))
                        .unwrap_or(at),
                ),
            };
            let overlaps = match (begin, end) {
                (When::Day(a), When::Day(b)) => a <= last_day && b > first_day,
                (When::At(a), When::At(b)) => a < to && (b > from || (a >= from && b == a)),
                _ => false,
            };
            if !overlaps {
                continue;
            }
            let id = format!("{}@{}", event.uid, key(&begin));
            if !seen.insert(id.clone()) {
                continue;
            }
            out.push(Occurrence {
                id,
                title: event.title.clone(),
                start: begin,
                end,
                texts: event.texts.clone(),
            });
        }
    }
    out.sort_by_key(|o| o.start);
    out
}

#[derive(Debug, Clone, Copy)]
enum Length {
    Days(i64),
    Time(jiff::SignedDuration),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sao_paulo() -> TimeZone {
        jiff::tz::db().get("America/Sao_Paulo").unwrap()
    }

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn calendar(events: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Google Inc//Google Calendar 70.9054//EN\r\n{events}END:VCALENDAR\r\n"
        )
    }

    #[test]
    fn links_are_checked_and_named() {
        let google =
            "https://calendar.google.com/calendar/ical/ana%40gmail.com/private-abc123/basic.ics";
        assert!(link_ok(google));
        assert!(link_ok("webcal://example.com/cal.ics"));
        assert!(!link_ok("hello world"));
        assert!(!link_ok("ftp://example.com/cal.ics"));
        assert_eq!(link_name(google), "Google \u{b7} ana@gmail.com");
        assert_eq!(
            link_name("webcal://outlook.office365.com/owa/calendar/x/calendar.ics"),
            "outlook.office365.com"
        );
        assert_eq!(
            fetch_url("webcal://example.com/a.ics"),
            "https://example.com/a.ics"
        );
    }

    #[test]
    fn a_single_event_with_a_zone() {
        let text = calendar(
            "BEGIN:VEVENT\r\nDTSTART;TZID=America/Sao_Paulo:20261214T100000\r\nDTEND;TZID=America/Sao_Paulo:20261214T110000\r\nUID:one@google.com\r\nSUMMARY:Reuni\u{e3}o com a\r\n  equipe\\, sala 2\r\nLOCATION:https://meet.google.com/abc-defg-hij\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:This is an event reminder\r\nEND:VALARM\r\nEND:VEVENT\r\n",
        );
        let found = occurrences(
            &text,
            at("2026-12-14T00:00:00Z"),
            at("2026-12-16T00:00:00Z"),
            &sao_paulo(),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "Reuni\u{e3}o com a equipe, sala 2");
        assert_eq!(found[0].start, When::At(at("2026-12-14T13:00:00Z")));
        assert_eq!(found[0].end, When::At(at("2026-12-14T14:00:00Z")));
        assert_eq!(
            found[0].texts,
            vec!["https://meet.google.com/abc-defg-hij".to_owned()]
        );
        let none = occurrences(
            &text,
            at("2026-12-15T00:00:00Z"),
            at("2026-12-16T00:00:00Z"),
            &sao_paulo(),
        );
        assert!(none.is_empty());
    }

    #[test]
    fn universal_and_all_day_events() {
        let text = calendar(
            "BEGIN:VEVENT\r\nDTSTART:20261215T120000Z\r\nDTEND:20261215T123000Z\r\nUID:u\r\nSUMMARY:UTC\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nDTSTART;VALUE=DATE:20261224\r\nDTEND;VALUE=DATE:20261226\r\nUID:x\r\nSUMMARY:Natal\r\nEND:VEVENT\r\n",
        );
        let found = occurrences(
            &text,
            at("2026-12-01T00:00:00Z"),
            at("2027-01-01T00:00:00Z"),
            &sao_paulo(),
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].start, When::Day(Date::new(2026, 12, 24).unwrap()));
        assert_eq!(found[0].end, When::Day(Date::new(2026, 12, 26).unwrap()));
        assert_eq!(found[1].start, When::At(at("2026-12-15T12:00:00Z")));
    }

    #[test]
    fn weekly_on_some_days_with_a_day_left_out_and_one_moved() {
        let text = calendar(
            "BEGIN:VEVENT\r\nDTSTART;TZID=America/Sao_Paulo:20261130T090000\r\nDTEND;TZID=America/Sao_Paulo:20261130T093000\r\nRRULE:FREQ=WEEKLY;BYDAY=MO,WE\r\nEXDATE;TZID=America/Sao_Paulo:20261209T090000\r\nUID:daily@google.com\r\nSUMMARY:Daily\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nDTSTART;TZID=America/Sao_Paulo:20261214T150000\r\nDTEND;TZID=America/Sao_Paulo:20261214T153000\r\nRECURRENCE-ID;TZID=America/Sao_Paulo:20261214T090000\r\nUID:daily@google.com\r\nSUMMARY:Daily (moved)\r\nEND:VEVENT\r\n",
        );
        let found = occurrences(
            &text,
            at("2026-12-07T03:00:00Z"),
            at("2026-12-21T03:00:00Z"),
            &sao_paulo(),
        );
        let shown: Vec<(String, When)> = found.iter().map(|o| (o.title.clone(), o.start)).collect();
        assert_eq!(
            shown,
            vec![
                ("Daily".to_owned(), When::At(at("2026-12-07T12:00:00Z"))),
                (
                    "Daily (moved)".to_owned(),
                    When::At(at("2026-12-14T18:00:00Z"))
                ),
                ("Daily".to_owned(), When::At(at("2026-12-16T12:00:00Z"))),
            ]
        );
    }

    #[test]
    fn count_until_and_interval() {
        let text = calendar(
            "BEGIN:VEVENT\r\nDTSTART;VALUE=DATE:20261201\r\nDTEND;VALUE=DATE:20261202\r\nRRULE:FREQ=DAILY;INTERVAL=2;COUNT=3\r\nUID:a\r\nSUMMARY:A\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nDTSTART:20261201T100000Z\r\nDURATION:PT1H\r\nRRULE:FREQ=DAILY;UNTIL=20261203T100000Z\r\nUID:b\r\nSUMMARY:B\r\nEND:VEVENT\r\n",
        );
        let found = occurrences(
            &text,
            at("2026-11-01T00:00:00Z"),
            at("2027-01-01T00:00:00Z"),
            &sao_paulo(),
        );
        let a: Vec<When> = found
            .iter()
            .filter(|o| o.title == "A")
            .map(|o| o.start)
            .collect();
        assert_eq!(
            a,
            vec![
                When::Day(Date::new(2026, 12, 1).unwrap()),
                When::Day(Date::new(2026, 12, 3).unwrap()),
                When::Day(Date::new(2026, 12, 5).unwrap()),
            ]
        );
        let b = found.iter().filter(|o| o.title == "B").count();
        assert_eq!(b, 3);
        let first_b = found.iter().find(|o| o.title == "B").unwrap();
        assert_eq!(first_b.end, When::At(at("2026-12-01T11:00:00Z")));
    }

    #[test]
    fn monthly_on_the_second_tuesday_and_yearly_birthdays() {
        let text = calendar(
            "BEGIN:VEVENT\r\nDTSTART;TZID=America/Sao_Paulo:20260113T140000\r\nDTEND;TZID=America/Sao_Paulo:20260113T150000\r\nRRULE:FREQ=MONTHLY;BYDAY=2TU\r\nUID:m\r\nSUMMARY:M\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nDTSTART;VALUE=DATE:20000314\r\nDTEND;VALUE=DATE:20000315\r\nRRULE:FREQ=YEARLY\r\nUID:y\r\nSUMMARY:Anivers\u{e1}rio\r\nEND:VEVENT\r\n",
        );
        let found = occurrences(
            &text,
            at("2027-03-01T03:00:00Z"),
            at("2027-04-01T03:00:00Z"),
            &sao_paulo(),
        );
        let m = found.iter().find(|o| o.title == "M").unwrap();
        // The second Tuesday of March 2027 is the 9th: 14:00 in São Paulo is 17:00 UTC.
        assert_eq!(m.start, When::At(at("2027-03-09T17:00:00Z")));
        let y = found
            .iter()
            .find(|o| o.title.starts_with("Anivers"))
            .unwrap();
        assert_eq!(y.start, When::Day(Date::new(2027, 3, 14).unwrap()));
    }

    #[test]
    fn cancelled_events_are_left_out() {
        let text = calendar(
            "BEGIN:VEVENT\r\nDTSTART:20261215T120000Z\r\nDTEND:20261215T123000Z\r\nUID:c\r\nSTATUS:CANCELLED\r\nSUMMARY:Gone\r\nEND:VEVENT\r\n",
        );
        assert!(
            occurrences(
                &text,
                at("2026-12-01T00:00:00Z"),
                at("2027-01-01T00:00:00Z"),
                &sao_paulo()
            )
            .is_empty()
        );
    }
}
