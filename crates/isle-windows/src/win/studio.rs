// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian & contributors

//! Built-in visual Configuration Center ("Isle Studio") served locally over `127.0.0.1`
//! with a per-session random token and opened as a clean Edge App window (`msedge --app=...`).
//! Lets the user configure AI APIs, custom name, user name, voice/TTS, contacts, WhatsApp/Email,
//! Google Calendar (with live link validation & OAuth), code editors and appearance without touching JSON.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::settings::Settings;

/// Posted to the island window whenever the user saves settings in Isle Studio.
pub const MESSAGE: u32 = WM_APP + 61;

const HTML: &str = include_str!("studio.html");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct State {
    port: u16,
    token: String,
    pending: Arc<Mutex<Option<Settings>>>,
    tts_text: Arc<Mutex<Option<String>>>,
    action: Arc<Mutex<Option<Action>>>,
}

#[derive(Debug, Clone, Copy)]
pub enum Action {
    CheckUpdates,
    ClassicSettings,
}

static SERVER: OnceLock<State> = OnceLock::new();

/// Ensures the local studio HTTP server is running and opens it in an Edge App window (or default browser).
pub fn open(hwnd: HWND, settings_path: PathBuf) {
    let state = SERVER.get_or_init(|| start_server(hwnd, settings_path));
    let url = format!("http://127.0.0.1:{}/?token={}", state.port, state.token);
    launch_app_window(&url);
}

/// Drains a newly saved `Settings` snapshot on the island thread.
pub fn take_pending() -> Option<Settings> {
    SERVER
        .get()
        .and_then(|s| s.pending.lock().ok())
        .and_then(|mut slot| slot.take())
}

/// Drains a pending "Test voice" request on the island thread.
pub fn take_tts_test() -> Option<String> {
    SERVER
        .get()
        .and_then(|s| s.tts_text.lock().ok())
        .and_then(|mut slot| slot.take())
}

/// Drains a pending UI action (check updates / open classic settings) on the island thread.
pub fn take_action() -> Option<Action> {
    SERVER
        .get()
        .and_then(|s| s.action.lock().ok())
        .and_then(|mut slot| slot.take())
}

fn start_server(hwnd: HWND, settings_path: PathBuf) -> State {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind studio loopback");
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    let token = random_token();
    let pending = Arc::new(Mutex::new(None));
    let tts_text = Arc::new(Mutex::new(None));
    let action = Arc::new(Mutex::new(None));
    let hwnd_raw = hwnd.0 as isize;

    let t_token = token.clone();
    let t_path = settings_path.clone();
    let t_pending = pending.clone();
    let t_tts = tts_text.clone();
    let t_action = action.clone();
    let _ = std::thread::Builder::new()
        .name("isle-studio".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let tok = t_token.clone();
                let path = t_path.clone();
                let pend = t_pending.clone();
                let tts = t_tts.clone();
                let act = t_action.clone();
                let _ = std::thread::Builder::new()
                    .name("isle-studio-req".into())
                    .spawn(move || handle(stream, &tok, &path, hwnd_raw, &pend, &tts, &act));
            }
        });

    State {
        port,
        token,
        pending,
        tts_text,
        action,
    }
}

