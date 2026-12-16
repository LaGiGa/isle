// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Speaking to the assistant: its talk shortcut opens it listening, Windows' own speech recognition
//! (Windows.Media.SpeechRecognition, dictation in Windows' language or the one Isle's words are in) turns what is
//! said into words on a thread of its own, and those words are asked as if typed. It stops by itself after a
//! moment of silence; the shortcut pressed again while it listens stops it.

use std::sync::{Arc, Mutex};

use windows::Foundation::TimeSpan;
use windows::Globalization::Language;
use windows::Media::SpeechRecognition::{
    SpeechRecognitionResult, SpeechRecognitionResultStatus, SpeechRecognizer,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows::core::HSTRING;
use windows_future::IAsyncOperation;

use super::super::App;
use crate::layout::State;
use crate::voice::{Phase, Report};

/// The talk shortcut's hot key id (the assistant's own is `HOTKEY`).
pub const TALK_HOTKEY: usize = 0x1516;
/// What was heard is ready.
pub const MESSAGE: u32 = WM_APP + 43;

/// How long a pause ends what is said, and how long it waits for a first word.
const END_SILENCE: i64 = 1_200 * 10_000;
const FIRST_SILENCE: i64 = 7_000 * 10_000;

/// What listening came to.
#[derive(Debug, Clone, PartialEq)]
pub enum Heard {
    Words(String),
    Nothing,
    /// Windows' "Online speech recognition" is off (dictation needs it).
    Privacy,
    /// No microphone, or apps may not use it.
    Microphone,
    /// Windows has no speech recognition for the language.
    Language,
    Failed,
}

/// Listening now: the request Windows works on, so it can be stopped.
#[derive(Default)]
pub struct Listening {
    operation: Mutex<Option<IAsyncOperation<SpeechRecognitionResult>>>,
    heard: Mutex<Option<Heard>>,
}

// Windows' errors, as HRESULTs.
const SPERR_SPEECH_PRIVACY_POLICY_NOT_ACCEPTED: u32 = 0x8004_5509;
const E_ACCESSDENIED: u32 = 0x8007_0005;
const SPERR_NOT_FOUND: u32 = 0x8004_503A;
const NO_LANGUAGE: [u32; 2] = [0x8004_5553, 0x8004_5507];

fn why(error: &windows::core::Error) -> Heard {
    let code = error.code().0 as u32;
    match code {
        SPERR_SPEECH_PRIVACY_POLICY_NOT_ACCEPTED => Heard::Privacy,
        E_ACCESSDENIED => Heard::Microphone,
        SPERR_NOT_FOUND => Heard::Language,
        code if NO_LANGUAGE.contains(&code) => Heard::Language,
        _ => Heard::Failed,
    }
}

/// A recognizer for `language` ("pt-BR"), else for Windows' own.
fn recognizer(language: &str) -> windows::core::Result<SpeechRecognizer> {
    if !language.is_empty()
        && let Ok(language) = Language::CreateLanguage(&HSTRING::from(language))
        && let Ok(recognizer) = SpeechRecognizer::Create(&language)
    {
        return Ok(recognizer);
    }
    SpeechRecognizer::new()
}

/// Listens once, on this thread (WinRT's own), and keeps what was heard in `listening`.
fn listen_here(language: &str, listening: &Listening) -> Heard {
    let recognizer = match recognizer(language) {
        Ok(recognizer) => recognizer,
        Err(error) => return why(&error),
    };
    if let Ok(timeouts) = recognizer.Timeouts() {
        let _ = timeouts.SetEndSilenceTimeout(TimeSpan {
            duration: END_SILENCE,
        });
        let _ = timeouts.SetInitialSilenceTimeout(TimeSpan {
            duration: FIRST_SILENCE,
        });
    }
    // No constraints: Windows' dictation grammar.
    let compiled = match recognizer
        .CompileConstraintsAsync()
        .and_then(|op| op.join())
    {
        Ok(compiled) => compiled,
        Err(error) => return why(&error),
    };
    match compiled.Status() {
        Ok(status)
            if status
                == windows::Media::SpeechRecognition::SpeechRecognitionResultStatus::Success => {}
        Ok(status)
            if status == SpeechRecognitionResultStatus::TopicLanguageNotSupported
                || status == SpeechRecognitionResultStatus::GrammarLanguageMismatch =>
        {
            return Heard::Language;
        }
        Ok(status) if status == SpeechRecognitionResultStatus::MicrophoneUnavailable => {
            return Heard::Microphone;
        }
        Ok(_) => return Heard::Failed,
        Err(error) => return why(&error),
    }
    let operation = match recognizer.RecognizeAsync() {
        Ok(operation) => operation,
        Err(error) => return why(&error),
    };
    if let Ok(mut kept) = listening.operation.lock() {
        *kept = Some(operation.clone());
    }
    let result = operation.join();
    if let Ok(mut kept) = listening.operation.lock() {
        *kept = None;
    }
    let result = match result {
        Ok(result) => result,
        // Stopped by the shortcut, or nothing came.
        Err(error)
            if error.code().0 as u32 == 0x8000_4004 || error.code().0 as u32 == 0x8000_000E =>
        {
            return Heard::Nothing;
        }
        Err(error) => return why(&error),
    };
    match result.Status() {
        Ok(status) if status == SpeechRecognitionResultStatus::Success => {
            let words = result
                .Text()
                .map(|t| t.to_string_lossy())
                .unwrap_or_default();
            if words.trim().is_empty() {
                Heard::Nothing
            } else {
                Heard::Words(words.trim().to_owned())
            }
        }
        Ok(status)
            if status == SpeechRecognitionResultStatus::UserCanceled
                || status == SpeechRecognitionResultStatus::TimeoutExceeded
                || status == SpeechRecognitionResultStatus::PauseLimitExceeded =>
        {
            Heard::Nothing
        }
        Ok(status) if status == SpeechRecognitionResultStatus::MicrophoneUnavailable => {
            Heard::Microphone
        }
        Ok(status)
            if status == SpeechRecognitionResultStatus::TopicLanguageNotSupported
                || status == SpeechRecognitionResultStatus::GrammarLanguageMismatch =>
        {
            Heard::Language
        }
        Ok(status) if status == SpeechRecognitionResultStatus::NetworkFailure => Heard::Failed,
        Ok(_) => Heard::Nothing,
        Err(error) => why(&error),
    }
}

/// Listens on a thread of its own; the island is told (`MESSAGE`) once it heard.
fn listen(hwnd: HWND, language: String, listening: Arc<Listening>) {
    let window = hwnd.0 as usize;
    let _ = std::thread::Builder::new()
        .name("isle-speech".into())
        .spawn(move || {
            let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
            let heard = listen_here(&language, &listening);
            if let Ok(mut kept) = listening.heard.lock() {
                *kept = Some(heard);
            }
            unsafe {
                let _ = PostMessageW(Some(HWND(window as *mut _)), MESSAGE, WPARAM(0), LPARAM(0));
            }
        });
}

/// The language to listen in: Isle's words' if Portuguese, else Windows' own (the recognizer's default).
fn language() -> String {
    if crate::i18n::portuguese() {
        "pt-BR".to_owned()
    } else {
        String::new()
    }
}

impl App {
    /// The talk shortcut or island voice button pressed: uses our Gemini/Whisper speech service
    /// when a Custom API is configured (never falling back to broken Windows Speech), otherwise Windows Speech.
    pub(in crate::win) fn assistant_talk(&mut self) {
        if self.island.hidden || !self.assistant_usable() {
            return;
        }
        if self.settings.api_ready() {
            if self.speech.active_listening {
                self.speech.cancel_listen();
                if self.island.state == State::Voice {
                    self.island.voice.start_typing("");
                    self.refit();
                }
            } else if !self.island.voice.phase().working() {
                if self.island.state != State::Voice {
                    self.assistant_open();
                }
                self.speech.listen_once();
            }
            return;
        }
        if let Some(listening) = self.assistant.listening.as_ref() {
            if let Ok(operation) = listening.operation.lock()
                && let Some(operation) = operation.as_ref()
            {
                let _ = operation.Cancel();
            }
            return;
        }
        if self.island.voice.phase().working() {
            return;
        }
        if self.island.state != State::Voice {
            self.assistant_open();
            if self.island.state != State::Voice {
                return;
            }
        }
        let listening = Arc::new(Listening::default());
        self.assistant.listening = Some(listening.clone());
        self.island.voice.set_report(Report {
            phase: Phase::Listening,
            ..Report::default()
        });
        self.island.voice.heard_level(0.6);
        self.refit();
        listen(self.island.hwnd, language(), listening);
    }

    /// What was said came: asked as if typed, or why nothing was.
    pub(in crate::win) fn speech_message(&mut self) {
        let Some(listening) = self.assistant.listening.take() else {
            return;
        };
        let heard = listening
            .heard
            .lock()
            .ok()
            .and_then(|mut heard| heard.take())
            .unwrap_or(Heard::Nothing);
        if self.island.state != State::Voice {
            return;
        }
        let (error, hint) = match heard {
            Heard::Words(words) => {
                self.island.voice.entry = crate::voice::Entry::default();
                self.ask(words, true);
                return;
            }
            Heard::Nothing => ("I didn\u{2019}t hear anything", ""),
            Heard::Privacy => (
                "Speech recognition is off in Windows",
                "Turn on Online speech recognition in Settings \u{2192} Privacy & security \u{2192} Speech",
            ),
            Heard::Microphone => (
                "Windows couldn\u{2019}t listen",
                "Check the microphone, and that apps may use it in Privacy & security \u{2192} Microphone",
            ),
            Heard::Language => (
                "Windows has no speech recognition for this language",
                "Add the speech pack in Settings \u{2192} Time & language \u{2192} Speech",
            ),
            Heard::Failed => ("Windows couldn\u{2019}t listen", ""),
        };
        let hint = if hint.is_empty() {
            "Press the talk shortcut and speak, or type"
        } else {
            hint
        };
        self.island.voice.set_report(Report {
            phase: Phase::Error,
            error: error.to_owned(),
            hint: hint.to_owned(),
            ..Report::default()
        });
        self.refit();
    }
}
