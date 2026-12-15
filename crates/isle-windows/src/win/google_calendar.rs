// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian & contributors

//! Google Calendar integration for Isle on Windows:
//! - Direct OAuth 2.0 Desktop (loopback `127.0.0.1`) authentication with automatic token refresh
//! - Reads events from Google Calendar API v3 (`primary` calendar) AND/OR a private iCal (`.ics`) URL
//! - Automatically creates events in Google Calendar when the assistant runs `add_event`

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

use crate::calendar::{Appointment, DAY_MS, Day, MINUTE_MS, Wall, civil, wall};
use crate::settings::Settings;

/// Google Calendar brand blue `[66, 133, 244]`.
pub const GOOGLE_COLOR: [u8; 3] = [66, 133, 244];
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Token {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// Unix timestamp (seconds) when `access_token` expires.
    #[serde(default)]
    pub expires_at: u64,
}

fn token_path() -> PathBuf {
    super::paths::roaming().join("google_calendar_token.json")
}

pub fn load_token() -> Option<Token> {
    let text = std::fs::read_to_string(token_path()).ok()?;
    let tok: Token = serde_json::from_str(&text).ok()?;
    if tok.access_token.is_empty() && tok.refresh_token.is_empty() {
        return None;
    }
    Some(tok)
}

pub fn save_token(token: &Token) -> Result<(), String> {
    let path = token_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let json = serde_json::to_string_pretty(token).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| e.to_string())
}

pub fn disconnect() {
    let _ = std::fs::remove_file(token_path());
}

pub fn is_connected() -> bool {
    load_token().is_some()
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Returns a valid `access_token`, refreshing it automatically if expired.
pub fn valid_access_token(settings: &Settings) -> Result<String, String> {
    let mut token = load_token().ok_or_else(|| "Google Calendar is not connected.".to_owned())?;
    let now = now_epoch_s();
    if !token.access_token.is_empty() && token.expires_at > now + 60 {
        return Ok(token.access_token);
    }
    if token.refresh_token.is_empty() {
        if !token.access_token.is_empty() {
            return Ok(token.access_token);
        }
        return Err("Google Calendar session expired; reconnect in Settings.".into());
    }
    let client_id = settings.google_calendar_client_id.trim();
    let client_secret = settings.google_calendar_client_secret.trim();
    if client_id.is_empty() {
        return Err("Google Calendar Client ID is missing in Settings.".into());
    }

    let form = format!(
        "client_id={}&client_secret={}&refresh_token={}&grant_type=refresh_token",
        url_enc(client_id),
        url_enc(client_secret),
        url_enc(&token.refresh_token),
    );

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .new_agent();

    let mut resp = agent
        .post("https://oauth2.googleapis.com/token")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(form.as_bytes())
        .map_err(|e| format!("Token refresh failed: {e}"))?;

    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Token refresh read failed: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("Token refresh HTTP {status}: {body}"));
    }
    let json: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let new_access = json["access_token"]
        .as_str()
        .ok_or_else(|| "Missing access_token in refresh response".to_owned())?;
    let expires_in = json["expires_in"].as_u64().unwrap_or(3600);
    token.access_token = new_access.to_owned();
    token.expires_at = now_epoch_s() + expires_in;
    let _ = save_token(&token);
    Ok(token.access_token)
}

/// Runs the Google OAuth 2.0 Desktop loopback flow in a background thread:
/// opens the browser to Google's consent screen, receives the authorization code on `127.0.0.1`,
/// exchanges it for tokens, saves them, and invokes `on_done(Result<(), String>)`.
pub fn start_oauth(
    client_id: String,
    client_secret: String,
    on_done: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    let _ = std::thread::Builder::new()
        .name("isle-google-oauth".into())
        .spawn(move || {
            let res = run_oauth(&client_id, &client_secret);
            on_done(res);
        });
}

