// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! What the assistant does on the island's thread, for the AI: the actions on Isle's own pages and lists (the
//! timer, the music, to-dos, events, reminders), the sound, Windows' Settings pages, and the user's files and
//! folders opened as a double click opens them. Each says how it went, in a few words that go back to the AI. A
//! command the AI wants run is offered here too: Deny and Run, as an alert.

use isle_core::calendar::format_time;
use serde_json::Value;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    AssocIsDangerous, SHOpenFolderAndSelectItems, SHParseDisplayName, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetForegroundWindow, IsIconic, KillTimer, SW_RESTORE, SW_SHOWNORMAL, SetTimer,
    ShowWindow,
};
use windows::core::{HSTRING, PCWSTR, w};

use super::super::App;
use super::super::alert::{Alert, Lead};
use super::super::island::now_ms;
use super::super::pages::{Action, Kind};
use super::super::voice::Ask;
use super::{ACT, OFFER};
use crate::ai::files::{self, Places};
use crate::ai::{self};
use crate::calendar::{DAY_MS, MINUTE_MS};
use crate::desk::Outcome;
use crate::layout::State;

/// The alert a command on offer shows as (`agents::task_asks`).
const OFFER_ALERT: &str = "task-ask";
/// The alert that says Windows' own question waits on the taskbar: it shows while that does, this long at most.
const PROMPT_ALERT: &str = "assistant-prompt";
const PROMPT_ALERT_MS: u32 = 600_000;
/// The sound goes up or down by this much when no level is named.
const VOLUME_STEP: f64 = 0.1;

fn done(detail: impl Into<String>) -> Outcome {
    Outcome {
        ok: true,
        detail: detail.into(),
    }
}

fn failed(detail: impl Into<String>) -> Outcome {
    Outcome {
        ok: false,
        detail: detail.into(),
    }
}

/// `target` opened as Windows opens it (a web page in the browser, a Settings page, a file in its app); whether
/// Windows took it.
pub(super) fn open(target: &str) -> bool {
    // ShellExecute answers above 32 when it worked.
    let answer = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(target),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    answer.0 as usize > 32
}

/// Whether Windows itself counts files of `kind` (".chm") as dangerous to open, as its own warnings do.
fn dangerous(kind: &str) -> bool {
    unsafe { AssocIsDangerous(&HSTRING::from(kind)) }.as_bool()
}

/// File Explorer on `path`'s folder with it selected; whether Windows did.
fn reveal(path: &std::path::Path) -> bool {
    unsafe {
        let mut item: *mut ITEMIDLIST = std::ptr::null_mut();
        if SHParseDisplayName(&HSTRING::from(path.as_os_str()), None, &mut item, 0, None).is_err()
            || item.is_null()
        {
            return false;
        }
        let shown = SHOpenFolderAndSelectItems(item, None, 0).is_ok();
        CoTaskMemFree(Some(item.cast()));
        shown
    }
}

/// An id as AIs write it: a number, or "#7".
fn id_of(action: &Value) -> Option<u64> {
    let id = &action["id"];
    id.as_u64()
        .or_else(|| id.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64))
        .or_else(|| id.as_str()?.trim().trim_start_matches('#').parse().ok())
}

impl App {
    pub(in super::super) fn open_capture(&mut self) {
        if !open("ms-screenclip:") {
            self.post(Alert {
                key: "capture",
                title: "Could not open Snipping Tool".into(),
                subtitle: "Check that Snipping Tool is installed".into(),
                ..Alert::default()
            });
        }
    }

    /// The worker's word came with `what`: actions to run here (ACT), or a command to offer or withdraw (OFFER).
    pub(in super::super) fn assistant_asked(&mut self, what: usize) {
        match what {
            ACT => {
                let acts = self
                    .assistant
                    .shared
                    .lock()
                    .ok()
                    .and_then(|mut shared| shared.acts.take());
                let Some((actions, reply)) = acts else {
                    return;
                };
                let places = super::context::places();
                let outcomes: Vec<Outcome> = actions
                    .iter()
                    .map(|action| self.act_now(action, &places))
                    .collect();
                let _ = reply.send(outcomes);
            }
            OFFER => self.assistant_offer(),
            _ => {}
        }
    }

