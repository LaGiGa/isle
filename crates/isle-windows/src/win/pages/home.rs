// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Home: ultra-clean personalized assistant hub matching the approved mockup.
#![allow(dead_code)]

use std::cell::Cell;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::apps::AppsPage;
use super::calendar::CalendarPage;
use super::devices::DevicesPage;
use super::music::Music;
use super::notifications::NotificationsPage;
use super::reminders::{self, RemindersPage};
use super::timer::TimerPage;
use super::usage::UsagePage;
use super::{Action, Cx, HOVER, Kind, Rect};
use crate::home::{CALENDAR, CARD, MUSIC, PADDING, RADIUS};
use crate::media;
use crate::win::media::Command;
use crate::win::paint::{self, Text};
use crate::win::text::Style;
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;

/// The caption's icon (10 px before its word), and the room under the caption before what the card shows.
const CAPTION_ICON: f64 = 14.0;
const CAPTION_SPACING: f64 = 10.0;
const BODY_TOP: f64 = 30.0;
/// The Music card: its small cover beside the artist, the seekbar's line, the transport's icons.
const SMALL_COVER: f64 = 28.0;
const TRACK: f64 = 4.0;
const PLAY_ICON: f64 = 20.0;
const SKIP_ICON: f64 = 16.0;
const BUTTON_PADDING: f64 = 6.0;
const TRANSPORT_SPACING: f64 = 18.0;
/// The Timer card: its ring and line, its buttons, the room between their middles, under the ring and above a name.
const RING: f64 = 70.0;
const RING_LINE: f64 = 4.0;
const RING_TRACK: f64 = 0.14;
const TIMER_BUTTON: f64 = 26.0;
const TIMER_BUTTONS_APART: f64 = 60.0;
const TIMER_GAP: f64 = 8.0;
const TIMER_NAME_GAP: f64 = 3.0;
/// A reminder's ring, and a row of the lists (reminders, events, devices, plans).
const TICK: f64 = 14.0;
const ROW: f64 = 22.0;
const BAR: f64 = 4.0;
/// The most rows a card lists.
const MOST_ROWS: usize = 3;
/// An empty card's page icon.
const EMPTY_ICON: f64 = 20.0;

/// What the cards read: the pages' own.
pub struct Sources<'a> {
    pub music: &'a Music,
    pub timer: &'a TimerPage,
    pub notifications: &'a NotificationsPage,
    pub reminders: &'a RemindersPage,
    pub calendar: &'a CalendarPage,
    pub apps: &'a AppsPage,
    pub devices: &'a DevicesPage,
    pub usage: &'a UsagePage,
    pub now_ms: i64,
}

/// Home's own state: where the Music card's seekbar was last drawn (what a tick of the song changes), and the
/// glass's tint (Settings), plus user profile for the ultra-clean greeting and live weather/quotes strip.
#[derive(Default)]
pub struct HomePage {
    strip: Cell<Option<Rect>>,
    pub tint: u8,
    pub user_name: String,
    pub assistant_name: String,
    pub weather_city: String,
    pub hwnd: isize,
    pub show_meeting: bool,
    pub show_reminders: bool,
    pub show_notifications: bool,
    pub show_weather: bool,
    pub show_finance: bool,
    pub show_media: bool,
}

impl HomePage {
    pub fn apply_settings(&mut self, s: &crate::settings::Settings) {
        self.user_name = s.user_name.clone();
        self.assistant_name = s.assistant_display_name().to_owned();
        self.weather_city = s.weather_city.clone();
        self.show_meeting = s.home_show_meeting;
        self.show_reminders = s.home_show_reminders;
        self.show_notifications = s.home_show_notifications;
        self.show_weather = s.home_show_weather;
        self.show_finance = s.home_show_finance;
        self.show_media = s.home_show_media;
    }
}

#[derive(Default)]
struct LiveCache {
    weather: String,
    finance: String,
    last_fetch: Option<Instant>,
    fetching: bool,
    city: String,
}

static LIVE: OnceLock<Mutex<LiveCache>> = OnceLock::new();

fn live_snapshot(city: &str, hwnd: isize) -> (String, String) {
    let lock = LIVE.get_or_init(|| Mutex::new(LiveCache::default()));
    let mut guard = match lock.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let stale = guard
        .last_fetch
        .is_none_or(|t| t.elapsed() >= Duration::from_secs(600))
        || guard.city != city;
    if stale && !guard.fetching {
        guard.fetching = true;
        guard.city = city.to_owned();
        let city_owned = city.to_owned();
        let _ = std::thread::Builder::new()
            .name("isle-home-live".into())
            .spawn(move || {
                let weather = fetch_compact_weather(&city_owned);
                let finance = fetch_compact_finance();
                if let Some(lock) = LIVE.get()
                    && let Ok(mut g) = lock.lock()
                {
                    if let Some(w) = weather {
                        g.weather = w;
                    }
                    if let Some(f) = finance {
                        g.finance = f;
                    }
                    g.last_fetch = Some(Instant::now());
                    g.fetching = false;
                }
                if hwnd != 0 {
                    unsafe {
                        let _ = windows::Win32::Graphics::Gdi::InvalidateRect(
                            Some(windows::Win32::Foundation::HWND(hwnd as *mut _)),
                            None,
                            false,
                        );
                    }
                }
            });
    }
    let w = if guard.weather.is_empty() {
        "Carregando…".to_owned()
    } else {
        guard.weather.clone()
    };
    let f = if guard.finance.is_empty() {
        "Carregando…".to_owned()
    } else {
        guard.finance.clone()
    };
    (w, f)
}

fn fetch_compact_weather(city: &str) -> Option<String> {
    let path = if city.trim().is_empty() {
        String::new()
    } else {
        crate::win::assistant::web_search::url_encode(city.trim())
    };
    let url = format!("https://wttr.in/{path}?format=j1&lang=pt");
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(8)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut resp = agent
        .get(&url)
        .header("User-Agent", "curl/8.5.0")
        .call()
        .ok()?;
    if !(200..300).contains(&resp.status().as_u16()) {
        return None;
    }
    let body = resp.body_mut().read_to_string().ok()?;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    let cur = &json["current_condition"][0];
    let temp = cur["temp_C"].as_str()?;
    let desc = cur["lang_pt"][0]["value"]
        .as_str()
        .or_else(|| cur["weatherDesc"][0]["value"].as_str())
        .unwrap_or("");
    if desc.is_empty() {
        Some(format!("{temp}°C"))
    } else {
        Some(format!("{temp}°C · {desc}"))
    }
}