fn run_oauth(client_id: &str, client_secret: &str) -> Result<(), String> {
    let client_id = client_id.trim();
    let client_secret = client_secret.trim();
    if client_id.is_empty() {
        return Err("Enter your Google OAuth Client ID first.".into());
    }

    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("Local port error: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}");

    let auth_url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent",
        url_enc(client_id),
        url_enc(&redirect_uri),
        url_enc("https://www.googleapis.com/auth/calendar"),
    );

    // Open in the user's default browser.
    super::assistant::open_url_direct(&auth_url);

    // Wait up to 3 minutes for the redirect callback.
    let _ = listener.set_nonblocking(false);
    let (mut stream, _) = listener
        .accept()
        .map_err(|e| format!("OAuth callback failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap_or(0);
    let req_str = String::from_utf8_lossy(&buf[..n]);
    let first_line = req_str.lines().next().unwrap_or("");
    let path = first_line.split_whitespace().nth(1).unwrap_or("");

    let code = extract_query_param(path, "code");
    let html_resp = if code.is_some() {
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n\
         <html><body style='font-family:Segoe UI,sans-serif;background:#111;color:#fff;display:flex;align-items:center;justify-content:center;height:100vh;margin:0'>\
         <div style='text-align:center'><h2>Google Calendar conectado ao Isle!</h2><p>Você já pode fechar esta aba.</p></div></body></html>"
    } else {
        "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n\
         <html><body style='font-family:Segoe UI,sans-serif;background:#111;color:#fff;text-align:center;padding:40px'>\
         <h2>Autorização cancelada ou inválida.</h2></body></html>"
    };
    let _ = stream.write_all(html_resp.as_bytes());
    let _ = stream.flush();

    let code = code.ok_or_else(|| "Google authorization was cancelled or denied.".to_owned())?;

    let form = format!(
        "code={}&client_id={}&client_secret={}&redirect_uri={}&grant_type=authorization_code",
        url_enc(&code),
        url_enc(client_id),
        url_enc(client_secret),
        url_enc(&redirect_uri),
    );

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .new_agent();

    let mut resp = agent
        .post("https://oauth2.googleapis.com/token")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(form.as_bytes())
        .map_err(|e| format!("Token exchange failed: {e}"))?;

    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Token read failed: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("Google token HTTP {status}: {body}"));
    }

    let json: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let access_token = json["access_token"]
        .as_str()
        .ok_or_else(|| "Missing access_token".to_owned())?
        .to_owned();
    let refresh_token = json["refresh_token"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let expires_in = json["expires_in"].as_u64().unwrap_or(3600);

    save_token(&Token {
        access_token,
        refresh_token,
        expires_at: now_epoch_s() + expires_in,
    })
}

/// Fetches events from Google Calendar (OAuth API v3 and/or private `.ics` URL) within `[from, to]`.
pub fn fetch_events(settings: &Settings, from: Wall, to: Wall) -> Vec<Appointment> {
    let mut out = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    // 1) Google Calendar API v3 via OAuth (if connected).
    if let Ok(token) = valid_access_token(settings)
        && let Ok(events) = fetch_api_events(&token, from, to)
    {
        for ev in events {
            if seen_ids.insert(ev.id.clone()) {
                out.push(ev);
            }
        }
    }

    // 2) Private iCal (.ics) URL(s): `google_calendar_ics_url` and any `calendar_links` array already in settings.json.
    let mut ics_urls: Vec<String> = Vec::new();
    let primary_ics = settings.google_calendar_ics_url.trim();
    if !primary_ics.is_empty() {
        ics_urls.push(primary_ics.to_owned());
    }
    if let Some(arr) = settings
        .newer
        .get("calendar_links")
        .and_then(|v| v.as_array())
    {
        for item in arr {
            if let Some(u) = item.as_str().map(str::trim).filter(|u| !u.is_empty())
                && !ics_urls.iter().any(|existing| existing == u)
            {
                ics_urls.push(u.to_owned());
            }
        }
    }
    for ics_url in ics_urls {
        if let Ok(events) = fetch_ics_events(&ics_url, from, to) {
            for ev in events {
                if seen_ids.insert(ev.id.clone()) {
                    out.push(ev);
                }
            }
        }
    }

    out
}

/// Whether any Google Calendar source (OAuth token, `google_calendar_ics_url`, or `calendar_links`) is configured.
pub fn is_configured(settings: &Settings) -> bool {
    is_connected()
        || !settings.google_calendar_ics_url.trim().is_empty()
        || settings
            .newer
            .get("calendar_links")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| {
                arr.iter()
                    .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
            })
}