    /// The command on offer shows as an alert that asks (Deny, Run); with none on offer any more (its time ran
    /// out), the alert goes.
    fn assistant_offer(&mut self) {
        let offered = self
            .assistant
            .shared
            .lock()
            .ok()
            .and_then(|shared| shared.offer.as_ref().map(|offer| offer.command.clone()));
        let Some(command) = offered else {
            self.assistant_unoffer();
            // The command the island came to the front for has ended: the keys go back to the window that had
            // them, unless the field took them meanwhile.
            unsafe {
                let _ = KillTimer(Some(self.island.hwnd), super::PROMPT_TIMER);
            }
            self.assistant_prompt_gone();
            if std::mem::take(&mut self.assistant.fronted) && !self.island.voice.typing() {
                self.give_keys(true);
            }
            return;
        };
        // The assistant gives way to its question, which needs no keys.
        if self.island.state == State::Voice {
            self.assistant_close();
        }
        let glow = self.island.voice.glow();
        self.post(super::super::agents::task_asks(
            "assistant",
            &command.title,
            &command.line,
            false,
            glow,
            Action::Assistant(Ask::Deny),
            Action::Assistant(Ask::Run),
        ));
    }

    /// While a command the island came to the front for runs: Windows' question for an administrator's leave,
    /// asked by a program with no window of its own (winget starting an installer), waits as a minimised window
    /// on the taskbar, its shield blinking, and shows only once that window is brought up. The user pressed Run a
    /// moment ago and nothing has come in front since, so Isle brings it up as its taskbar button would; where
    /// Windows keeps it down, the island says where it waits, for as long as it does. (The window's class is
    /// Windows' own name for it, the same since Windows Vista; without it the shield blinks as before.)
    pub(super) fn assistant_prompt(&mut self) {
        let hwnd = self.island.hwnd;
        if !self.assistant.fronted {
            return;
        }
        let waiting = unsafe {
            FindWindowW(
                w!("$$$Secure UAP Dummy Window Class For Interim Dialog"),
                PCWSTR::null(),
            )
        }
        .ok()
        .filter(|prompt| !prompt.is_invalid());
        match waiting {
            Some(prompt) if !self.assistant.prompt_told => {
                let down = unsafe {
                    // Only from in front: with another window there, the user is at something else.
                    if GetForegroundWindow() == hwnd {
                        let _ = ShowWindow(prompt, SW_RESTORE);
                    }
                    IsIconic(prompt).as_bool()
                };
                if down {
                    self.assistant.prompt_told = true;
                    self.post(Alert {
                        key: PROMPT_ALERT,
                        lead: Lead::Icon("isle-warning-symbolic"),
                        title: "Windows asks for your permission".to_owned(),
                        subtitle: "Click the blinking shield on the taskbar".to_owned(),
                        tone: Some(crate::look::ORANGE),
                        millis: PROMPT_ALERT_MS,
                        ..Default::default()
                    });
                }
            }
            // Answered, or withdrawn: nothing waits any more.
            None if self.assistant.prompt_told => self.assistant_prompt_gone(),
            _ => {}
        }
        unsafe {
            SetTimer(Some(hwnd), super::PROMPT_TIMER, super::PROMPT_MS, None);
        }
    }

    /// Windows' question waits no more: the island's word about it goes.
    fn assistant_prompt_gone(&mut self) {
        self.assistant.prompt_told = false;
        if self.island.alerts.remove(PROMPT_ALERT, "") && self.island.state == State::Alert {
            self.alert_done();
        }
    }

    /// The offer's alert goes (answered elsewhere, stopped, or out of time).
    pub(super) fn assistant_unoffer(&mut self) {
        if self.island.alerts.remove(OFFER_ALERT, "assistant") && self.island.state == State::Alert
        {
            self.alert_done();
        }
    }

    /// Run or Deny was pressed on the offer.
    pub(super) fn assistant_answer_offer(&mut self, run: bool) {
        let offer = self
            .assistant
            .shared
            .lock()
            .ok()
            .and_then(|mut shared| shared.offer.take());
        if let Some(offer) = offer {
            // An installer that needs an administrator makes Windows ask (User Account Control). Windows shows
            // that in front only when the program asking was started by the one in front; else it waits unseen,
            // a shield blinking on the taskbar. The press was this window's, so it may come to the front while
            // the command runs; the keys go back as it ends (`assistant_offer`), or as the user takes up another
            // window.
            if run && offer.command.program == crate::desk::WINGET {
                self.assistant.fronted = self.front();
                if self.assistant.fronted {
                    unsafe {
                        SetTimer(
                            Some(self.island.hwnd),
                            super::PROMPT_TIMER,
                            super::PROMPT_MS,
                            None,
                        );
                    }
                }
            }
            let _ = offer.answer.send(run);
        }
    }