fn fetch_compact_finance() -> Option<String> {
    let url = "https://economia.awesomeapi.com.br/json/last/USD-BRL,BTC-BRL";
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(8)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut resp = agent.get(url).call().ok()?;
    if !(200..300).contains(&resp.status().as_u16()) {
        return None;
    }
    let body = resp.body_mut().read_to_string().ok()?;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    let usd: f64 = json["USDBRL"]["bid"].as_str()?.parse().ok()?;
    let btc: f64 = json["BTCBRL"]["bid"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0);
    if btc > 1000.0 {
        Some(format!("R$ {:.2} · BTC {:.0}k", usd, btc / 1000.0))
    } else {
        Some(format!("R$ {:.2}", usd))
    }
}

fn greeting(user_name: &str) -> String {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let salutation = match st.wHour {
        5..=11 => "Bom dia",
        12..=17 => "Boa tarde",
        _ => "Boa noite",
    };
    let name = user_name.trim();
    if name.is_empty() {
        salutation.to_owned()
    } else {
        format!("{salutation}, {name}")
    }
}

/// A card's least and preferred widths, in CSS pixels (homeRules.js's `cardWidths`).
pub fn widths(kind: Kind) -> [f64; 2] {
    match kind {
        Kind::Music => MUSIC,
        Kind::Calendar => CALENDAR,
        _ => CARD,
    }
}

impl HomePage {
    /// Where the Music card's seekbar and times were last drawn; none without a song.
    pub fn progress_strip(&self) -> Option<Rect> {
        self.strip.get()
    }