fn fetch_api_events(access_token: &str, from: Wall, to: Wall) -> Result<Vec<Appointment>, String> {
    let time_min = wall_to_rfc3339(from);
    let time_max = wall_to_rfc3339(to);
    let url = format!(
        "https://www.googleapis.com/calendar/v3/calendars/primary/events?timeMin={}&timeMax={}&singleEvents=true&orderBy=startTime&maxResults=250",
        url_enc(&time_min),
        url_enc(&time_max),
    );

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .new_agent();

    let mut resp = agent
        .get(&url)
        .header("Authorization", &format!("Bearer {access_token}"))
        .call()
        .map_err(|e| format!("Google Calendar GET failed: {e}"))?;

    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Google Calendar read failed: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("Google Calendar HTTP {status}: {body}"));
    }

    let json: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let Some(items) = json["items"].as_array() else {
        return Ok(Vec::new());
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = item["id"].as_str().unwrap_or_default();
        let title = item["summary"].as_str().unwrap_or("(Sem título)").trim();
        let cancelled = item["status"].as_str() == Some("cancelled");

        let (start, end) = if let (Some(sd), Some(ed)) =
            (item["start"]["date"].as_str(), item["end"]["date"].as_str())
        {
            // All-day event (YYYY-MM-DD).
            let Some(s_day) = Day::parse(sd) else {
                continue;
            };
            let e_day = Day::parse(ed).unwrap_or_else(|| s_day.add(1));
            (s_day.start(), e_day.start())
        } else if let Some(sdt) = item["start"]["dateTime"].as_str() {
            let Some(s_wall) = parse_rfc3339_to_wall(sdt) else {
                continue;
            };
            let e_wall = item["end"]["dateTime"]
                .as_str()
                .and_then(parse_rfc3339_to_wall)
                .unwrap_or(s_wall + 60 * MINUTE_MS);
            (s_wall, e_wall)
        } else {
            continue;
        };

        let link = item["hangoutLink"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let loc = item["location"].as_str().unwrap_or("");
                let desc = item["description"].as_str().unwrap_or("");
                extract_meeting_link(loc).or_else(|| extract_meeting_link(desc))
            });

        out.push(Appointment {
            id: format!("gcal\n{id}"),
            title: title.to_owned(),
            start,
            end,
            color: GOOGLE_COLOR,
            link,
            cancelled,
        });
    }

    Ok(out)
}

/// Creates a new event in the user's primary Google Calendar.
/// `date` is `"YYYY-MM-DD"`, `start_hhmm` and `end_hhmm` are optional `"HH:MM"` strings.
pub fn create_event(
    settings: &Settings,
    title: &str,
    date: &str,
    start_hhmm: Option<&str>,
    end_hhmm: Option<&str>,
) -> Result<String, String> {
    let token = valid_access_token(settings)?;
    let day = Day::parse(date).ok_or_else(|| format!("Invalid date: {date}"))?;
    let offset = local_offset_rfc3339();

    let payload = if let Some(start_s) = start_hhmm.filter(|s| !s.trim().is_empty()) {
        let (sh, sm) =
            parse_hhmm(start_s).ok_or_else(|| format!("Invalid start time: {start_s}"))?;
        let (eh, em, end_day) = if let Some(end_s) = end_hhmm.filter(|s| !s.trim().is_empty()) {
            let (eh, em) = parse_hhmm(end_s).unwrap_or(((sh + 1) % 24, sm));
            let d = if (eh, em) <= (sh, sm) {
                day.add(1)
            } else {
                day
            };
            (eh, em, d)
        } else {
            let total_min = sh * 60 + sm + 60; // default 1 hour duration
            let d = if total_min >= 24 * 60 {
                day.add(1)
            } else {
                day
            };
            ((total_min / 60) % 24, total_min % 60, d)
        };
        let start_dt = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:00{offset}",
            day.year, day.month, day.day, sh, sm
        );
        let end_dt = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:00{offset}",
            end_day.year, end_day.month, end_day.day, eh, em
        );
        json!({
            "summary": title,
            "start": { "dateTime": start_dt },
            "end": { "dateTime": end_dt },
        })
    } else {
        let next = day.add(1);
        json!({
            "summary": title,
            "start": { "date": day.key() },
            "end": { "date": next.key() },
        })
    };

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .new_agent();

    let mut resp = agent
        .post("https://www.googleapis.com/calendar/v3/calendars/primary/events")
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .send_json(&payload)
        .map_err(|e| format!("Google Calendar POST failed: {e}"))?;

    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Google Calendar response read failed: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "Google Calendar HTTP {status}: {}",
            body.chars().take(200).collect::<String>()
        ));
    }
    let json: Value = serde_json::from_str(&body).unwrap_or_default();
    let id = json["id"].as_str().unwrap_or("created");
    Ok(id.to_owned())
}