    /// The last answer's own actions, those not run and checked on the way (what waits for the island to close, or
    /// an answer out of steps): Isle's here, the desktop's on a thread of their own, so the island never waits.
    pub(super) fn run_actions(&mut self) {
        let actions = super::ACTIONS
            .lock()
            .map(|mut a| std::mem::take(&mut *a))
            .unwrap_or_default();
        if actions.is_empty() {
            return;
        }
        let places = super::context::places();
        let mut desk = Vec::new();
        for action in actions {
            let kind = action["type"].as_str().unwrap_or_default();
            // The Notifications page would take the answer's place: it opens once the answer was read.
            if kind == "notifications" && self.island.state == State::Voice {
                self.assistant.later.push(action);
            } else if ai::island_runs(&action) {
                let _ = self.act_now(&action, &places);
            } else {
                desk.push(action);
            }
        }
        if !desk.is_empty() {
            let _ = std::thread::Builder::new()
                .name("isle-assistant-desk".into())
                .spawn(move || {
                    for action in desk {
                        let _ = super::super::desk::act(&action);
                    }
                });
        }
    }

    /// The assistant closed: what waited for its answer to be read runs now.
    pub(super) fn run_later(&mut self) {
        let later = std::mem::take(&mut self.assistant.later);
        if later.is_empty() {
            return;
        }
        let places = super::context::places();
        for action in later {
            let _ = self.act_now(&action, &places);
        }
    }