fn launch_app_window(url: &str) {
    // Prefer Microsoft Edge in clean `--app=` mode (pre-installed on every Windows 11) so it feels like a native app window.
    let edge_paths = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ];
    for edge in edge_paths {
        if std::path::Path::new(edge).is_file()
            && Command::new(edge)
                .args([
                    &format!("--app={url}"),
                    "--window-size=980,720",
                    "--disable-extensions",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .is_ok()
        {
            return;
        }
    }
    super::assistant::open_url_direct(url);
}

fn handle(
    mut stream: TcpStream,
    token: &str,
    settings_path: &PathBuf,
    hwnd_raw: isize,
    pending: &Arc<Mutex<Option<Settings>>>,
    tts_text: &Arc<Mutex<Option<String>>>,
    action: &Arc<Mutex<Option<Action>>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Some((method, target, hdr_token, body)) = read_http(&mut stream) else {
        return;
    };
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));

    // Serve the HTML UI (token verified in query string).
    if method == "GET" && path == "/" {
        let q_tok = query
            .split('&')
            .find_map(|p| p.strip_prefix("token="))
            .unwrap_or("");
        if !const_eq(q_tok, token) {
            write_response(&mut stream, "403 Forbidden", "text/plain", b"Forbidden");
            return;
        }
        write_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            HTML.as_bytes(),
        );
        return;
    }

    // All /api/* endpoints require the session token header.
    if !const_eq(&hdr_token, token) {
        write_json(
            &mut stream,
            "403 Forbidden",
            &json!({"ok": false, "message": "Unauthorized"}),
        );
        return;
    }

    match (method.as_str(), path) {
        ("GET", "/api/settings") => {
            let settings = std::fs::read_to_string(settings_path)
                .map(|t| Settings::parse(&t))
                .unwrap_or_default();
            let resp = json!({
                "ok": true,
                "settings": settings,
                "google_connected": super::google_calendar::is_connected(),
                "starts_with_windows": super::tray::starts_with_windows(),
                "version": env!("CARGO_PKG_VERSION"),
            });
            write_json(&mut stream, "200 OK", &resp);
        }
        ("POST", "/api/autostart") => {
            let v: Value = serde_json::from_str(&body).unwrap_or_default();
            let on = v["on"].as_bool().unwrap_or(false);
            super::tray::set_starts_with_windows(on);
            let actual = super::tray::starts_with_windows();
            write_json(
                &mut stream,
                "200 OK",
                &json!({"ok": true, "starts_with_windows": actual}),
            );
        }
        ("POST", "/api/check-updates") => {
            if let Ok(mut slot) = action.lock() {
                *slot = Some(Action::CheckUpdates);
            }
            notify_island(hwnd_raw);
            write_json(
                &mut stream,
                "200 OK",
                &json!({"ok": true, "message": "Procurando novas versões no GitHub (LaGiGa/isle)…"}),
            );
        }
        ("POST", "/api/classic-settings") => {
            if let Ok(mut slot) = action.lock() {
                *slot = Some(Action::ClassicSettings);
            }
            notify_island(hwnd_raw);
            write_json(&mut stream, "200 OK", &json!({"ok": true}));
        }
        ("POST", "/api/settings") => {
            let parsed = Settings::parse(&body);
            let _ = parsed.save(settings_path);
            if let Ok(mut slot) = pending.lock() {
                *slot = Some(parsed);
            }
            notify_island(hwnd_raw);
            write_json(&mut stream, "200 OK", &json!({"ok": true}));
        }
        ("POST", "/api/test-api") => {
            let v: Value = serde_json::from_str(&body).unwrap_or_default();
            let url = v["url"].as_str().unwrap_or("").trim();
            let key = v["key"].as_str().unwrap_or("").trim();
            let model = v["model"].as_str().unwrap_or("").trim();
            let res = test_api_connection(url, key, model);
            write_json(&mut stream, "200 OK", &res);
        }
        ("POST", "/api/test-tts") => {
            let settings = std::fs::read_to_string(settings_path)
                .map(|t| Settings::parse(&t))
                .unwrap_or_default();
            let user = if settings.user_name.trim().is_empty() {
                String::new()
            } else {
                format!(", {}", settings.user_name.trim())
            };
            let phrase = format!(
                "Olá{user}! Eu sou {}, seu assistente virtual no Windows. Tudo pronto por aqui!",
                settings.assistant_display_name()
            );
            if let Ok(mut slot) = tts_text.lock() {
                *slot = Some(phrase);
            }
            notify_island(hwnd_raw);
            write_json(&mut stream, "200 OK", &json!({"ok": true}));
        }
        ("POST", "/api/test-ics") => {
            let v: Value = serde_json::from_str(&body).unwrap_or_default();
            let url = v["url"].as_str().unwrap_or("").trim();
            let res = test_ics_url(url);
            write_json(&mut stream, "200 OK", &res);
        }
        ("POST", "/api/google-oauth") => {
            if super::google_calendar::is_connected() {
                super::google_calendar::disconnect();
                notify_calendar(hwnd_raw);
                write_json(
                    &mut stream,
                    "200 OK",
                    &json!({"ok": true, "connected": false, "message": "Google Agenda desconectado."}),
                );
            } else {
                let settings = std::fs::read_to_string(settings_path)
                    .map(|t| Settings::parse(&t))
                    .unwrap_or_default();
                let cid = settings.google_calendar_client_id.trim().to_owned();
                let csec = settings.google_calendar_client_secret.trim().to_owned();
                if cid.is_empty() {
                    write_json(
                        &mut stream,
                        "200 OK",
                        &json!({"ok": false, "message": "Preencha o Google Client ID acima antes de conectar."}),
                    );
                } else {
                    super::google_calendar::start_oauth(cid, csec, move |_| {
                        notify_calendar(hwnd_raw);
                    });
                    write_json(
                        &mut stream,
                        "200 OK",
                        &json!({"ok": true, "message": "Navegador aberto! Autorize sua conta Google e sua agenda sincronizará automaticamente."}),
                    );
                }
            }
        }
        _ => write_response(&mut stream, "404 Not Found", "text/plain", b"Not Found"),
    }
}