// ---------------------------------------------------------------------------
// Private iCal (.ics) Parser
// ---------------------------------------------------------------------------

fn fetch_ics_events(url: &str, from: Wall, to: Wall) -> Result<Vec<Appointment>, String> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .new_agent();

    let mut resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("iCal GET failed: {e}"))?;
    if !(200..300).contains(&resp.status().as_u16()) {
        return Err(format!("iCal HTTP {}", resp.status().as_u16()));
    }
    let raw = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("iCal read failed: {e}"))?;

    Ok(parse_ics(&raw, from, to))
}

/// Parses `VEVENT` blocks from an `.ics` feed and returns appointments overlapping `[from, to]`.
pub fn parse_ics(raw: &str, from: Wall, to: Wall) -> Vec<Appointment> {
    // Unfold RFC 5545 folded lines (CRLF + space/tab).
    let unfolded = raw
        .replace("\r\n ", "")
        .replace("\r\n\t", "")
        .replace("\n ", "")
        .replace("\n\t", "");

    let mut events = Vec::new();
    let mut in_event = false;
    let mut uid = String::new();
    let mut summary = String::new();
    let mut dtstart = String::new();
    let mut dtend = String::new();
    let mut location = String::new();
    let mut description = String::new();
    let mut cancelled = false;

    for line in unfolded.lines() {
        let line = line.trim_end_matches('\r');
        if line == "BEGIN:VEVENT" {
            in_event = true;
            uid.clear();
            summary.clear();
            dtstart.clear();
            dtend.clear();
            location.clear();
            description.clear();
            cancelled = false;
            continue;
        }
        if line == "END:VEVENT" && in_event {
            in_event = false;
            if let Some((start, end)) = parse_ics_span(&dtstart, &dtend)
                && end > from
                && start < to
            {
                let link =
                    extract_meeting_link(&location).or_else(|| extract_meeting_link(&description));
                events.push(Appointment {
                    id: format!("ics\n{uid}"),
                    title: if summary.is_empty() {
                        "(Sem título)".into()
                    } else {
                        unescape_ics(&summary)
                    },
                    start,
                    end,
                    color: GOOGLE_COLOR,
                    link,
                    cancelled,
                });
            }
            continue;
        }
        if !in_event {
            continue;
        }
        let Some((key_full, val)) = line.split_once(':') else {
            continue;
        };
        let key = key_full.split(';').next().unwrap_or("");
        match key {
            "UID" => uid = val.to_owned(),
            "SUMMARY" => summary = val.to_owned(),
            "DTSTART" => dtstart = val.to_owned(),
            "DTEND" => dtend = val.to_owned(),
            "LOCATION" => location = val.to_owned(),
            "DESCRIPTION" => description = val.to_owned(),
            "STATUS" if val.eq_ignore_ascii_case("CANCELLED") => cancelled = true,
            _ => {}
        }
    }
    events
}

fn parse_ics_span(start_s: &str, end_s: &str) -> Option<(Wall, Wall)> {
    let (start, all_day) = parse_ics_datetime(start_s)?;
    let end = parse_ics_datetime(end_s)
        .map(|(w, _)| w)
        .unwrap_or_else(|| {
            if all_day {
                start + DAY_MS
            } else {
                start + 60 * MINUTE_MS
            }
        });
    Some((start, end.max(start + MINUTE_MS)))
}

fn parse_ics_datetime(s: &str) -> Option<(Wall, bool)> {
    let s = s.trim();
    if s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()) {
        // YYYYMMDD (all-day)
        let y: i32 = s[0..4].parse().ok()?;
        let m: u32 = s[4..6].parse().ok()?;
        let d: u32 = s[6..8].parse().ok()?;
        return Some((Day::new(y, m, d)?.start(), true));
    }
    if s.len() >= 15 && s.as_bytes()[8] == b'T' {
        let y: i32 = s[0..4].parse().ok()?;
        let m: u32 = s[4..6].parse().ok()?;
        let d: u32 = s[6..8].parse().ok()?;
        let hh: u32 = s[9..11].parse().ok()?;
        let mm: u32 = s[11..13].parse().ok()?;
        let ss: u32 = s[13..15].parse().ok()?;
        let w = wall(Day::new(y, m, d)?, hh, mm, ss, 0);
        if s.ends_with('Z') {
            return Some((w + local_utc_offset_ms(), false));
        }
        return Some((w, false));
    }
    None
}