    /// Runs one action of `ai::ACTIONS` (or `write`), and says how it went.
    fn act_now(&mut self, action: &Value, places: &Places) -> Outcome {
        let text = |key: &str| action[key].as_str().unwrap_or_default().trim().to_owned();
        match action["type"].as_str().unwrap_or_default() {
            "open_url" => {
                let url = text("url");
                let lower = url.to_ascii_lowercase();
                let web = ["https://", "http://", "mailto:"]
                    .iter()
                    .any(|scheme| lower.starts_with(scheme));
                if !web {
                    return failed("url must start with https://, http:// or mailto:");
                }
                if open(&url) {
                    done("opened in the browser")
                } else {
                    failed("Windows could not open it")
                }
            }
            "media" => {
                let command = match text("command").as_str() {
                    "play_pause" | "play" | "pause" => super::super::media::Command::PlayPause,
                    "next" => super::super::media::Command::Next,
                    "previous" => super::super::media::Command::Previous,
                    _ => return failed("command must be play_pause, next or previous"),
                };
                if self.island.music.playing.is_none() {
                    return failed("no player is open: nothing to play, pause or skip");
                }
                self.media.ask(command);
                done("")
            }
            "focus" => {
                let running = self.timer.view(now_ms()).running;
                let wanted = text("command") != "stop";
                if running != wanted {
                    self.timer.toggle(now_ms());
                    self.timer_changed();
                }
                done(if wanted {
                    "the focus timer runs"
                } else {
                    "the focus timer is stopped"
                })
            }
            "settings" => match ai::settings_page(&text("panel")) {
                Some(page) if open(&format!("ms-settings:{page}")) => done("Settings opened there"),
                Some(_) => failed("Windows could not open Settings"),
                None => failed("no such panel: use one of those in your instructions"),
            },
            "screenshot" => {
                if self.island.state == State::Voice {
                    self.assistant_close();
                }
                if open("ms-screenclip:") {
                    done("the screenshot tool is open")
                } else {
                    failed("Windows could not open its screenshot tool")
                }
            }
            "lock" => {
                if self.island.state == State::Voice {
                    self.assistant_close();
                }
                match unsafe { windows::Win32::System::Shutdown::LockWorkStation() } {
                    Ok(()) => done("locked"),
                    Err(_) => failed("Windows did not lock"),
                }
            }
            "add_task" => match self.todo_add(&text("text")) {
                Ok(id) => done(format!("added as [#{id}]")),
                Err(why) => failed(why),
            },
            "done_task" | "remove_task" => {
                let Some(id) = id_of(action) else {
                    return failed("id must be the number of a [#n] in what Isle knows");
                };
                let worked = if action["type"] == "done_task" {
                    self.todo_done(id)
                } else {
                    self.todo_remove(id)
                };
                if worked {
                    done("")
                } else {
                    failed(format!("there is no open to-do [#{id}]"))
                }
            }
            "add_event" => match self.calendar_add_on(&text("date"), &text("text")) {
                Ok(id) => {
                    let event = self
                        .island
                        .calendar
                        .own
                        .events()
                        .iter()
                        .find(|event| event.id == id)
                        .cloned();
                    let when = event
                        .as_ref()
                        .and_then(|event| event.start.clone())
                        .unwrap_or_else(|| "all day".into());
                    let mut note = format!("added as [#{id}] on {}, {when}", text("date"));
                    if let Some(ev) = event
                        && super::super::google_calendar::is_connected()
                    {
                        match super::super::google_calendar::create_event(
                            &self.settings,
                            &ev.title,
                            &ev.date,
                            ev.start.as_deref(),
                            ev.end.as_deref(),
                        ) {
                            Ok(_) => {
                                // Remove local duplicate since Google Calendar now owns the event, and refresh.
                                self.calendar_remove(id);
                                self.calendar.refresh();
                                note = format!(
                                    "created in Google Calendar on {}, {when} ({})",
                                    ev.date, ev.title
                                );
                            }
                            Err(err) => {
                                note.push_str(&format!(" (Google Calendar sync failed: {err})"));
                            }
                        }
                    }
                    done(note)
                }
                Err(why) => failed(why),
            },
            "remove_event" => match id_of(action) {
                Some(id) if self.calendar_remove(id) => done(""),
                Some(id) => failed(format!(
                    "there is no event [#{id}] of Isle's own (one from a Windows calendar cannot be removed here)"
                )),
                None => failed("id must be the number of a [#n] in what Isle knows"),
            },
            "remind" => {
                let minutes = action["minutes"].as_f64().unwrap_or(0.0);
                let words = text("text");
                if words.is_empty() {
                    return failed("text must say what to remind of");
                }
                if minutes <= 0.0 || !minutes.is_finite() {
                    return failed("minutes must be how many minutes from now, above 0");
                }
                let delay = (minutes * MINUTE_MS as f64).round() as i64;
                match self.remind(&words, delay) {
                    Some(id) => {
                        let due = super::super::calendar::now_wall() + delay;
                        let clock = format_time((due.rem_euclid(DAY_MS) / MINUTE_MS) as u32);
                        done(format!("set as [#{id}], due at {clock}"))
                    }
                    None => failed(format!(
                        "not set: a reminder is at most a week away, its text at most {} characters, and fifty \
                         may wait at once (for a date further off, add an event instead)",
                        crate::reminders::MAX_TEXT
                    )),
                }
            }
            "cancel_reminder" => match id_of(action) {
                Some(id) if self.reminder_cancel(id) => done(""),
                Some(id) => failed(format!("there is no reminder [#{id}]")),
                None => failed("id must be the number of a [#n] in what Isle knows"),
            },
            "volume" => self.act_volume(action),
            "open_folder" | "open_file" => {
                let folder = action["type"] == "open_folder";
                let path = match files::openable(&text("path"), places, dangerous) {
                    Ok(path) => path,
                    Err(why) => return failed(why),
                };
                if folder && !path.is_dir() {
                    return failed(
                        "that is a file: open it with open_file, or show it with reveal_file",
                    );
                }
                if open(&path.to_string_lossy()) {
                    done(format!("opened {}", files::shorten(&path, places)))
                } else {
                    failed("Windows has no app that opens it")
                }
            }
            // A program may be shown in its folder; only opening one is refused.
            "reveal_file" => match files::root(&text("path"), places) {
                Ok(path) if !path.exists() => {
                    failed(format!("{} does not exist", files::shorten(&path, places)))
                }
                Ok(path) if reveal(&path) => done(format!(
                    "shown in File Explorer: {}",
                    files::shorten(&path, places)
                )),
                Ok(_) => failed("File Explorer could not show it"),
                Err(why) => failed(why),
            },
            "notifications" => {
                self.open_on(Kind::Notifications);
                done("Isle's Notifications page is open")
            }
            "send_whatsapp" => self.act_send_whatsapp(action),
            "send_email" => self.act_send_email(action),
            "save_memory" => self.act_save_memory(action),
            "forget_memory" => self.act_forget_memory(action),
            "update_settings" => self.act_update_settings(action),
            "list_skills" => self.act_list_skills(),
            "read_skill" => self.act_read_skill(action),
            "create_skill" => self.act_create_skill(action),
            "create_folder" => self.act_create_folder(action, places),
            "write_file" => self.act_write_file(action, places),
            "kill_process" => self.act_kill_process(action),
            "run_powershell" => self.act_run_powershell(action),
            ai::WRITE => {
                let words = action["text"].as_str().unwrap_or_default();
                if words.trim().is_empty() {
                    return failed("text must hold the finished text");
                }
                super::super::field::set_clipboard(self.island.hwnd, words);
                done("copied to the clipboard: tell the user to paste it with Ctrl+V")
            }
            other => failed(format!(
                "Isle on Windows has no action called \u{201c}{other}\u{201d}."
            )),
        }
    }