    /// Ultra-clean Home layout matching the approved mockup:
    /// - Minimal greeting bar with clickable Jarvis orb (no technical model jargon, no text input box)
    /// - 2 main cards: Next Meeting (Google Calendar) + Active Reminders
    /// - 3 compact bottom live cards: Weather + USD/BTC + Music
    pub fn draw(
        &self,
        cx: &Cx,
        area: Rect,
        _layout: &(Vec<Kind>, f64, Vec<usize>),
        sources: &Sources,
    ) {
        self.strip.set(None);
        let dark = self.dark(cx);
        let gap = cx.px(8.0).round();
        let pad = cx.px(10.0).round();
        let rad = cx.px(12.0);
        let x0 = area.x.round();
        let y0 = area.y.round();
        let w = area.w.round();
        let h = area.h.round();

        // 1) Top minimal greeting header (32 px): Jarvis Voice Orb + "Boa noite, Laércio"
        let header_h = cx.px(32.0).round();
        let orb_d = cx.px(26.0).round();
        let orb = Rect::new(x0, y0 + ((header_h - orb_d) / 2.0).round(), orb_d, orb_d);
        let orb_hover = cx.hover(orb, HOVER);
        let orb_color = D2D1_COLOR_F {
            r: 0.49 + 0.08 * orb_hover as f32,
            g: 0.42 + 0.12 * orb_hover as f32,
            b: 0.96,
            a: 1.0,
        };
        cx.pill(orb, orb_d / 2.0, orb_color);
        // Minimalist eyes on the orb
        let eye_w = cx.px(3.0);
        let eye_h = cx.px(5.0);
        let eye_y = orb.y + orb.h * 0.40;
        let eye_col = D2D1_COLOR_F {
            r: 0.04,
            g: 0.05,
            b: 0.08,
            a: 1.0,
        };
        cx.pill(
            Rect::new(orb.x + orb.w * 0.30, eye_y, eye_w, eye_h),
            eye_w / 2.0,
            eye_col,
        );
        cx.pill(
            Rect::new(orb.x + orb.w * 0.58, eye_y, eye_w, eye_h),
            eye_w / 2.0,
            eye_col,
        );
        cx.target(orb, Action::Assistant(super::super::voice::Ask::Face));

        let greet = greeting(&self.user_name);
        let greet_x = orb.right() + cx.px(10.0);
        if let Some(line) = cx.fitted(&greet, Style::Title, (w - (greet_x - x0)).max(40.0)) {
            let _ = line.draw(
                cx.context,
                greet_x.round(),
                (y0 + (header_h - line.height) / 2.0).round(),
                cx.white(1.0),
            );
        }

        // 2) Customizable main cards (Meeting / Reminders / Notifications) + bottom live strip (Weather / Finance / Media)
        let mut main_cards: Vec<&str> = Vec::new();
        if self.show_meeting {
            main_cards.push("meeting");
        }
        if self.show_reminders {
            main_cards.push("reminders");
        }
        if self.show_notifications {
            main_cards.push("notifications");
        }
        let mut strip_cards: Vec<&str> = Vec::new();
        if self.show_weather {
            strip_cards.push("weather");
        }
        if self.show_finance {
            strip_cards.push("finance");
        }
        if self.show_media {
            strip_cards.push("media");
        }

        let body_y = y0 + header_h + gap;
        let body_h = (h - header_h - gap).max(0.0);
        let strip_h = if strip_cards.is_empty() {
            0.0
        } else if main_cards.is_empty() {
            body_h.min(cx.px(64.0).round())
        } else {
            cx.px(46.0).round().min((body_h * 0.36).round())
        };
        let main_h = if main_cards.is_empty() {
            0.0
        } else if strip_cards.is_empty() {
            body_h
        } else {
            (body_h - strip_h - gap).max(0.0)
        };

        if !main_cards.is_empty() && main_h > 0.0 {
            let n = main_cards.len();
            let col_w = ((w - gap * (n - 1) as f64) / n as f64).floor();
            for (idx, which) in main_cards.iter().enumerate() {
                let cx0 = x0 + idx as f64 * (col_w + gap);
                let cw = if idx + 1 == n { w - (cx0 - x0) } else { col_w };
                let card = Rect::new(cx0, body_y, cw, main_h);
                let lit = cx.hover(card, HOVER);
                background(cx, card, rad, lit, dark);
                match *which {
                    "meeting" => {
                        cx.target(card, Action::Tab(Kind::Calendar));
                        self.draw_next_meeting(cx, card, pad, sources);
                    }
                    "reminders" => {
                        cx.target(card, Action::Tab(Kind::Reminders));
                        let inner = Rect::new(
                            card.x + pad,
                            card.y + pad,
                            card.w - 2.0 * pad,
                            card.h - 2.0 * pad,
                        );
                        let amber = D2D1_COLOR_F {
                            r: 0.99,
                            g: 0.78,
                            b: 0.32,
                            a: 1.0,
                        };
                        if let Some(cap) = cx.fitted("Lembretes", Style::SmallQuiet, inner.w) {
                            let _ = cap.draw(cx.context, inner.x.round(), inner.y.round(), amber);
                        }
                        let rem_body = Rect::new(
                            inner.x,
                            inner.y + cx.px(20.0),
                            inner.w,
                            (inner.h - cx.px(20.0)).max(0.0),
                        );
                        reminders(cx, rem_body, sources.reminders);
                    }
                    "notifications" => {
                        cx.target(card, Action::Tab(Kind::Notifications));
                        let inner = Rect::new(
                            card.x + pad,
                            card.y + pad,
                            card.w - 2.0 * pad,
                            card.h - 2.0 * pad,
                        );
                        let pink = D2D1_COLOR_F {
                            r: 0.96,
                            g: 0.45,
                            b: 0.71,
                            a: 1.0,
                        };
                        if let Some(cap) = cx.fitted("Notificações", Style::SmallQuiet, inner.w) {
                            let _ = cap.draw(cx.context, inner.x.round(), inner.y.round(), pink);
                        }
                        let notif_body = Rect::new(
                            inner.x,
                            inner.y + cx.px(20.0),
                            inner.w,
                            (inner.h - cx.px(20.0)).max(0.0),
                        );
                        notifications(cx, notif_body, sources.notifications);
                    }
                    _ => {}
                }
            }
        }

        // 3) Bottom customizable live strip: Weather | USD & BTC | Smart Media
        if !strip_cards.is_empty() && strip_h > 0.0 {
            let strip_y = if main_cards.is_empty() {
                body_y
            } else {
                body_y + main_h + gap
            };
            let n = strip_cards.len();
            let col_w = ((w - gap * (n - 1) as f64) / n as f64).floor();
            let (weather_txt, finance_txt) = if self.show_weather || self.show_finance {
                live_snapshot(&self.weather_city, self.hwnd)
            } else {
                (String::new(), String::new())
            };
            for (idx, which) in strip_cards.iter().enumerate() {
                let cx0 = x0 + idx as f64 * (col_w + gap);
                let cw = if idx + 1 == n { w - (cx0 - x0) } else { col_w };
                let card = Rect::new(cx0, strip_y, cw, strip_h);
                background(cx, card, cx.px(10.0), cx.hover(card, HOVER), dark);
                match *which {
                    "weather" => draw_mini_stat(cx, card, pad, "Clima", &weather_txt),
                    "finance" => draw_mini_stat(cx, card, pad, "Dólar & BTC", &finance_txt),
                    "media" => {
                        let (label, track_title) = match &sources.music.playing {
                            Some(p) if !p.song.title.is_empty() => {
                                (smart_media_label(&p.song.app), p.song.title.as_str())
                            }
                            _ => ("Mídia", "Nada tocando"),
                        };
                        draw_mini_stat(cx, card, pad, label, track_title);
                        if sources.music.playing.is_some() {
                            cx.target(card, Action::Media(Command::PlayPause));
                        } else {
                            cx.target(card, Action::Tab(Kind::Music));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn draw_next_meeting(&self, cx: &Cx, card: Rect, pad: f64, sources: &Sources) {
        let inner = Rect::new(
            card.x + pad,
            card.y + pad,
            card.w - 2.0 * pad,
            card.h - 2.0 * pad,
        );
        let blue = D2D1_COLOR_F {
            r: 0.45,
            g: 0.72,
            b: 1.0,
            a: 1.0,
        };
        if let Some(cap) = cx.fitted("Próxima reunião", Style::SmallQuiet, inner.w) {
            let _ = cap.draw(cx.context, inner.x.round(), inner.y.round(), blue);
        }

        // Find the earliest upcoming non-cancelled appointment from Google / Windows calendars.
        let now_wall = crate::win::calendar::now_wall();
        let next_sys = sources
            .calendar
            .system
            .iter()
            .filter(|ev| !ev.cancelled && ev.end > now_wall)
            .min_by_key(|ev| ev.start);

        if let Some(ev) = next_sys {
            let (day, h, m, _, _) = crate::calendar::civil(ev.start);
            let when = format!("{:02}/{:02} · {:02}:{:02}", day.day, day.month, h, m);
            if let Some(t_line) = cx.fitted(&when, Style::SmallQuiet, inner.w * 0.5) {
                let _ = t_line.draw(
                    cx.context,
                    (inner.right() - t_line.width).round(),
                    inner.y.round(),
                    quiet(cx),
                );
            }
            if let Some(title) = cx.fitted(&ev.title, Style::Title, inner.w) {
                let _ = title.draw(
                    cx.context,
                    inner.x.round(),
                    (inner.y + cx.px(24.0)).round(),
                    cx.white(1.0),
                );
            }
            if let Some(link) = &ev.link {
                let btn_w = cx.px(64.0).round();
                let btn_h = cx.px(22.0).round();
                let btn = Rect::new(
                    inner.x,
                    (inner.bottom() - btn_h).max(inner.y + cx.px(48.0)),
                    btn_w,
                    btn_h,
                );
                cx.pill(
                    btn,
                    cx.px(7.0),
                    D2D1_COLOR_F {
                        r: 0.23,
                        g: 0.51,
                        b: 0.96,
                        a: 1.0,
                    },
                );
                if let Some(lbl) = cx.fitted("Entrar", Style::SmallQuiet, btn_w) {
                    let _ = lbl.draw(
                        cx.context,
                        (btn.x + (btn.w - lbl.width) / 2.0).round(),
                        (btn.y + (btn.h - lbl.height) / 2.0).round(),
                        D2D1_COLOR_F {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: 1.0,
                        },
                    );
                }
                cx.target(
                    btn,
                    Action::Calendar(super::calendar::Ask::Join(link.clone())),
                );
            }
        } else if let Some(none) = cx.fitted("Nenhuma reunião próxima", Style::SmallQuiet, inner.w)
        {
            let _ = none.draw(
                cx.context,
                inner.x.round(),
                (inner.y + cx.px(28.0)).round(),
                quiet(cx),
            );
        }
    }

    /// Whether the glass is a dark one (`.isle-glass-dark`, as the other pages read it).
    fn dark(&self, cx: &Cx) -> bool {
        super::apps::Glass::of(cx, self.tint).dark
    }

    fn card(&self, cx: &Cx, kind: Kind, card: Rect, s: &Sources) {
        let banner = kind == Kind::Music && s.music.playing.is_some();
        let lit = cx.hover(card, HOVER);
        let radius = cx.px(RADIUS);
        if !banner {
            background(cx, card, radius, lit, self.dark(cx));
        }
        // A click anywhere on it opens its page; its buttons, drawn after, are over it.
        cx.target(card, Action::Tab(kind));
        let inner = Rect::new(
            card.x + cx.px(PADDING),
            card.y + cx.px(PADDING),
            card.w - cx.px(2.0 * PADDING),
            card.h - cx.px(2.0 * PADDING),
        );
        if banner {
            self.music(cx, card, inner, s.music, lit);
            return;
        }
        if kind == Kind::Timer {
            timer(cx, inner, s.timer, s.now_ms);
            return;
        }
        // The Calendar card titles its month as the Calendar page does, in place of the caption (`draw_home`).
        if kind != Kind::Calendar {
            caption(cx, inner, kind.icon(false), kind.label());
        }
        let body = Rect::new(
            inner.x,
            inner.y + cx.px(BODY_TOP),
            inner.w,
            inner.h - cx.px(BODY_TOP),
        );
        match kind {
            Kind::Music => empty(cx, body, kind, "Nothing playing"),
            Kind::Calendar => s.calendar.draw_home(cx, inner),
            Kind::Reminders => reminders(cx, body, s.reminders),
            Kind::Notifications => notifications(cx, body, s.notifications),
            Kind::Usage => usage(cx, body, s.usage),
            Kind::Apps => apps(cx, body, s.apps),
            Kind::Devices => devices(cx, body, s.devices),
            Kind::Home | Kind::Call | Kind::Shelf | Kind::Timer => {}
        }
    }

    /// The song: its cover filling the card under a thin shade, the small cover and the artist at the caption's
    /// place, the title over the seekbar, its times at the bar's ends, and the transport.
    fn music(&self, cx: &Cx, card: Rect, inner: Rect, music: &Music, lit: f64) {
        let Some(playing) = &music.playing else {
            return;
        };
        let radius = cx.px(RADIUS);
        let artwork = music.cover(cx.context);
        match artwork.as_ref().filter(|bitmap| {
            let pixels = unsafe { bitmap.GetPixelSize() };
            f64::from(pixels.width) * 2.25 >= card.w && f64::from(pixels.height) * 2.25 >= card.h
        }) {
            Some(cover) => {
                let _ = paint::draw_cover_in(
                    cx.context,
                    cover,
                    [card.x, card.y, card.w, card.h],
                    radius,
                    cx.alpha,
                );
                // One thin even shade: the words stay readable, and no bright part of the cover stands out.
                cx.pill(card, radius, cx.rgba([0.0; 3], COVER_SHADE));
            }
            None => background(cx, card, radius, lit, self.dark(cx)),
        }
        // The small cover and the artist (or the player) where the other cards' captions are.
        let small = cx.px(SMALL_COVER);
        let middle = inner.y + small / 2.0;
        let mut x = inner.x;
        // The player's own icon where it has one, as the Music page's badge; else the music note.
        if let Some(cover) = artwork {
            let _ = paint::draw_cover_in(
                cx.context,
                &cover,
                [x, inner.y, small, small],
                cx.px(6.0),
                cx.alpha,
            );
            x += small + cx.px(8.0);
        } else if let Some(logo) = music.logo(cx.context, &playing.song.app) {
            super::notifications::draw_logo(
                cx.context,
                &logo,
                x,
                (middle - small / 2.0).round(),
                small,
                cx.alpha,
            );
            x += small + cx.px(CAPTION_SPACING);
        } else {
            let icon = cx.px(CAPTION_ICON);
            cx.icon("isle-music", x, middle - icon / 2.0, icon, 0.8);
            x += icon + cx.px(CAPTION_SPACING);
        }
        let artist = Some(playing.song.artist.as_str())
            .filter(|a| !a.is_empty())
            .unwrap_or("Music");
        let album = &playing.song.album;
        let by = if album.is_empty() {
            middle
        } else {
            middle - cx.px(7.0)
        };
        if let Some(text) = cx.fitted(artist, Style::Small, inner.right() - x) {
            let _ = text.draw(cx.context, x, by - text.height / 2.0, cx.white(1.0));
        }
        if !album.is_empty()
            && let Some(text) = cx.fitted(album, Style::Tiny, inner.right() - x)
        {
            let _ = text.draw(
                cx.context,
                x,
                middle + cx.px(8.0) - text.height / 2.0,
                cx.white(0.86),
            );
        }
        // From the bottom: the transport, the seekbar with its times, the title.
        let play = cx.px(PLAY_ICON + 2.0 * BUTTON_PADDING);
        let skip = cx.px(SKIP_ICON + 2.0 * BUTTON_PADDING);
        let row = inner.bottom() - play / 2.0 + cx.px(4.0);
        let (mid, _) = inner.middle();
        let spacing = cx.px(TRANSPORT_SPACING);
        let icon = if playing.playing {
            "isle-pause-symbolic"
        } else {
            "isle-play-symbolic"
        };
        for (center, size, icon, command) in [
            (
                mid - play / 2.0 - spacing - skip / 2.0,
                skip,
                "isle-backward-symbolic",
                Command::Previous,
            ),
            (mid, play, icon, Command::PlayPause),
            (
                mid + play / 2.0 + spacing + skip / 2.0,
                skip,
                "isle-forward-symbolic",
                Command::Next,
            ),
        ] {
            super::music::transport_button(
                cx,
                Rect::around(center, row, size, size),
                icon,
                command,
            );
        }
        let ink = cx.white(0.75);
        let bar_row = (row - play / 2.0 - cx.px(16.0)).round();
        let position = playing.position_at(cx.now);
        let elapsed = cx.line(&media::duration(position), Style::Time);
        let left = (playing.length_ms > 0.0)
            .then(|| {
                cx.line(
                    &format!("\u{2212}{}", media::duration(playing.length_ms - position)),
                    Style::Time,
                )
            })
            .flatten();
        let mut x0 = inner.x;
        let mut x1 = inner.right();
        let mut half = cx.px(TRACK);
        if let Some(text) = &elapsed {
            let _ = text.draw(cx.context, x0, bar_row - text.height / 2.0, ink);
            x0 += text.width + cx.px(8.0);
            half = half.max(text.height / 2.0);
        }
        if let Some(text) = &left {
            let _ = text.draw(
                cx.context,
                x1 - text.width,
                bar_row - text.height / 2.0,
                ink,
            );
            x1 -= text.width + cx.px(8.0);
        }
        if x1 > x0 {
            let track = Rect::new(x0, bar_row - cx.px(TRACK) / 2.0, x1 - x0, cx.px(TRACK));
            cx.pill(track, cx.px(2.0), cx.white(0.28));
            let fraction = playing.fraction_at(cx.now).clamp(0.0, 1.0);
            if fraction > 0.0 {
                cx.pill(
                    Rect::new(track.x, track.y, (track.w * fraction).max(track.h), track.h),
                    cx.px(2.0),
                    cx.white(1.0),
                );
            }
        }
        let margin = cx.px(2.0);
        self.strip.set(Some(Rect::new(
            inner.x - margin,
            bar_row - half - margin,
            inner.w + 2.0 * margin,
            2.0 * (half + margin),
        )));
        if let Some(title) = cx.fitted(&playing.song.title, Style::TrackTitle, inner.w) {
            let y = bar_row - half - cx.px(6.0) - title.height;
            let _ = title.draw(cx.context, inner.x, y, cx.white(1.0));
        }
    }
}

/// The Music card's black over its cover (GNOME's .isle-home-music-shade).
const COVER_SHADE: f64 = 0.20;

/// A card's fill (GNOME's .isle-home-card): #1c1c1e, lighter under the pointer; on Glass a quiet white (a step
/// lighter on a `dark` glass) with a hairline of light round its inside.
fn background(cx: &Cx, card: Rect, radius: f64, lit: f64, dark: bool) {
    if cx.glass {
        let (rest, under) = if dark { (0.10, 0.15) } else { (0.08, 0.12) };
        cx.pill(card, radius, cx.white(rest + (under - rest) * lit));
        hairline(cx, card, radius);
        return;
    }
    let grey = (28.0 + 8.0 * lit) / 255.0;
    cx.pill(
        card,
        radius,
        cx.rgba([grey, grey, (30.0 + 8.0 * lit) / 255.0], 1.0),
    );
}

/// One device pixel of light just inside `card`'s edge (the card is on whole pixels, so the line is too).
fn hairline(cx: &Cx, card: Rect, radius: f64) {
    let _ = paint::outline_pill(
        cx.context,
        [card.x, card.y, card.w, card.h],
        radius - 0.5,
        cx.white(0.1),
        1.0,
    );
}

/// The page's icon and name, on the same line in every card (GNOME's `caption(name)`).
fn caption(cx: &Cx, inner: Rect, icon: &'static str, name: &str) {
    let size = cx.px(CAPTION_ICON);
    let middle = inner.y + size / 2.0;
    cx.icon(icon, inner.x, inner.y, size, 0.7);
    let x = inner.x + size + cx.px(CAPTION_SPACING);
    if let Some(text) = cx.line(name, Style::Small) {
        let _ = text.draw(
            cx.context,
            x,
            middle - text.height / 2.0,
            cx.white(if cx.glass { 0.75 } else { 0.6 }),
        );
    }
}

/// What a card says with nothing to show: its page's icon, dim, and one quiet line under it, in the middle of the
/// body (wrapped onto two lines rather than cut).
fn empty(cx: &Cx, body: Rect, kind: Kind, says: &str) {
    let size = cx.px(EMPTY_ICON);
    let lines = centred_lines(cx, says, Style::SmallQuiet, body.w, 2);
    let height = size + cx.px(6.0) + lines.iter().map(|t| t.height).sum::<f64>();
    let (middle_x, middle_y) = body.middle();
    let mut y = (middle_y - height / 2.0).round();
    cx.icon(
        kind.icon(false),
        middle_x - size / 2.0,
        y,
        size,
        if cx.glass { 0.5 } else { 0.35 },
    );
    y += size + cx.px(6.0);
    for line in lines {
        let _ = line.draw(cx.context, middle_x - line.width / 2.0, y, quiet(cx));
        y += line.height;
    }
}

/// The quieter words' ink, as the pages' own second lines.
fn quiet(cx: &Cx) -> D2D1_COLOR_F {
    cx.white(if cx.glass { 0.7 } else { 0.55 })
}

/// `words` laid out in one text at most `width` wide, broken between words, on at most `most` lines, the last
/// ending in "…" after a whole word when there is more; and how many lines it takes. One layout each, kept by
/// the island's texts: nothing measured afresh each frame.
fn wrap(cx: &Cx, words: &str, style: Style, width: f64, most: usize) -> (Option<Text>, usize) {
    let lines = cx
        .texts
        .wrapped_lines(cx.graphics, words, style, width)
        .map_or(1, |(_, lines)| lines);
    let text = cx
        .texts
        .clamped(cx.graphics, words, style, width, most as u32)
        .ok();
    (text, lines.clamp(1, most))
}

/// `words` in lines each centred on its own (an empty card's words): broken between words, at most `most` lines,
/// only the last cut short (after a whole word, with "…").
fn centred_lines(cx: &Cx, words: &str, style: Style, width: f64, most: usize) -> Vec<Text> {
    let mut lines = Vec::new();
    let mut rest: Vec<&str> = words.split_whitespace().collect();
    while !rest.is_empty() && lines.len() < most {
        if lines.len() + 1 == most {
            if let Some(text) = last_line(cx, &rest, style, width) {
                lines.push(text);
            }
            break;
        }
        // As many words as fit; a single word too long for a line is cut on its own.
        let mut take = 1;
        while take < rest.len()
            && cx
                .line(&rest[..=take].join(" "), style)
                .is_some_and(|line| line.width <= width)
        {
            take += 1;
        }
        if let Some(text) = cx.fitted(&rest[..take].join(" "), style, width) {
            lines.push(text);
        }
        rest.drain(..take);
    }
    lines
}

/// The last of a few lines: all of `words` when they fit, else as many whole words as fit with "…" after them; a
/// first word too long on its own cut short by its letters.
fn last_line(cx: &Cx, words: &[&str], style: Style, width: f64) -> Option<Text> {
    let all = words.join(" ");
    if let Some(text) = cx.line(&all, style).filter(|text| text.width <= width) {
        return Some(text);
    }
    let words = crate::home::words_before_ellipsis(words, |line| {
        cx.line(line, style).is_some_and(|text| text.width <= width)
    });
    match words {
        Some(line) => cx.line(&line, style),
        None => cx.fitted(&all, style, width),
    }
}

/// The cap height of `text`'s glyphs in its own pixels, from the font's design metrics (`DWRITE_FONT_METRICS`);
/// `None` when the face can't be resolved.
fn cap_height(cx: &Cx, text: &Text) -> Option<f64> {
    use windows::Win32::Graphics::DirectWrite::*;
    unsafe {
        let layout = &text.layout;
        let mut name_len = 0u32;
        layout
            .GetFontFamilyNameLength(0, &mut name_len, None)
            .ok()?;
        let mut name = vec![0u16; name_len as usize + 1];
        layout.GetFontFamilyName(0, &mut name, None).ok()?;
        let collection = cx
            .graphics
            .write
            .GetSystemFontCollection(false, DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC)
            .ok()?;
        let mut index = 0u32;
        let mut exists = windows_core::BOOL::default();
        collection
            .FindFamilyName(
                &windows_core::HSTRING::from_wide(&name[..name_len as usize]),
                &mut index,
                &mut exists,
            )
            .ok()?;
        if !exists.as_bool() {
            return None;
        }
        let mut weight = DWRITE_FONT_WEIGHT::default();
        let mut stretch = DWRITE_FONT_STRETCH::default();
        let mut style = DWRITE_FONT_STYLE::default();
        let mut size = 0f32;
        layout.GetFontWeight(0, &mut weight, None).ok()?;
        layout.GetFontStretch(0, &mut stretch, None).ok()?;
        layout.GetFontStyle(0, &mut style, None).ok()?;
        layout.GetFontSize(0, &mut size, None).ok()?;
        let font = collection
            .GetFontFamily(index)
            .ok()?
            .GetFirstMatchingFont(weight, stretch, style)
            .ok()?;
        let mut metrics = DWRITE_FONT_METRICS::default();
        font.GetMetrics(&mut metrics);
        Some(f64::from(metrics.capHeight) / f64::from(metrics.designUnitsPerEm) * f64::from(size))
    }
}

/// `lines` drawn from `y` at `x` in `ink`; where the next line goes.
fn put(cx: &Cx, (text, _): &(Option<Text>, usize), x: f64, y: f64, ink: D2D1_COLOR_F) -> f64 {
    let Some(text) = text else {
        return y;
    };
    let _ = text.draw(cx.context, x, y, ink);
    y + text.height
}

/// One line of `words` in `style`, its middle on `middle`, at most `width` wide; how wide it was drawn.
fn words(
    cx: &Cx,
    words: &str,
    style: Style,
    x: f64,
    middle: f64,
    width: f64,
    ink: D2D1_COLOR_F,
) -> f64 {
    match cx.fitted(words, style, width) {
        Some(text) => {
            let _ = text.draw(cx.context, x, middle - text.height / 2.0, ink);
            text.width
        }
        None => 0.0,
    }
}

/// Up to three open reminders, each with its ring to tick it off here (a title on two lines where there is room);
/// how many more; or all done.
fn reminders(cx: &Cx, body: Rect, page: &RemindersPage) {
    let open = page.open_items();
    if open.is_empty() {
        empty(cx, body, Kind::Reminders, "All done");
        return;
    }
    let tick = cx.px(TICK);
    let x = body.x + tick + cx.px(6.0);
    let line = cx
        .line("Ag", Style::RowBody)
        .map_or(cx.px(17.0), |t| t.height);
    let shown = open.len().min(MOST_ROWS);
    let more = crate::home::more(open.len(), shown);
    // The lines there are room for: a row each, and a second for a title while the others still fit.
    let room = ((body.h + cx.px(4.0)) / (line + cx.px(4.0))).floor() as usize;
    let mut spare = room.saturating_sub(shown + usize::from(more.is_some()));
    let mut y = body.y - cx.px(2.0);
    for item in open.iter().take(shown) {
        let most = if spare > 0 { 2 } else { 1 };
        let title = wrap(cx, &item.title, Style::RowBody, body.right() - x, most);
        spare -= title.1.saturating_sub(1);
        let middle = y + line / 2.0;
        let ring = Rect::around(body.x + tick / 2.0, middle, tick, tick);
        let lit = cx.hover(ring.grown(cx.px(4.0)), super::HOVER_RING);
        let _ = paint::ring(
            cx.context,
            ring.x + tick / 2.0,
            middle,
            tick / 2.0 - cx.px(0.75),
            cx.px(1.5),
            1.0,
            cx.white(0.55 + 0.45 * lit),
            cx.white(0.0),
        );
        cx.target(
            ring.grown(cx.px(4.0)),
            Action::Reminders(reminders::Ask::Done(item.id)),
        );
        y = put(cx, &title, x, y, cx.white(0.95)) + cx.px(4.0);
    }
    if let Some(more) = more {
        words(
            cx,
            &more,
            Style::Tiny,
            x,
            y + line / 2.0 - cx.px(2.0),
            body.w,
            quiet(cx),
        );
    }
}

/// How many came unseen, and the newest two.
fn notifications(cx: &Cx, body: Rect, page: &NotificationsPage) {
    let list = page.list.borrow();
    if !list.read() {
        empty(cx, body, Kind::Notifications, "Open to start reading them");
        return;
    }
    let items = list.items();
    if items.is_empty() {
        empty(cx, body, Kind::Notifications, "No notifications");
        return;
    }
    let unseen = list.unseen_count();
    let mut y = body.y - cx.px(2.0);
    if unseen > 0
        && let Some(text) = cx.line(&unseen.to_string(), Style::Tiny)
    {
        let h = cx.px(16.0);
        let w = (text.width + cx.px(10.0)).max(h);
        let mid = body.y - cx.px(BODY_TOP - CAPTION_ICON / 2.0);
        cx.pill(
            Rect::new(body.right() - w, mid - h / 2.0, w, h),
            h / 2.0,
            cx.rgba(crate::look::RED, 1.0),
        );
        let _ = text.draw(
            cx.context,
            body.right() - (w + text.width) / 2.0,
            mid - text.height / 2.0,
            cx.white(1.0),
        );
    }
    for item in items.iter().take(2) {
        let line = if item.body.is_empty() {
            item.app_name.as_str()
        } else {
            item.body.as_str()
        };
        let title = wrap(cx, &item.title, Style::Small, body.w, 2);
        let said = wrap(cx, line, Style::SmallQuiet, body.w, 2);
        let height: f64 = [&title, &said]
            .iter()
            .filter_map(|(text, _)| text.as_ref())
            .map(|text| text.height)
            .sum();
        if y + height > body.bottom() {
            break;
        }
        y = put(cx, &title, body.x, y, cx.white(0.95));
        y = put(cx, &said, body.x, y, quiet(cx)) + cx.px(7.0);
    }
}

/// Up to three plans, each its logo, the limit most used, its bar and its share.
fn usage(cx: &Cx, body: Rect, page: &UsagePage) {
    let rows = page.home_rows();
    if rows.is_empty() {
        empty(cx, body, Kind::Usage, "No usage read yet");
        return;
    }
    let row = cx.px(ROW + 10.0);
    let mut y = body.y;
    for (id, name, percent, critical) in rows.into_iter().take(MOST_ROWS) {
        let middle = y + cx.px(8.0);
        let mut x = body.x;
        if let Some(logo) = crate::usage::logo(&id) {
            let s = cx.px(CAPTION_ICON);
            cx.icon(logo, x, middle - s / 2.0, s, 1.0);
            x += s + cx.px(6.0);
        }
        let share = format!("{}%", percent.clamp(0.0, 100.0).round());
        let width = cx.line(&share, Style::Small).map_or(0.0, |t| t.width);
        words(
            cx,
            &name,
            Style::Small,
            x,
            middle,
            body.right() - x - width - cx.px(6.0),
            cx.white(0.95),
        );
        // Red on Glass a touch lighter, as the Usage page has it.
        let red = if cx.glass {
            [1.0, 0.588, 0.553]
        } else {
            crate::look::RED
        };
        if let Some(text) = cx.line(&share, Style::Small) {
            let ink = if critical {
                cx.rgba(red, 1.0)
            } else {
                cx.white(1.0)
            };
            let _ = text.draw(
                cx.context,
                body.right() - text.width,
                middle - text.height / 2.0,
                ink,
            );
        }
        let bar = Rect::new(body.x, middle + cx.px(9.0), body.w, cx.px(BAR));
        cx.pill(
            bar,
            bar.h / 2.0,
            cx.white(if cx.glass { 0.16 } else { 0.1 }),
        );
        let filled = (bar.w * percent.clamp(0.0, 100.0) / 100.0).round();
        if filled > 0.0 {
            let color = if critical {
                crate::look::RED
            } else {
                crate::usage::accent(&id)
            };
            cx.pill(
                Rect::new(bar.x, bar.y, filled.max(bar.h), bar.h),
                bar.h / 2.0,
                cx.rgba(color, 1.0),
            );
        }
        y += row;
    }
}

/// Today's time in apps, and the app most in front.
fn apps(cx: &Cx, body: Rect, page: &AppsPage) {
    let today = page.today(cx.now);
    let total: i64 = today.iter().map(|app| app.ms.max(0)).sum();
    if total <= 0 {
        empty(cx, body, Kind::Apps, "Nothing timed today");
        return;
    }
    let mut y = body.y - cx.px(6.0);
    if let Some(text) = cx.line(&crate::apps::hours_minutes(total), Style::Title) {
        let _ = text.draw(cx.context, body.x, y, cx.white(1.0));
        y += text.height;
    }
    if let Some(text) = cx.line("today", Style::Tiny) {
        let _ = text.draw(cx.context, body.x, y, quiet(cx));
        y += text.height + cx.px(8.0);
    }
    if let Some(top) = today.first() {
        if let Some(text) = cx.line("Most used", Style::Tiny) {
            let _ = text.draw(cx.context, body.x, y, quiet(cx));
            y += text.height;
        }
        let time = crate::apps::hours_minutes(top.ms);
        let width = cx.line(&time, Style::SmallQuiet).map_or(0.0, |t| t.width);
        let line = cx
            .line("Ag", Style::Small)
            .map_or(cx.px(16.0), |t| t.height);
        let middle = y + line / 2.0;
        words(
            cx,
            &top.name,
            Style::Small,
            body.x,
            middle,
            body.w - width - cx.px(6.0),
            cx.white(0.95),
        );
        words(
            cx,
            &time,
            Style::SmallQuiet,
            body.right() - width,
            middle,
            width + 1.0,
            quiet(cx),
        );
    }
}

/// The devices connected, each with its battery.
fn devices(cx: &Cx, body: Rect, page: &DevicesPage) {
    if page.devices.is_empty() {
        empty(cx, body, Kind::Devices, "None connected");
        return;
    }
    let row = cx.px(ROW + 6.0);
    let mut y = body.y - cx.px(4.0);
    for device in page.devices.iter().take(MOST_ROWS) {
        let middle = y + row / 2.0;
        let s = cx.px(CAPTION_ICON);
        cx.icon(device.icon, body.x, middle - s / 2.0, s, 0.85);
        let level = device
            .battery
            .map_or_else(|| "\u{2014}".to_owned(), |b| format!("{b}%"));
        let width = cx.line(&level, Style::Small).map_or(0.0, |t| t.width);
        let x = body.x + s + cx.px(6.0);
        words(
            cx,
            &device.name,
            Style::SmallQuiet,
            x,
            middle,
            body.right() - x - width - cx.px(6.0),
            cx.white(0.95),
        );
        let low = device.battery.is_some_and(|b| b <= 20);
        if let Some(text) = cx.line(&level, Style::Small) {
            let ink = if low {
                cx.rgba(crate::look::RED, 1.0)
            } else {
                cx.white(1.0)
            };
            let _ = text.draw(
                cx.context,
                body.right() - text.width,
                middle - text.height / 2.0,
                ink,
            );
        }
        y += row;
    }
}

/// The whole card is the timer (no caption): the ring with the time and the phase in it, its buttons under it, each
/// named under it, the stack centred in the card (GNOME's _focusCard).
fn timer(cx: &Cx, inner: Rect, page: &TimerPage, now_ms: i64) {
    use super::timer::Ask;
    use isle_core::pomodoro::Phase;
    let view = page
        .view
        .clone()
        .unwrap_or_else(|| crate::timer::idle_view(&page.config));
    let idle = view.phase == Phase::Idle;
    let remaining = crate::timer::remaining(&view, now_ms);
    let side = cx.px(RING);
    let line = cx.px(RING_LINE);
    let button = cx.px(TIMER_BUTTON);
    let rgb = super::timer::color(view.phase);
    let progress = if idle || view.duration_ms <= 0 {
        0.0
    } else {
        1.0 - remaining as f64 / view.duration_ms as f64
    };
    let verb = if view.running {
        "Pause"
    } else if idle {
        "Start"
    } else {
        "Resume"
    };
    let names: Vec<Option<Text>> = [verb, "Stop"]
        .iter()
        .map(|name| cx.line(name, Style::Tiny))
        .collect();
    let name_height = names[0].as_ref().map_or(0.0, |text| text.height);
    let stack = side + cx.px(TIMER_GAP) + button + cx.px(TIMER_NAME_GAP) + name_height;
    let rx = inner.middle().0;
    let top = (inner.y + (inner.h - stack) / 2.0).round();
    let ry = top + side / 2.0;
    let _ = paint::ring(
        cx.context,
        rx,
        ry,
        side / 2.0 - line / 2.0,
        line,
        progress,
        cx.rgba(rgb, 1.0),
        cx.rgba(rgb, RING_TRACK),
    );
    // The time alone in the ring, its digits' ink (their cap height) centred on its middle, not the layout box.
    if let Some(text) = cx.line(&crate::timer::clock(remaining), Style::TrackTitle) {
        let cap = cap_height(cx, &text).unwrap_or(text.height * 0.7);
        let _ = text.draw(
            cx.context,
            rx - text.width / 2.0,
            ry + cap / 2.0 - text.baseline,
            cx.white(1.0),
        );
    }
    let row = top + side + cx.px(TIMER_GAP);
    let shown = if idle { 1 } else { 2 };
    let apart = cx.px(TIMER_BUTTONS_APART);
    for (index, (name, action)) in names
        .into_iter()
        .zip([Ask::Toggle, Ask::Reset])
        .take(shown)
        .enumerate()
    {
        let mx = rx + (index as f64 - (shown - 1) as f64 / 2.0) * apart;
        let icon = match (index, view.running) {
            (1, _) => "isle-stop-symbolic",
            (_, true) => "isle-pause-symbolic",
            _ => "isle-play-symbolic",
        };
        cx.round_button(
            Rect::new((mx - button / 2.0).round(), row, button, button),
            icon,
            13.0,
            Action::Timer(action),
        );
        if let Some(text) = name {
            let _ = text.draw(
                cx.context,
                mx - text.width / 2.0,
                row + button + cx.px(TIMER_NAME_GAP),
                quiet(cx),
            );
        }
    }
}

/// Compact 2-line stat card used on the ultra-clean bottom live strip (Weather, USD/BTC, Media).
fn draw_mini_stat(cx: &Cx, card: Rect, pad: f64, label: &str, value: &str) {
    let x = (card.x + pad).round();
    let max_w = (card.w - 2.0 * pad).max(20.0);
    let top_y = (card.y + cx.px(6.0)).round();
    if let Some(lbl) = cx.fitted(label, Style::Tiny, max_w) {
        let _ = lbl.draw(cx.context, x, top_y, quiet(cx));
    }
    let val_y = (card.y + cx.px(22.0)).round();
    if let Some(val) = cx.fitted(value, Style::Small, max_w) {
        let _ = val.draw(cx.context, x, val_y, cx.white(1.0));
    }
}

/// Picks a smart PT-BR label for the active media source (YouTube/Video for browsers, Spotify/Music for audio apps).
fn smart_media_label(app: &str) -> &'static str {
    let low = app.to_lowercase();
    if low.contains("youtube") {
        "YouTube"
    } else if low.contains("chrome")
        || low.contains("edge")
        || low.contains("firefox")
        || low.contains("brave")
        || low.contains("opera")
        || low.contains("vivaldi")
    {
        "Vídeo · Navegador"
    } else if low.contains("spotify") {
        "Spotify"
    } else if low.contains("vlc") || low.contains("mpv") || low.contains("media player") {
        "Vídeo"
    } else {
        "Música"
    }
}