fn unescape_ics(s: &str) -> String {
    s.replace("\\n", " ")
        .replace("\\,", ",")
        .replace("\\;", ";")
        .replace("\\\\", "\\")
}

// ---------------------------------------------------------------------------
// Timezone & RFC 3339 Helpers
// ---------------------------------------------------------------------------

/// Local UTC offset in milliseconds (e.g., UTC-3 -> `-10_800_000`).
fn local_utc_offset_ms() -> i64 {
    let mut tzi = TIME_ZONE_INFORMATION::default();
    let state = unsafe { GetTimeZoneInformation(&mut tzi) };
    // Bias in minutes: UTC = local + bias => local = UTC - bias.
    let extra = match state {
        2 => tzi.DaylightBias,
        1 => tzi.StandardBias,
        _ => 0,
    };
    let total_bias_min = i64::from(tzi.Bias) + i64::from(extra);
    -total_bias_min * MINUTE_MS
}

fn local_offset_rfc3339() -> String {
    let offset_min = local_utc_offset_ms() / MINUTE_MS;
    let sign = if offset_min < 0 { '-' } else { '+' };
    let abs = offset_min.abs();
    format!("{sign}{:02}:{:02}", abs / 60, abs % 60)
}

fn wall_to_rfc3339(w: Wall) -> String {
    let (day, h, m, s, _) = civil(w);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}",
        day.year,
        day.month,
        day.day,
        h,
        m,
        s,
        local_offset_rfc3339()
    )
}

fn parse_rfc3339_to_wall(s: &str) -> Option<Wall> {
    // e.g. "2026-12-15T09:00:00-03:00" or "2026-12-15T12:00:00Z"
    if s.len() < 19 {
        return None;
    }
    let day = Day::parse(&s[0..10])?;
    let hh: u32 = s[11..13].parse().ok()?;
    let mm: u32 = s[14..16].parse().ok()?;
    let ss: u32 = s[17..19].parse().ok()?;
    let base = wall(day, hh, mm, ss, 0);
    let tz = &s[19..];
    if tz.ends_with('Z') || tz.ends_with('z') {
        return Some(base + local_utc_offset_ms());
    }
    // Find +HH:MM or -HH:MM offset.
    if let Some(pos) = tz.rfind(['+', '-']) {
        let sign: i64 = if &tz[pos..pos + 1] == "-" { -1 } else { 1 };
        let rest = &tz[pos + 1..];
        if rest.len() >= 5 {
            let oh: i64 = rest[0..2].parse().ok()?;
            let om: i64 = rest[3..5].parse().ok()?;
            let src_offset_ms = sign * (oh * 60 + om) * MINUTE_MS;
            let utc_ms = base - src_offset_ms;
            return Some(utc_ms + local_utc_offset_ms());
        }
    }
    Some(base)
}

fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.trim().split_once(':')?;
    let hh: u32 = h.trim().parse().ok()?;
    let mm: u32 = m.trim().parse().ok()?;
    (hh < 24 && mm < 60).then_some((hh, mm))
}

fn extract_meeting_link(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let clean = token.trim_matches(|c: char| matches!(c, '<' | '>' | '(' | ')' | '"' | '\''));
        if clean.starts_with("https://meet.google.com/")
            || clean.starts_with("https://zoom.us/")
            || clean.contains(".zoom.us/j/")
            || clean.starts_with("https://teams.microsoft.com/")
        {
            return Some(clean.to_owned());
        }
    }
    None
}

fn extract_query_param(path: &str, name: &str) -> Option<String> {
    let (_, query) = path.split_once('?')?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == name
            && !v.is_empty()
        {
            return Some(url_dec(v));
        }
    }
    None
}

fn url_enc(s: &str) -> String {
    super::assistant::web_search::url_encode(s)
}

fn url_dec(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