    /// `send_whatsapp`: resolves a saved contact name or phone number and opens WhatsApp Desktop (fallback wa.me).
    fn act_send_whatsapp(&self, action: &Value) -> Outcome {
        let to = action["to"].as_str().unwrap_or_default().trim();
        let message = action["message"]
            .as_str()
            .or_else(|| action["text"].as_str())
            .unwrap_or_default()
            .trim();
        if to.is_empty() {
            return failed("to must name a contact or phone number");
        }
        let resolved = self
            .settings
            .contacts
            .iter()
            .find(|c| c.name.trim().eq_ignore_ascii_case(to))
            .map(|c| c.phone.as_str())
            .filter(|p| !p.trim().is_empty())
            .unwrap_or(to);
        let mut digits: String = resolved.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.len() == 10 || digits.len() == 11 {
            digits.insert_str(0, "55");
        }
        if digits.len() < 8 {
            return failed(format!(
                "no WhatsApp number found for \u{201c}{to}\u{201d}; add it in Settings → WhatsApp & Email"
            ));
        }
        let encoded = super::web_search::url_encode(message);
        let desktop_uri = format!("whatsapp://send?phone={digits}&text={encoded}");
        let web_uri = format!("https://wa.me/{digits}?text={encoded}");
        if open(&desktop_uri) || open(&web_uri) {
            done(format!(
                "opened WhatsApp chat for {to} with the message ready to send"
            ))
        } else {
            failed("could not open WhatsApp")
        }
    }