fn test_api_connection(url: &str, key: &str, model: &str) -> Value {
    let base = url.trim_end_matches('/');
    if base.is_empty() || model.is_empty() {
        return json!({"ok": false, "message": "Preencha a URL da API e o Modelo."});
    }
    let endpoint = if base.ends_with("/chat/completions") {
        base.to_owned()
    } else {
        format!("{base}/chat/completions")
    };
    let payload = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Responda apenas: OK"}],
        "max_tokens": 12
    });
    let start = Instant::now();
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut req = agent
        .post(&endpoint)
        .header("Content-Type", "application/json");
    if !key.is_empty() {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }
    match req.send_json(&payload) {
        Ok(mut resp) => {
            let status = resp.status().as_u16();
            let ms = start.elapsed().as_millis();
            let text = resp.body_mut().read_to_string().unwrap_or_default();
            if (200..300).contains(&status) {
                json!({"ok": true, "message": format!("Conectado! Modelo {model} respondeu em {ms} ms.")})
            } else {
                let err_msg = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| text.chars().take(160).collect());
                json!({"ok": false, "message": format!("HTTP {status}: {err_msg}")})
            }
        }
        Err(e) => json!({"ok": false, "message": format!("Falha de rede: {e}")}),
    }
}

fn test_ics_url(url: &str) -> Value {
    if url.is_empty() {
        return json!({"ok": false, "message": "Cole o link secreto iCal (.ics) acima."});
    }
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(12)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    match agent.get(url).call() {
        Ok(mut resp) => {
            let status = resp.status().as_u16();
            if status == 404 && url.contains("/public/basic.ics") {
                return json!({
                    "ok": false,
                    "warn": true,
                    "message": "⚠️ Erro 404: você colou o link PÚBLICO (/public/basic.ics). Em agendas privadas do Google, copie o 'Endereço secreto em formato iCal' (/private-.../basic.ics)."
                });
            }
            if !(200..300).contains(&status) {
                return json!({"ok": false, "message": format!("Erro HTTP {status} ao acessar o link.")});
            }
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            let count = body.matches("BEGIN:VEVENT").count();
            if body.contains("BEGIN:VCALENDAR") {
                json!({"ok": true, "message": format!("✅ Link válido! {count} eventos encontrados na sua agenda.")})
            } else {
                json!({"ok": false, "message": "O link respondeu, mas não parece ser um arquivo iCal (.ics) válido."})
            }
        }
        Err(e) => json!({"ok": false, "message": format!("Não foi possível acessar o link: {e}")}),
    }
}

fn notify_island(hwnd_raw: isize) {
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut _)),
            MESSAGE,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn notify_calendar(hwnd_raw: isize) {
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut _)),
            super::calendar::MESSAGE,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn read_http(stream: &mut TcpStream) -> Option<(String, String, String, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut content_len = 0usize;
    let mut token = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("x-isle-token") {
                token = v.trim().to_owned();
            }
        }
    }
    if content_len > 256 * 1024 {
        return None;
    }
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..(header_end + content_len).min(buf.len())])
        .into_owned();
    Some((method, target, token, body))
}

fn write_json(stream: &mut TcpStream, status: &str, value: &Value) {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_response(stream, status, "application/json; charset=utf-8", &body);
}

fn write_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn const_eq(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn random_token() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let digest = md5::compute(format!("{nanos}-{pid}-isle-studio"));
    format!("{digest:x}")
}