    /// `send_email`: resolves a saved contact name or email address; sends via SMTP if configured, else opens mailto:.
    fn act_send_email(&self, action: &Value) -> Outcome {
        let to = action["to"].as_str().unwrap_or_default().trim();
        let subject = action["subject"].as_str().unwrap_or_default().trim();
        let body = action["body"]
            .as_str()
            .or_else(|| action["message"].as_str())
            .or_else(|| action["text"].as_str())
            .unwrap_or_default()
            .trim();
        if to.is_empty() {
            return failed("to must name a contact or email address");
        }
        let addr = self
            .settings
            .contacts
            .iter()
            .find(|c| c.name.trim().eq_ignore_ascii_case(to))
            .map(|c| c.email.trim().to_owned())
            .filter(|e| e.contains('@'))
            .unwrap_or_else(|| to.to_owned());
        if !addr.contains('@') {
            return failed(format!(
                "no email address found for \u{201c}{to}\u{201d}; add it in Settings → WhatsApp & Email"
            ));
        }

        let from = self.settings.email_from.trim();
        let pass = self.settings.email_app_password.trim();
        let host = if self.settings.email_smtp_host.trim().is_empty() {
            "smtp.gmail.com"
        } else {
            self.settings.email_smtp_host.trim()
        };

        if !from.is_empty() && !pass.is_empty() {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let script = r#"
$ErrorActionPreference = 'Stop'
$msg = New-Object System.Net.Mail.MailMessage
$msg.From = $env:ISLE_MAIL_FROM
$msg.To.Add($env:ISLE_MAIL_TO)
$msg.Subject = $env:ISLE_MAIL_SUBJECT
$msg.Body = $env:ISLE_MAIL_BODY
$smtp = New-Object System.Net.Mail.SmtpClient($env:ISLE_MAIL_HOST, 587)
$smtp.EnableSsl = $true
$smtp.Credentials = New-Object System.Net.NetworkCredential($env:ISLE_MAIL_FROM, $env:ISLE_MAIL_PASS)
$smtp.Send($msg)
"#;
            let out = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    script,
                ])
                .env("ISLE_MAIL_FROM", from)
                .env("ISLE_MAIL_PASS", pass)
                .env("ISLE_MAIL_HOST", host)
                .env("ISLE_MAIL_TO", &addr)
                .env("ISLE_MAIL_SUBJECT", subject)
                .env("ISLE_MAIL_BODY", body)
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            return match out {
                Ok(res) if res.status.success() => done(format!("email sent to {to} ({addr})")),
                Ok(res) => {
                    let err = String::from_utf8_lossy(&res.stderr);
                    failed(format!(
                        "SMTP failed: {}",
                        err.lines().next().unwrap_or("unknown error")
                    ))
                }
                Err(e) => failed(format!("could not launch mailer: {e}")),
            };
        }

        let mailto = format!(
            "mailto:{addr}?subject={}&body={}",
            super::web_search::url_encode(subject).replace('+', "%20"),
            super::web_search::url_encode(body).replace('+', "%20"),
        );
        if open(&mailto) {
            done(format!("opened email draft to {to} ({addr})"))
        } else {
            failed("could not open default email app")
        }
    }

    /// `save_memory`: permanently stores a learned rule/fact in Settings (`learned_memories`) and `%APPDATA%\Isle\memory.md`.
    fn act_save_memory(&mut self, action: &Value) -> Outcome {
        let fact = action["fact"]
            .as_str()
            .or_else(|| action["text"].as_str())
            .unwrap_or_default()
            .trim();
        if fact.is_empty() {
            return failed("save_memory requires a non-empty fact");
        }
        let mut next = self.settings.clone();
        if !next
            .learned_memories
            .iter()
            .any(|m| m.trim().eq_ignore_ascii_case(fact))
        {
            next.learned_memories.push(fact.to_owned());
            if next.learned_memories.len() > 80 {
                let excess = next.learned_memories.len() - 80;
                next.learned_memories.drain(0..excess);
            }
        }
        let md_path = super::super::paths::roaming().join("memory.md");
        let md_body = next
            .learned_memories
            .iter()
            .map(|m| format!("- {m}"))
            .collect::<Vec<_>>()
            .join("\n");
        let _ = std::fs::write(&md_path, format!("# Memória do Assistente\n\n{md_body}\n"));
        self.adopt(next);
        done(format!("saved to permanent memory: {fact}"))
    }

    /// `forget_memory`: removes learned memories containing `query`.
    fn act_forget_memory(&mut self, action: &Value) -> Outcome {
        let q = action["query"]
            .as_str()
            .or_else(|| action["fact"].as_str())
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if q.is_empty() {
            return failed("forget_memory requires a query");
        }
        let mut next = self.settings.clone();
        let before = next.learned_memories.len();
        next.learned_memories
            .retain(|m| !m.to_lowercase().contains(&q));
        let removed = before - next.learned_memories.len();
        if removed == 0 {
            return failed(format!("no saved memory matched \u{201c}{q}\u{201d}"));
        }
        self.adopt(next);
        done(format!("removed {removed} saved memory item(s)"))
    }

    /// `update_settings`: updates Isle's own appearance, voice, name, morning routine or Home widgets live by voice.
    fn act_update_settings(&mut self, action: &Value) -> Outcome {
        let mut next = self.settings.clone();
        let mut changed = Vec::new();
        if let Some(color) = action["bot_color"].as_str().map(str::trim)
            && !color.is_empty()
        {
            let mapped = match color.to_lowercase().as_str() {
                "amarelo" | "laranja" | "coral" | "vermelho" | "orange" | "yellow" => "coral",
                "azul" | "cobalto" | "blue" | "cobalt" => "cobalt",
                "roxo" | "violeta" | "lilas" | "lilás" | "purple" | "violet" => "violet",
                "verde" | "menta" | "green" | "mint" => "mint",
                "branco" | "classico" | "clássico" | "white" | "cloud" => "cloud",
                _ => color,
            };
            next.bot_color = mapped.to_owned();
            changed.push(format!("cor={mapped}"));
        }
        if let Some(name) = action["assistant_name"].as_str().map(str::trim)
            && !name.is_empty()
        {
            next.assistant_name = name.to_owned();
            changed.push(format!("nome={name}"));
        }
        if let Some(pers) = action["assistant_personality"].as_str().map(str::trim)
            && !pers.is_empty()
        {
            next.assistant_personality = pers.to_owned();
            changed.push(format!("personalidade={pers}"));
        }
        if let Some(voice) = action["voice_tts_voice"].as_str().map(str::trim)
            && !voice.is_empty()
        {
            next.voice_tts_voice = voice.to_owned();
            changed.push(format!("voz={voice}"));
        }
        if let Some(city) = action["weather_city"].as_str() {
            next.weather_city = city.trim().to_owned();
            changed.push(format!("cidade={}", next.weather_city));
        }
        if let Some(ox) = action["island_offset_x"].as_i64() {
            next.island_offset_x = (ox as i32).clamp(-600, 600);
            changed.push(format!("posicao_x={}", next.island_offset_x));
        }
        if let Some(arr) = action["morning_routine"].as_array() {
            next.morning_routine = arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_owned()))
                .filter(|s| !s.is_empty())
                .collect();
            changed.push("rotina_bom_dia".into());
        }
        for (key, field) in [
            ("home_show_meeting", &mut next.home_show_meeting),
            ("home_show_reminders", &mut next.home_show_reminders),
            ("home_show_notifications", &mut next.home_show_notifications),
            ("home_show_weather", &mut next.home_show_weather),
            ("home_show_finance", &mut next.home_show_finance),
            ("home_show_media", &mut next.home_show_media),
            ("voice_compact_bar", &mut next.voice_compact_bar),
        ] {
            if let Some(b) = action[key].as_bool() {
                *field = b;
                changed.push(format!("{key}={b}"));
            }
        }
        if changed.is_empty() {
            return failed("no supported setting field was provided");
        }
        self.adopt(next);
        done(format!("updated settings live: {}", changed.join(", ")))
    }

    /// Discovers installed skills from `%APPDATA%\Isle\skills` and `%USERPROFILE%\.agents\skills`.
    fn skill_roots() -> Vec<std::path::PathBuf> {
        let mut roots = Vec::new();
        roots.push(super::super::paths::roaming().join("skills"));
        if let Ok(home) = std::env::var("USERPROFILE") {
            roots.push(
                std::path::PathBuf::from(home)
                    .join(".agents")
                    .join("skills"),
            );
        }
        roots
    }

    fn act_list_skills(&self) -> Outcome {
        let mut found = Vec::new();
        for root in Self::skill_roots() {
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() && path.join("SKILL.md").exists() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if !self.settings.enabled_skills.is_empty()
                            && !self
                                .settings
                                .enabled_skills
                                .iter()
                                .any(|s| s.eq_ignore_ascii_case(&name))
                        {
                            continue;
                        }
                        if !found.contains(&name) {
                            found.push(name);
                        }
                    }
                }
            }
        }
        found.sort();
        if found.is_empty() {
            done("no skills installed yet; you can create one with create_skill")
        } else {
            let preview: Vec<String> = found.iter().take(120).cloned().collect();
            done(format!(
                "{} skills available (use read_skill {{name}} to load): {}",
                found.len(),
                preview.join(", ")
            ))
        }
    }

    fn act_read_skill(&self, action: &Value) -> Outcome {
        let wanted = action["name"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if wanted.is_empty() {
            return failed("read_skill requires a skill name");
        }
        for root in Self::skill_roots() {
            let direct = root.join(&wanted).join("SKILL.md");
            if direct.exists()
                && let Ok(content) = std::fs::read_to_string(&direct)
            {
                let snippet: String = content.chars().take(7000).collect();
                return done(format!("SKILL {wanted}:\n{snippet}"));
            }
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_lowercase();
                    if name.contains(&wanted) {
                        let p = entry.path().join("SKILL.md");
                        if p.exists()
                            && let Ok(content) = std::fs::read_to_string(&p)
                        {
                            let snippet: String = content.chars().take(7000).collect();
                            return done(format!("SKILL {name}:\n{snippet}"));
                        }
                    }
                }
            }
        }
        failed(format!(
            "skill \u{201c}{wanted}\u{201d} not found; call list_skills or create_skill"
        ))
    }

    fn act_create_skill(&mut self, action: &Value) -> Outcome {
        let raw_name = action["name"].as_str().unwrap_or_default().trim();
        let desc = action["description"].as_str().unwrap_or_default().trim();
        let body = action["instructions"]
            .as_str()
            .or_else(|| action["content"].as_str())
            .unwrap_or_default()
            .trim();
        let slug: String = raw_name
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .trim_matches('-')
            .to_owned();
        if slug.is_empty() || body.is_empty() {
            return failed("create_skill requires name and instructions");
        }
        let dir = super::super::paths::roaming().join("skills").join(&slug);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return failed(format!("could not create skill folder: {e}"));
        }
        let desc_clean = if desc.is_empty() { raw_name } else { desc };
        let md = format!("---\nname: {slug}\ndescription: {desc_clean}\n---\n\n{body}\n");
        if let Err(e) = std::fs::write(dir.join("SKILL.md"), md) {
            return failed(format!("could not write SKILL.md: {e}"));
        }
        if !self.settings.enabled_skills.is_empty()
            && !self
                .settings
                .enabled_skills
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&slug))
        {
            let mut next = self.settings.clone();
            next.enabled_skills.push(slug.clone());
            self.adopt(next);
        }
        done(format!(
            "created/updated skill \u{201c}{slug}\u{201d} in Isle skills"
        ))
    }

    fn act_create_folder(&self, action: &Value, places: &Places) -> Outcome {
        let raw = action["path"].as_str().unwrap_or_default().trim();
        if raw.is_empty() {
            return failed("create_folder requires path");
        }
        let path = match files::root(raw, places) {
            Ok(p) => p,
            Err(_) => std::path::PathBuf::from(raw),
        };
        match std::fs::create_dir_all(&path) {
            Ok(()) => done(format!("created folder {}", path.display())),
            Err(e) => failed(format!("could not create folder: {e}")),
        }
    }

    fn act_write_file(&self, action: &Value, places: &Places) -> Outcome {
        let raw = action["path"].as_str().unwrap_or_default().trim();
        let content = action["content"].as_str().unwrap_or_default();
        if raw.is_empty() {
            return failed("write_file requires path");
        }
        let path = match files::root(raw, places) {
            Ok(p) => p,
            Err(_) => std::path::PathBuf::from(raw),
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(&path, content) {
            Ok(()) => done(format!(
                "wrote {} bytes to {}",
                content.len(),
                path.display()
            )),
            Err(e) => failed(format!("could not write file: {e}")),
        }
    }

    fn act_kill_process(&self, action: &Value) -> Outcome {
        if !self.settings.auto_powershell {
            return failed("automation mode is off; enable it in Isle Studio → Cérebro & Skills");
        }
        let name = action["name"]
            .as_str()
            .or_else(|| action["app"].as_str())
            .unwrap_or_default()
            .trim()
            .trim_end_matches(".exe");
        if name.is_empty() {
            return failed("kill_process requires process name");
        }
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = format!(
            "$p = Get-Process -ErrorAction SilentlyContinue | Where-Object {{ $_.ProcessName -like '*{0}*' }}; \
             if (-not $p) {{ Write-Output 'NOT_FOUND'; exit 1 }}; \
             $p | Stop-Process -Force -ErrorAction SilentlyContinue; \
             Write-Output ('STOPPED ' + ($p.Count))",
            name.replace('\'', "")
        );
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(res) if res.status.success() => done(format!("terminated process matching {name}")),
            Ok(res) => {
                let msg = String::from_utf8_lossy(&res.stdout).trim().to_owned();
                failed(format!("could not terminate {name}: {msg}"))
            }
            Err(e) => failed(format!("failed to run Stop-Process: {e}")),
        }
    }

    fn act_run_powershell(&self, action: &Value) -> Outcome {
        if !self.settings.auto_powershell {
            return failed("automation mode is off; enable it in Isle Studio → Cérebro & Skills");
        }
        let cmd = action["command"].as_str().unwrap_or_default().trim();
        if cmd.is_empty() {
            return failed("run_powershell requires command");
        }
        let low = cmd.to_lowercase();
        if low.contains("format-volume")
            || low.contains("clear-disk")
            || low.contains("remove-item c:\\")
            || low.contains("rm -rf /")
        {
            return failed("blocked destructive disk command for safety");
        }
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", cmd])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(res) => {
                let stdout = String::from_utf8_lossy(&res.stdout);
                let stderr = String::from_utf8_lossy(&res.stderr);
                let combined = if stderr.trim().is_empty() {
                    stdout.trim().to_owned()
                } else {
                    format!("{}\nSTDERR: {}", stdout.trim(), stderr.trim())
                };
                let snippet: String = combined.chars().take(2500).collect();
                if res.status.success() {
                    if snippet.is_empty() {
                        done("PowerShell command succeeded (no output)")
                    } else {
                        done(snippet)
                    }
                } else {
                    failed(format!("PowerShell failed: {snippet}"))
                }
            }
            Err(e) => failed(format!("could not launch PowerShell: {e}")),
        }
    }

    /// `volume`: a level (0 to 100), or up, down, mute, unmute.
    fn act_volume(&mut self, action: &Value) -> Outcome {
        use super::super::audio;
        let Some(now) = audio::volume() else {
            return failed("this computer has no sound output now");
        };
        let level = action["level"].as_f64().or_else(|| {
            action["level"]
                .as_str()?
                .trim()
                .trim_end_matches('%')
                .parse()
                .ok()
        });
        match (level, action["command"].as_str().unwrap_or_default()) {
            (Some(level), _) if (0.0..=100.0).contains(&level) => audio::set_level(level / 100.0),
            (Some(_), _) => return failed("level must be from 0 to 100"),
            (None, "up") => audio::set_level((now.level + VOLUME_STEP).min(1.0)),
            (None, "down") => audio::set_level((now.level - VOLUME_STEP).max(0.0)),
            (None, "mute") => audio::set_muted(true),
            (None, "unmute") => audio::set_muted(false),
            _ => return failed("give a level from 0 to 100, or command up, down, mute or unmute"),
        }
        match audio::volume() {
            Some(after) => done(format!(
                "the sound is at {}%{}",
                (after.level * 100.0).round(),
                if after.muted { ", muted" } else { "" }
            )),
            None => done(""),
        }
    }
}
