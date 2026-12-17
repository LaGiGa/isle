// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian & contributors

//! Windows voice pipeline for the assistant:
//! - Microphone capture (16 kHz 16-bit mono PCM via Win32 `waveIn*`) with energy-based VAD and pre-roll buffer
//! - Speech-to-Text (Whisper-compatible multipart HTTP API — works out of the box with Groq `whisper-large-v3-turbo`
//!   and OpenAI Whisper)
//! - Customizable wake word (call the assistant by any name set in Settings → Assistant)
//! - Text-to-Speech (Windows 11 native OneCore voices via WinRT `Windows.Media.SpeechSynthesis` + `PlaySoundW`)

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Media::SpeechSynthesis::SpeechSynthesizer;
use windows::Storage::Streams::{Buffer, DataReader, InputStreamOptions};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Media::Audio::{
    HWAVEIN, PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_PURGE, WAVE_FORMAT_PCM,
    WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, WHDR_DONE, waveInAddBuffer, waveInClose, waveInOpen,
    waveInPrepareHeader, waveInReset, waveInStart, waveInStop, waveInUnprepareHeader,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows::core::{HSTRING, PCWSTR};

use crate::settings::Settings;

/// Window message sent from the speech threads to the island window.
pub const MESSAGE: u32 = WM_APP + 60;

/// Sample rate & format for Whisper (16 kHz, 16-bit signed mono PCM).
const SAMPLE_RATE: u32 = 16_000;
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
/// 100 ms per audio buffer chunk (1600 samples = 3200 bytes).
const CHUNK_SAMPLES: usize = (SAMPLE_RATE as usize) / 10;
const CHUNK_BYTES: usize = CHUNK_SAMPLES * 2;
/// Ring of 4 buffers for glitch-free `waveIn` recording.
const NUM_BUFFERS: usize = 4;
/// Energy threshold (RMS normalized 0.0..1.0) to detect speech vs background room noise.
const SPEECH_RMS_THRESHOLD: f32 = 0.005;
/// Higher RMS threshold used while TTS is speaking (barge-in) so speaker echo is ignored while user voice interrupts.
const BARGE_IN_RMS_THRESHOLD: f32 = 0.011;
/// Silence after speech that ends an active voice command (950ms — snappy response without cutting mid-sentence).
const SILENCE_END_ACTIVE_MS: u64 = 950;
/// Silence after speech that ends a background wake-word utterance (850ms — fast wake + command capture).
const SILENCE_END_WAKE_MS: u64 = 850;
/// Maximum single utterance duration for active commands (s).
const MAX_UTTERANCE_S: u64 = 25;
/// Maximum capture window when listening in background for the wake word (s).
const MAX_WAKE_UTTERANCE_S: u64 = 8;
/// Pre-roll chunks kept before speech starts so the first syllable is never clipped (400 ms).
const PREROLL_CHUNKS: usize = 4;
/// Minimum active speech chunks required to send audio to STT (200 ms).
const MIN_SPEECH_CHUNKS: usize = 2;

/// Global flag set while TTS is speaking so the island stays open and barge-in can interrupt instantly.
static SPEAKING: AtomicBool = AtomicBool::new(false);
/// Atomic stop signal polled every 25ms on the TTS thread itself so `PlaySoundW(NULL, SND_PURGE)` ALWAYS cuts audio in <25ms.
static STOP_AUDIO: AtomicBool = AtomicBool::new(false);
/// Persistent HTTP client with TLS keep-alive for STT & TTS (~1s faster per voice turn).
static HTTP_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

fn http_agent() -> &'static ureq::Agent {
    HTTP_AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .http_status_as_error(false)
            .build()
            .new_agent()
    })
}

/// True while TTS audio is currently playing.
pub fn is_speaking() -> bool {
    SPEAKING.load(Ordering::Relaxed)
}
/// Latest microphone RMS level (0.0..1.0 stored as f32 bits) for animating the island glow.
static MIC_LEVEL: AtomicU32 = AtomicU32::new(0);

/// Events delivered from the speech worker back to the island thread.
#[derive(Debug, Clone)]
pub enum Event {
    /// Wake word heard alone (e.g. "Jarvis") — open the island in Listening mode and capture command.
    WakeTriggered,
    /// Full spoken command ready to send to the assistant.
    Command(String),
    /// Microphone started active command listening.
    ListeningStarted,
    /// Microphone stopped listening without a command.
    ListeningStopped,
    /// An error occurred during STT / microphone access.
    Error(String),
    /// TTS finished speaking (used to auto-listen when `report.listen == true`).
    TtsFinished,
    /// Instant stop/silence command ("Jarvis, parar", "silêncio", "não precisa falar") — halt everything silently.
    StopNow,
}

/// Snapshot of speech-relevant settings shared with the background worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub wake_enabled: bool,
    pub assistant_name: String,
    pub tts_enabled: bool,
    pub tts_voice: String,
    pub language: String,
    pub api_url: String,
    pub api_key: String,
    pub stt_url: String,
    pub stt_model: String,
}

impl Config {
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            wake_enabled: s.voice_assistant && s.voice_wake_word && s.api_ready(),
            assistant_name: s.assistant_display_name().to_owned(),
            tts_enabled: s.voice_tts,
            tts_voice: if s.voice_tts_voice.trim().is_empty() {
                "Charon".into()
            } else {
                s.voice_tts_voice.trim().to_owned()
            },
            language: s.voice_language.trim().to_owned(),
            api_url: s.voice_api_url.trim().to_owned(),
            api_key: s.voice_api_key.trim().to_owned(),
            stt_url: s.voice_stt_url.trim().to_owned(),
            stt_model: if s.voice_stt_model.trim().is_empty() {
                "whisper-large-v3-turbo".into()
            } else {
                s.voice_stt_model.trim().to_owned()
            },
        }
    }

    pub fn is_gemini(&self) -> bool {
        self.api_url.contains("generativelanguage.googleapis.com")
    }

    pub fn resolved_stt_url(&self) -> String {
        let custom = self.stt_url.trim();
        if custom.starts_with("http://") || custom.starts_with("https://") {
            return custom.to_owned();
        }
        let base = self.api_url.trim_end_matches('/');
        if base.ends_with("/audio/transcriptions") {
            base.to_owned()
        } else if let Some(prefix) = base.strip_suffix("/chat/completions") {
            format!("{prefix}/audio/transcriptions")
        } else {
            format!("{base}/audio/transcriptions")
        }
    }
}

enum Cmd {
    Update(Config),
    ListenOnce,
    CancelListen,
    Speak(String),
    StopSpeak,
    Quit,
}

pub struct Service {
    cmd_tx: Sender<Cmd>,
    tts_tx: Sender<Cmd>,
    events: Arc<Mutex<Vec<Event>>>,
    cancel_listen: Arc<AtomicBool>,
    pub active_listening: bool,
    last_config: Config,
}

impl Service {
    pub fn start(hwnd: HWND, settings: &Settings) -> Self {
        let config = Config::from_settings(settings);
        let events: Arc<Mutex<Vec<Event>>> = Arc::new(Mutex::new(Vec::new()));
        let cancel_listen = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = channel();
        let (tts_tx, tts_rx) = channel();

        let hwnd_raw = hwnd.0 as isize;
        let ev_listen = events.clone();
        let cfg_listen = config.clone();
        let cancel_clone = cancel_listen.clone();
        let _ = std::thread::Builder::new()
            .name("isle-speech-mic".into())
            .spawn(move || mic_worker(cmd_rx, cfg_listen, hwnd_raw, ev_listen, cancel_clone));

        let ev_tts = events.clone();
        let cfg_tts = config.clone();
        let _ = std::thread::Builder::new()
            .name("isle-speech-tts".into())
            .spawn(move || tts_worker(tts_rx, cfg_tts, hwnd_raw, ev_tts));

        Self {
            cmd_tx,
            tts_tx,
            events,
            cancel_listen,
            active_listening: false,
            last_config: config,
        }
    }

    pub fn update(&mut self, settings: &Settings) {
        let config = Config::from_settings(settings);
        if config != self.last_config {
            self.last_config = config.clone();
            let _ = self.cmd_tx.send(Cmd::Update(config.clone()));
            let _ = self.tts_tx.send(Cmd::Update(config));
        }
    }

    /// Triggers one-shot voice command capture (e.g. from clicking the mic/face or follow-up `listen: true`).
    pub fn listen_once(&mut self) {
        self.stop_speaking();
        self.cancel_listen.store(false, Ordering::Relaxed);
        self.active_listening = true;
        let _ = self.cmd_tx.send(Cmd::ListenOnce);
    }

    /// Cancels an active one-shot capture.
    pub fn cancel_listen(&mut self) {
        self.active_listening = false;
        self.cancel_listen.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(Cmd::CancelListen);
    }

    /// Speaks `text` aloud if TTS is enabled in settings.
    pub fn speak(&self, text: &str) {
        if !self.last_config.tts_enabled || text.trim().is_empty() {
            return;
        }
        let cleaned = clean_for_speech(text);
        if cleaned.is_empty() {
            return;
        }
        let _ = self.tts_tx.send(Cmd::Speak(cleaned));
    }

    /// Immediately stops any ongoing TTS playback (<25ms guaranteed on the TTS thread).
    pub fn stop_speaking(&self) {
        STOP_AUDIO.store(true, Ordering::Relaxed);
        SPEAKING.store(false, Ordering::Relaxed);
        unsafe {
            let _ = PlaySoundW(PCWSTR::null(), None, SND_PURGE);
        }
        let _ = self.tts_tx.send(Cmd::StopSpeak);
    }

    /// Drains pending speech events on the UI thread.
    pub fn take_events(&mut self) -> Vec<Event> {
        self.events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    /// Current normalized microphone energy (0.0..1.0) for animating the island's voice glow.
    pub fn mic_level() -> f64 {
        f64::from(f32::from_bits(MIC_LEVEL.load(Ordering::Relaxed)))
    }

    pub fn shutdown(&self) {
        self.cancel_listen.store(true, Ordering::Relaxed);
        self.stop_speaking();
        let _ = self.cmd_tx.send(Cmd::Quit);
        let _ = self.tts_tx.send(Cmd::Quit);
    }
}

fn push_event(hwnd_raw: isize, events: &Arc<Mutex<Vec<Event>>>, event: Event) {
    if let Ok(mut q) = events.lock() {
        q.push(event);
    }
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut _)),
            MESSAGE,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

// ---------------------------------------------------------------------------
// Microphone + Wake Word + STT Worker
// ---------------------------------------------------------------------------

fn mic_worker(
    rx: Receiver<Cmd>,
    mut config: Config,
    hwnd_raw: isize,
    events: Arc<Mutex<Vec<Event>>>,
    cancel: Arc<AtomicBool>,
) {
    loop {
        // Drain any pending config updates first.
        let mut trigger_once = false;
        loop {
            match rx.try_recv() {
                Ok(Cmd::Update(new_cfg)) => config = new_cfg,
                Ok(Cmd::ListenOnce) => {
                    trigger_once = true;
                    break;
                }
                Ok(Cmd::CancelListen) => {
                    cancel.store(false, Ordering::Relaxed);
                }
                Ok(Cmd::Quit) => return,
                Ok(_) => {}
                Err(_) => break,
            }
        }

        if trigger_once {
            cancel.store(false, Ordering::Relaxed);
            push_event(hwnd_raw, &events, Event::ListeningStarted);
            match record_utterance(&cancel, Duration::from_secs(6), true) {
                Ok(Some(wav)) => match transcribe_wav(&config, &wav) {
                    Ok(text) => {
                        let cleaned = text.trim().to_owned();
                        if cleaned.is_empty() {
                            push_event(hwnd_raw, &events, Event::ListeningStopped);
                        } else if is_stop_command(&cleaned)
                            || is_stop_with_wake(&cleaned, &config.assistant_name)
                        {
                            SPEAKING.store(false, Ordering::Relaxed);
                            unsafe {
                                let _ = PlaySoundW(PCWSTR::null(), None, SND_PURGE);
                            }
                            push_event(hwnd_raw, &events, Event::StopNow);
                        } else {
                            push_event(hwnd_raw, &events, Event::Command(cleaned));
                        }
                    }
                    Err(err) => push_event(hwnd_raw, &events, Event::Error(err)),
                },
                Ok(None) => push_event(hwnd_raw, &events, Event::ListeningStopped),
                Err(err) => push_event(hwnd_raw, &events, Event::Error(err)),
            }
            MIC_LEVEL.store(0, Ordering::Relaxed);
            continue;
        }

        if config.wake_enabled {
            // While TTS is speaking, monitor in instant local barge-in mode:
            // the moment the user speaks over Jarvis for 200ms, audio is cut IMMEDIATELY in <150ms (0ms network!).
            // We then finish recording what the user said: if it's "parar"/"silêncio", stay silent;
            // if it's a new request, send it right away!
            if SPEAKING.load(Ordering::Relaxed) {
                if let Ok(Some(wav)) = record_barge_in(&cancel) {
                    if let Ok(text) = transcribe_wav(&config, &wav) {
                        let cleaned = text.trim().to_owned();
                        if cleaned.is_empty()
                            || is_stop_with_wake(&cleaned, &config.assistant_name)
                            || is_stop_command(&cleaned)
                        {
                            push_event(hwnd_raw, &events, Event::StopNow);
                        } else {
                            let cmd = match_wake_word(&cleaned, &config.assistant_name)
                                .filter(|r| !r.is_empty())
                                .unwrap_or(cleaned);
                            push_event(hwnd_raw, &events, Event::Command(cmd));
                        }
                    } else {
                        push_event(hwnd_raw, &events, Event::StopNow);
                    }
                }
                continue;
            }
            cancel.store(false, Ordering::Relaxed);
            // Keep microphone open in longer 6s windows so we almost never have waveIn reopen gaps
            // that clip "E aí, Jarvis", while still checking for Cmd::ListenOnce/Update promptly.
            match record_utterance_wake(&rx, &mut config, &cancel) {
                WakePoll::Quit => return,
                WakePoll::ListenOnce => {
                    cancel.store(false, Ordering::Relaxed);
                    push_event(hwnd_raw, &events, Event::ListeningStarted);
                    match record_utterance(&cancel, Duration::from_secs(6), true) {
                        Ok(Some(wav)) => match transcribe_wav(&config, &wav) {
                            Ok(text) => {
                                let cleaned = text.trim().to_owned();
                                if cleaned.is_empty() {
                                    push_event(hwnd_raw, &events, Event::ListeningStopped);
                                } else {
                                    push_event(hwnd_raw, &events, Event::Command(cleaned));
                                }
                            }
                            Err(err) => push_event(hwnd_raw, &events, Event::Error(err)),
                        },
                        Ok(None) => push_event(hwnd_raw, &events, Event::ListeningStopped),
                        Err(err) => push_event(hwnd_raw, &events, Event::Error(err)),
                    }
                    MIC_LEVEL.store(0, Ordering::Relaxed);
                }
                WakePoll::Speech(wav) => {
                    if SPEAKING.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    if let Ok(text) = transcribe_wav(&config, &wav) {
                        if is_stop_with_wake(&text, &config.assistant_name) {
                            SPEAKING.store(false, Ordering::Relaxed);
                            unsafe {
                                let _ = PlaySoundW(PCWSTR::null(), None, SND_PURGE);
                            }
                            push_event(hwnd_raw, &events, Event::StopNow);
                            continue;
                        }
                        if let Some(after_wake) = match_wake_word(&text, &config.assistant_name) {
                            if is_stop_command(&after_wake) {
                                SPEAKING.store(false, Ordering::Relaxed);
                                unsafe {
                                    let _ = PlaySoundW(PCWSTR::null(), None, SND_PURGE);
                                }
                                push_event(hwnd_raw, &events, Event::StopNow);
                                continue;
                            }
                            if after_wake.is_empty() {
                                // User said just the wake word (e.g. "E aí, Jarvis") -> open listening and capture command!
                                push_event(hwnd_raw, &events, Event::WakeTriggered);
                                push_event(hwnd_raw, &events, Event::ListeningStarted);
                                match record_utterance(&cancel, Duration::from_secs(6), true) {
                                    Ok(Some(cmd_wav)) => match transcribe_wav(&config, &cmd_wav) {
                                        Ok(cmd_text) => {
                                            let trimmed = cmd_text.trim().to_owned();
                                            if trimmed.is_empty() {
                                                push_event(
                                                    hwnd_raw,
                                                    &events,
                                                    Event::ListeningStopped,
                                                );
                                            } else if is_stop_command(&trimmed) {
                                                push_event(hwnd_raw, &events, Event::StopNow);
                                            } else {
                                                push_event(
                                                    hwnd_raw,
                                                    &events,
                                                    Event::Command(trimmed),
                                                );
                                            }
                                        }
                                        Err(err) => {
                                            push_event(hwnd_raw, &events, Event::Error(err))
                                        }
                                    },
                                    Ok(None) => {
                                        push_event(hwnd_raw, &events, Event::ListeningStopped)
                                    }
                                    Err(err) => push_event(hwnd_raw, &events, Event::Error(err)),
                                }
                                MIC_LEVEL.store(0, Ordering::Relaxed);
                            } else {
                                // User said wake word + full command in one breath (e.g. "E aí Jarvis, boa noite")!
                                push_event(hwnd_raw, &events, Event::Command(after_wake));
                            }
                        }
                    }
                }
                WakePoll::Idle => {}
                WakePoll::MicError => {
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        } else {
            // Wake word is off: block until a command arrives (zero CPU & zero mic usage).
            match rx.recv() {
                Ok(Cmd::Update(new_cfg)) => config = new_cfg,
                Ok(Cmd::ListenOnce) => {
                    cancel.store(false, Ordering::Relaxed);
                    push_event(hwnd_raw, &events, Event::ListeningStarted);
                    match record_utterance(&cancel, Duration::from_secs(6), true) {
                        Ok(Some(wav)) => match transcribe_wav(&config, &wav) {
                            Ok(text) => {
                                let cleaned = text.trim().to_owned();
                                if cleaned.is_empty() {
                                    push_event(hwnd_raw, &events, Event::ListeningStopped);
                                } else {
                                    push_event(hwnd_raw, &events, Event::Command(cleaned));
                                }
                            }
                            Err(err) => push_event(hwnd_raw, &events, Event::Error(err)),
                        },
                        Ok(None) => push_event(hwnd_raw, &events, Event::ListeningStopped),
                        Err(err) => push_event(hwnd_raw, &events, Event::Error(err)),
                    }
                    MIC_LEVEL.store(0, Ordering::Relaxed);
                }
                Ok(Cmd::Quit) | Err(_) => return,
                Ok(_) => {}
            }
        }
    }
}

enum WakePoll {
    Speech(Vec<u8>),
    ListenOnce,
    Quit,
    Idle,
    MicError,
}

/// Keeps the Windows microphone open continuously without 1.5s close/reopen gaps,
/// polling `rx` every 15ms so explicit commands (`ListenOnce`, `Update`, `Quit`) react immediately.
fn record_utterance_wake(rx: &Receiver<Cmd>, config: &mut Config, cancel: &AtomicBool) -> WakePoll {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8),
        nBlockAlign: CHANNELS * (BITS_PER_SAMPLE / 8),
        wBitsPerSample: BITS_PER_SAMPLE,
        cbSize: 0,
    };

    let mut hwi = HWAVEIN::default();
    let open_res = unsafe {
        waveInOpen(
            Some(&mut hwi),
            WAVE_MAPPER,
            &format,
            None,
            None,
            windows::Win32::Media::Audio::CALLBACK_NULL,
        )
    };
    if open_res != 0 {
        return WakePoll::MicError;
    }

    let mut raw_bufs: Vec<Vec<u8>> = (0..NUM_BUFFERS).map(|_| vec![0u8; CHUNK_BYTES]).collect();
    let mut headers: Vec<WAVEHDR> = raw_bufs
        .iter_mut()
        .map(|buf| WAVEHDR {
            lpData: windows::core::PSTR(buf.as_mut_ptr()),
            dwBufferLength: CHUNK_BYTES as u32,
            ..Default::default()
        })
        .collect();

    unsafe {
        for hdr in &mut headers {
            let _ = waveInPrepareHeader(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
            let _ = waveInAddBuffer(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
        }
        if waveInStart(hwi) != 0 {
            let _ = waveInClose(hwi);
            return WakePoll::MicError;
        }
    }

    let mut speech_started = false;
    let mut speech_started_at = Instant::now();
    let mut speech_chunks = 0usize;
    let mut last_voice = Instant::now();
    let mut preroll: std::collections::VecDeque<Vec<u8>> =
        std::collections::VecDeque::with_capacity(PREROLL_CHUNKS + 1);
    let mut pcm: Vec<u8> = Vec::with_capacity(SAMPLE_RATE as usize * 2 * 4);
    let mut next_idx = 0usize;
    let mut outcome = WakePoll::Idle;

    loop {
        if cancel.load(Ordering::Relaxed) || SPEAKING.load(Ordering::Relaxed) {
            break;
        }
        match rx.try_recv() {
            Ok(Cmd::Update(new_cfg)) => {
                *config = new_cfg;
                if !config.wake_enabled {
                    break;
                }
            }
            Ok(Cmd::ListenOnce) => {
                outcome = WakePoll::ListenOnce;
                break;
            }
            Ok(Cmd::Quit) => {
                outcome = WakePoll::Quit;
                break;
            }
            Ok(Cmd::CancelListen) => {
                cancel.store(false, Ordering::Relaxed);
            }
            Ok(_) | Err(_) => {}
        }

        let hdr = &mut headers[next_idx];
        if (hdr.dwFlags & WHDR_DONE) == 0 {
            std::thread::sleep(Duration::from_millis(15));
            continue;
        }

        let recorded = (hdr.dwBytesRecorded as usize).min(CHUNK_BYTES);
        let chunk = &raw_bufs[next_idx][..recorded];
        let rms = compute_rms(chunk);

        if rms >= SPEECH_RMS_THRESHOLD {
            if !speech_started {
                speech_started = true;
                speech_started_at = Instant::now();
                for prev in preroll.drain(..) {
                    pcm.extend_from_slice(&prev);
                }
            }
            speech_chunks += 1;
            last_voice = Instant::now();
        }

        if speech_started {
            pcm.extend_from_slice(chunk);
        } else {
            if preroll.len() >= PREROLL_CHUNKS {
                preroll.pop_front();
            }
            preroll.push_back(chunk.to_vec());
        }

        hdr.dwFlags &= !WHDR_DONE;
        hdr.dwBytesRecorded = 0;
        unsafe {
            let _ = waveInAddBuffer(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
        }
        next_idx = (next_idx + 1) % NUM_BUFFERS;

        if speech_started
            && (last_voice.elapsed() >= Duration::from_millis(SILENCE_END_WAKE_MS)
                || speech_started_at.elapsed() >= Duration::from_secs(MAX_WAKE_UTTERANCE_S))
        {
            if speech_chunks >= MIN_SPEECH_CHUNKS && !pcm.is_empty() {
                outcome = WakePoll::Speech(encode_wav(&pcm));
            }
            break;
        }
    }

    unsafe {
        let _ = waveInStop(hwi);
        let _ = waveInReset(hwi);
        for hdr in &mut headers {
            let _ = waveInUnprepareHeader(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
        }
        let _ = waveInClose(hwi);
    }

    outcome
}

/// Short, high-threshold microphone capture used while TTS is speaking (barge-in)
/// to catch "Jarvis, parar" / "silêncio" without sleeping through the entire reply.
fn record_barge_in(cancel: &AtomicBool) -> Result<Option<Vec<u8>>, String> {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8),
        nBlockAlign: CHANNELS * (BITS_PER_SAMPLE / 8),
        wBitsPerSample: BITS_PER_SAMPLE,
        cbSize: 0,
    };

    let mut hwi = HWAVEIN::default();
    if unsafe {
        waveInOpen(
            Some(&mut hwi),
            WAVE_MAPPER,
            &format,
            None,
            None,
            windows::Win32::Media::Audio::CALLBACK_NULL,
        )
    } != 0
    {
        std::thread::sleep(Duration::from_millis(120));
        return Ok(None);
    }

    let mut raw_bufs: Vec<Vec<u8>> = (0..NUM_BUFFERS).map(|_| vec![0u8; CHUNK_BYTES]).collect();
    let mut headers: Vec<WAVEHDR> = raw_bufs
        .iter_mut()
        .map(|buf| WAVEHDR {
            lpData: windows::core::PSTR(buf.as_mut_ptr()),
            dwBufferLength: CHUNK_BYTES as u32,
            ..Default::default()
        })
        .collect();

    unsafe {
        for hdr in &mut headers {
            let _ = waveInPrepareHeader(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
            let _ = waveInAddBuffer(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
        }
        if waveInStart(hwi) != 0 {
            let _ = waveInClose(hwi);
            return Ok(None);
        }
    }

    let mut speech_started = false;
    let mut speech_started_at = Instant::now();
    let mut speech_chunks = 0usize;
    let mut last_voice = Instant::now();
    let mut preroll: std::collections::VecDeque<Vec<u8>> =
        std::collections::VecDeque::with_capacity(PREROLL_CHUNKS + 1);
    let mut pcm: Vec<u8> = Vec::with_capacity(SAMPLE_RATE as usize * 2 * 3);
    let mut next_idx = 0usize;

    let mut interrupted = false;
    let mut consecutive_loud = 0usize;

    loop {
        if cancel.load(Ordering::Relaxed) || (!interrupted && !SPEAKING.load(Ordering::Relaxed)) {
            break;
        }
        let hdr = &mut headers[next_idx];
        if (hdr.dwFlags & WHDR_DONE) == 0 {
            std::thread::sleep(Duration::from_millis(15));
            continue;
        }
        let recorded = (hdr.dwBytesRecorded as usize).min(CHUNK_BYTES);
        let chunk = &raw_bufs[next_idx][..recorded];
        let rms = compute_rms(chunk);

        if !interrupted {
            if rms >= BARGE_IN_RMS_THRESHOLD {
                consecutive_loud += 1;
                if consecutive_loud >= 2 {
                    // Instant local barge-in (<25ms, zero network wait!): signal TTS thread to purge audio immediately!
                    interrupted = true;
                    speech_started = true;
                    speech_started_at = Instant::now();
                    speech_chunks = consecutive_loud;
                    last_voice = Instant::now();
                    STOP_AUDIO.store(true, Ordering::Relaxed);
                    SPEAKING.store(false, Ordering::Relaxed);
                    unsafe {
                        let _ = PlaySoundW(PCWSTR::null(), None, SND_PURGE);
                    }
                    for prev in preroll.drain(..) {
                        pcm.extend_from_slice(&prev);
                    }
                    pcm.extend_from_slice(chunk);
                } else {
                    if preroll.len() >= PREROLL_CHUNKS {
                        preroll.pop_front();
                    }
                    preroll.push_back(chunk.to_vec());
                }
            } else {
                consecutive_loud = 0;
                if preroll.len() >= PREROLL_CHUNKS {
                    preroll.pop_front();
                }
                preroll.push_back(chunk.to_vec());
            }
        } else {
            if rms >= SPEECH_RMS_THRESHOLD {
                speech_chunks += 1;
                last_voice = Instant::now();
            }
            pcm.extend_from_slice(chunk);
        }

        hdr.dwFlags &= !WHDR_DONE;
        hdr.dwBytesRecorded = 0;
        unsafe {
            let _ = waveInAddBuffer(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
        }
        next_idx = (next_idx + 1) % NUM_BUFFERS;

        if interrupted
            && (last_voice.elapsed() >= Duration::from_millis(SILENCE_END_ACTIVE_MS)
                || speech_started_at.elapsed() >= Duration::from_secs(8))
        {
            break;
        }
    }

    unsafe {
        let _ = waveInStop(hwi);
        let _ = waveInReset(hwi);
        for hdr in &mut headers {
            let _ = waveInUnprepareHeader(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
        }
        let _ = waveInClose(hwi);
    }

    if !speech_started || speech_chunks < MIN_SPEECH_CHUNKS || pcm.is_empty() {
        return Ok(None);
    }
    Ok(Some(encode_wav(&pcm)))
}

/// Records a single spoken utterance from the default Windows microphone using Win32 `waveIn*`.
/// Returns `Ok(Some(wav_bytes))` when speech was captured, or `Ok(None)` on silence timeout / cancel.
fn record_utterance(
    cancel: &AtomicBool,
    onset_timeout: Duration,
    publish_level: bool,
) -> Result<Option<Vec<u8>>, String> {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8),
        nBlockAlign: CHANNELS * (BITS_PER_SAMPLE / 8),
        wBitsPerSample: BITS_PER_SAMPLE,
        cbSize: 0,
    };

    let mut hwi = HWAVEIN::default();
    let open_res = unsafe {
        waveInOpen(
            Some(&mut hwi),
            WAVE_MAPPER,
            &format,
            None,
            None,
            windows::Win32::Media::Audio::CALLBACK_NULL,
        )
    };
    if open_res != 0 {
        return Err(format!("Could not open microphone (code {open_res})."));
    }

    let mut raw_bufs: Vec<Vec<u8>> = (0..NUM_BUFFERS).map(|_| vec![0u8; CHUNK_BYTES]).collect();
    let mut headers: Vec<WAVEHDR> = raw_bufs
        .iter_mut()
        .map(|buf| WAVEHDR {
            lpData: windows::core::PSTR(buf.as_mut_ptr()),
            dwBufferLength: CHUNK_BYTES as u32,
            ..Default::default()
        })
        .collect();

    unsafe {
        for hdr in &mut headers {
            let _ = waveInPrepareHeader(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
            let _ = waveInAddBuffer(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
        }
        let start_res = waveInStart(hwi);
        if start_res != 0 {
            let _ = waveInClose(hwi);
            return Err(format!("Could not start microphone (code {start_res})."));
        }
    }

    let started_at = Instant::now();
    let mut speech_started = false;
    let mut speech_chunks = 0usize;
    let mut last_voice = Instant::now();
    let mut preroll: std::collections::VecDeque<Vec<u8>> =
        std::collections::VecDeque::with_capacity(PREROLL_CHUNKS + 1);
    let mut pcm: Vec<u8> = Vec::with_capacity(SAMPLE_RATE as usize * 2 * 4);

    let mut next_idx = 0usize;
    loop {
        if cancel.load(Ordering::Relaxed) || (!publish_level && SPEAKING.load(Ordering::Relaxed)) {
            break;
        }
        let hdr = &mut headers[next_idx];
        if (hdr.dwFlags & WHDR_DONE) == 0 {
            std::thread::sleep(Duration::from_millis(15));
            if !speech_started && started_at.elapsed() >= onset_timeout {
                break;
            }
            continue;
        }

        let recorded = (hdr.dwBytesRecorded as usize).min(CHUNK_BYTES);
        let chunk = &raw_bufs[next_idx][..recorded];
        let rms = compute_rms(chunk);
        if publish_level {
            let visual = (rms * 12.0).clamp(0.0, 1.0);
            MIC_LEVEL.store(visual.to_bits(), Ordering::Relaxed);
        }

        let is_voice = rms >= SPEECH_RMS_THRESHOLD;
        if is_voice {
            if !speech_started {
                speech_started = true;
                for prev in preroll.drain(..) {
                    pcm.extend_from_slice(&prev);
                }
            }
            speech_chunks += 1;
            last_voice = Instant::now();
        }

        if speech_started {
            pcm.extend_from_slice(chunk);
        } else {
            if preroll.len() >= PREROLL_CHUNKS {
                preroll.pop_front();
            }
            preroll.push_back(chunk.to_vec());
        }

        // Re-queue this buffer for continuous capture.
        hdr.dwFlags &= !WHDR_DONE;
        hdr.dwBytesRecorded = 0;
        unsafe {
            let _ = waveInAddBuffer(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
        }
        next_idx = (next_idx + 1) % NUM_BUFFERS;

        if speech_started {
            if last_voice.elapsed() >= Duration::from_millis(SILENCE_END_ACTIVE_MS)
                || started_at.elapsed() >= Duration::from_secs(MAX_UTTERANCE_S)
            {
                break;
            }
        } else if started_at.elapsed() >= onset_timeout {
            break;
        }
    }

    unsafe {
        let _ = waveInStop(hwi);
        let _ = waveInReset(hwi);
        for hdr in &mut headers {
            let _ = waveInUnprepareHeader(hwi, hdr, std::mem::size_of::<WAVEHDR>() as u32);
        }
        let _ = waveInClose(hwi);
    }

    if !speech_started || speech_chunks < MIN_SPEECH_CHUNKS || pcm.is_empty() {
        return Ok(None);
    }

    Ok(Some(encode_wav(&pcm)))
}

fn compute_rms(pcm_16le: &[u8]) -> f32 {
    if pcm_16le.len() < 2 {
        return 0.0;
    }
    let mut sum_sq: f64 = 0.0;
    let count = pcm_16le.len() / 2;
    for pair in pcm_16le.as_chunks::<2>().0 {
        let sample = i16::from_le_bytes([pair[0], pair[1]]) as f64 / 32768.0;
        sum_sq += sample * sample;
    }
    (sum_sq / count as f64).sqrt() as f32
}

/// Wraps raw 16-bit mono PCM bytes at `sample_rate` Hz in a standard RIFF WAVE header.
fn encode_wav_rate(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let byte_rate = sample_rate * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8);
    let block_align = CHANNELS * (BITS_PER_SAMPLE / 8);
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&CHANNELS.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

fn encode_wav(pcm: &[u8]) -> Vec<u8> {
    encode_wav_rate(pcm, SAMPLE_RATE)
}

/// Transcribes a WAV buffer using either Google Gemini native audio (when Gemini is configured
/// without a separate Whisper URL) or a Whisper-compatible `/audio/transcriptions` endpoint.
fn transcribe_wav(config: &Config, wav: &[u8]) -> Result<String, String> {
    let has_custom_stt =
        config.stt_url.starts_with("http://") || config.stt_url.starts_with("https://");
    if config.is_gemini() && !has_custom_stt {
        return transcribe_gemini(config, wav);
    }
    let url = config.resolved_stt_url();
    if url.is_empty() {
        return Err("STT URL is not configured.".into());
    }
    let boundary = "----IsleSpeechBoundary7MA4YWxkTrZu0gW";
    let mut body = Vec::with_capacity(wav.len() + 512);

    // file field
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\n",
    );
    body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
    body.extend_from_slice(wav);
    body.extend_from_slice(b"\r\n");

    // model field
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"model\"\r\n\r\n");
    body.extend_from_slice(config.stt_model.as_bytes());
    body.extend_from_slice(b"\r\n");

    // language field (optional, e.g. "pt")
    if !config.language.is_empty() {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"language\"\r\n\r\n");
        body.extend_from_slice(config.language.as_bytes());
        body.extend_from_slice(b"\r\n");
    }

    // response_format field
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"response_format\"\r\n\r\n");
    body.extend_from_slice(b"json\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .build()
        .new_agent();

    let mut req = agent.post(&url).header(
        "Content-Type",
        &format!("multipart/form-data; boundary={boundary}"),
    );
    if !config.api_key.is_empty() {
        req = req.header("Authorization", &format!("Bearer {}", config.api_key));
    }

    let mut resp = req
        .send(&body[..])
        .map_err(|e| format!("STT request failed: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("STT read failed: {e}"))?;

    if !(200..300).contains(&status) {
        return Err(format!(
            "STT HTTP {status}: {}",
            text.chars().take(180).collect::<String>()
        ));
    }

    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("STT invalid JSON: {e}"))?;
    Ok(json["text"].as_str().unwrap_or_default().trim().to_owned())
}

/// Checks whether `transcript` addresses `assistant_name` (case- and accent-insensitive).
/// Returns `Some(remainder)` with the wake word (and optional greeting prefix like "ei", "oi", "hey", "olá")
/// stripped, or `None` if the wake word was not spoken.
pub fn match_wake_word(transcript: &str, assistant_name: &str) -> Option<String> {
    let wake = normalize_word(assistant_name);
    if wake.is_empty() {
        return None;
    }
    let trimmed = transcript.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Split transcript into original word slices with byte offsets so we preserve punctuation & accents in the remainder.
    let mut words: Vec<(usize, usize, String)> = Vec::new();
    let mut start = None;
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            words.push((s, idx, normalize_word(&trimmed[s..idx])));
        }
    }
    if let Some(s) = start {
        words.push((s, trimmed.len(), normalize_word(&trimmed[s..])));
    }

    let wake_parts: Vec<String> = wake.split_whitespace().map(str::to_owned).collect();
    if wake_parts.is_empty() || words.len() < wake_parts.len() {
        return None;
    }

    // Look for the wake name near the beginning of the utterance (within the first 5 words, e.g. "E aí, Jarvis, ..."),
    // allowing small phonetic transcription slips (Levenshtein distance <= 1 for short names, <= 2 for >= 5 chars).
    let search_limit = words.len().saturating_sub(wake_parts.len()).min(5);
    for i in 0..=search_limit {
        let matched = wake_parts
            .iter()
            .enumerate()
            .all(|(j, part)| fuzzy_word_match(&words[i + j].2, part));
        if matched {
            let end_byte = words[i + wake_parts.len() - 1].1;
            let remainder = trimmed[end_byte..]
                .trim_start_matches(|c: char| !c.is_alphanumeric())
                .trim()
                .to_owned();
            return Some(remainder);
        }
    }
    None
}

fn fuzzy_word_match(heard: &str, expected: &str) -> bool {
    if heard == expected {
        return true;
    }
    let exp_len = expected.chars().count();
    let heard_len = heard.chars().count();
    if exp_len < 4 || heard_len < 3 {
        return false;
    }
    let max_dist = if exp_len >= 5 { 2 } else { 1 };
    if exp_len.abs_diff(heard_len) > max_dist {
        return false;
    }
    edit_distance(heard, expected) <= max_dist
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut dp: Vec<usize> = (0..=b.len()).collect();
    for (i, &ca) in a.iter().enumerate() {
        let mut prev = dp[0];
        dp[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let temp = dp[j + 1];
            let cost = usize::from(ca != cb);
            dp[j + 1] = (dp[j + 1] + 1).min(dp[j] + 1).min(prev + cost);
            prev = temp;
        }
    }
    dp[b.len()]
}

fn normalize_word(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            '-' | '_' => ' ',
            _ => c,
        })
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Text-to-Speech (Windows 11 WinRT SpeechSynthesizer + PlaySoundW)
// ---------------------------------------------------------------------------

fn tts_worker(
    rx: Receiver<Cmd>,
    mut config: Config,
    hwnd_raw: isize,
    events: Arc<Mutex<Vec<Event>>>,
) {
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };

    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Update(new_cfg) => config = new_cfg,
            Cmd::Speak(text) => {
                STOP_AUDIO.store(false, Ordering::Relaxed);
                SPEAKING.store(true, Ordering::Relaxed);
                let played_neural = config.is_gemini()
                    && !config.api_key.is_empty()
                    && !config.tts_voice.eq_ignore_ascii_case("windows")
                    && synthesize_gemini_tts(&config.api_key, &config.tts_voice, &text).is_ok();
                if !played_neural && !STOP_AUDIO.load(Ordering::Relaxed) {
                    let _ = synthesize_and_play(&text, &config.language);
                }
                let was_stopped = STOP_AUDIO.swap(false, Ordering::Relaxed);
                SPEAKING.store(false, Ordering::Relaxed);
                if !was_stopped {
                    push_event(hwnd_raw, &events, Event::TtsFinished);
                }
            }
            Cmd::StopSpeak => {
                STOP_AUDIO.store(true, Ordering::Relaxed);
                SPEAKING.store(false, Ordering::Relaxed);
                unsafe {
                    let _ = PlaySoundW(PCWSTR::null(), None, SND_PURGE);
                }
            }
            Cmd::Quit => break,
            _ => {}
        }
    }
}

fn synthesize_and_play(text: &str, language: &str) -> Result<(), ()> {
    let synth = SpeechSynthesizer::new().map_err(|_| ())?;
    if !language.is_empty()
        && let Ok(voices) = SpeechSynthesizer::AllVoices()
    {
        let lang_prefix = language.to_lowercase();
        let count = voices.Size().unwrap_or(0);
        for i in 0..count {
            if let Ok(voice) = voices.GetAt(i)
                && let Ok(vlang) = voice.Language()
                && vlang
                    .to_string_lossy()
                    .to_lowercase()
                    .starts_with(&lang_prefix)
            {
                let _ = synth.SetVoice(&voice);
                break;
            }
        }
    }

    let op = synth
        .SynthesizeTextToStreamAsync(&HSTRING::from(text))
        .map_err(|_| ())?;
    let stream = op.join().map_err(|_| ())?;
    let size = stream.Size().map_err(|_| ())? as u32;
    if size == 0 {
        return Ok(());
    }

    let input = stream.GetInputStreamAt(0).map_err(|_| ())?;
    let buf = Buffer::Create(size).map_err(|_| ())?;
    let read_op = input
        .ReadAsync(&buf, size, InputStreamOptions::None)
        .map_err(|_| ())?;
    let filled = read_op.join().map_err(|_| ())?;
    let len = filled.Length().map_err(|_| ())? as usize;
    let mut wav_bytes = vec![0u8; len];
    let reader = DataReader::FromBuffer(&filled).map_err(|_| ())?;
    reader.ReadBytes(&mut wav_bytes).map_err(|_| ())?;

    play_wav_interruptible(&wav_bytes);
    Ok(())
}

/// Plays a RIFF WAV buffer asynchronously on the calling (TTS) thread while polling `STOP_AUDIO` every 25 ms,
/// so `PlaySoundW(NULL, SND_PURGE)` executes on the SAME thread and cuts audio in <25 ms reliably on Windows 11.
fn play_wav_interruptible(wav: &[u8]) {
    if wav.len() < 44 || STOP_AUDIO.load(Ordering::Relaxed) {
        return;
    }
    let byte_rate = u32::from_le_bytes([wav[28], wav[29], wav[30], wav[31]]).max(16_000);
    let data_bytes = wav.len().saturating_sub(44) as u64;
    let duration_ms = ((data_bytes * 1000) / u64::from(byte_rate)).clamp(200, 60_000);
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav.as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(duration_ms + 120) {
        if STOP_AUDIO.load(Ordering::Relaxed) {
            unsafe {
                let _ = PlaySoundW(PCWSTR::null(), None, SND_PURGE);
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    // Keep `wav` alive until playback finishes, then purge cleanly so the pointer is never read after drop.
    unsafe {
        let _ = PlaySoundW(PCWSTR::null(), None, SND_PURGE);
    }
    let _ = wav.as_ptr() as *const c_void;
}

/// Transcribes WAV audio natively using Google Gemini 2.5 Flash (multimodal audio input, no Whisper needed).
fn transcribe_gemini(config: &Config, wav: &[u8]) -> Result<String, String> {
    if config.api_key.is_empty() {
        return Err("Gemini API key is missing.".into());
    }
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent?key={}",
        config.api_key
    );
    let payload = serde_json::json!({
        "contents": [{
            "parts": [
                { "text": "Transcreva exatamente o áudio em português do Brasil. Retorne só o texto falado, sem aspas. Se só ruído/silêncio, retorne vazio." },
                { "inline_data": { "mime_type": "audio/wav", "data": b64_encode(wav) } }
            ]
        }],
        "generationConfig": {
            "temperature": 0.0,
            "maxOutputTokens": 128,
            "thinkingConfig": { "thinkingBudget": 0 }
        }
    });
    let mut resp = http_agent()
        .post(&url)
        .header("Content-Type", "application/json")
        .send_json(&payload)
        .map_err(|e| format!("Gemini STT failed: {e}"))?;
    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Gemini STT read failed: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "Gemini STT HTTP {status}: {}",
            body.chars().take(180).collect::<String>()
        ));
    }
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("Gemini STT invalid JSON: {e}"))?;
    let text = json["candidates"][0]["content"]["parts"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    Ok(text)
}

/// Synthesizes natural deep male speech ("Jarvis" style) using Google Gemini Neural TTS.
/// Tries `gemini-3.8-flash-lite-tts` first for lowest latency, falling back to `gemini-2.5-flash-preview-tts`.
/// Returns 24 kHz 16-bit PCM, wraps in WAV, and plays directly via Win32 `PlaySoundW`.
fn synthesize_gemini_tts(api_key: &str, voice: &str, text: &str) -> Result<(), ()> {
    let voice_name = match voice {
        "Charon" | "Fenrir" | "Orus" | "Puck" | "Kore" | "Aoede" => voice,
        _ => "Charon",
    };
    let payload = serde_json::json!({
        "contents": [{ "parts": [{ "text": text }] }],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {
                "voiceConfig": {
                    "prebuiltVoiceConfig": { "voiceName": voice_name }
                }
            }
        }
    });
    let mut body_opt = None;
    for model in ["gemini-3.8-flash-lite-tts", "gemini-2.5-flash-preview-tts"] {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={api_key}"
        );
        if let Ok(mut resp) = http_agent()
            .post(&url)
            .header("Content-Type", "application/json")
            .send_json(&payload)
            && (200..300).contains(&resp.status().as_u16())
            && let Ok(body) = resp.body_mut().read_to_string()
        {
            body_opt = Some(body);
            break;
        }
    }
    let body = body_opt.ok_or(())?;
    let json: serde_json::Value = serde_json::from_str(&body).map_err(|_| ())?;
    let b64 = json["candidates"][0]["content"]["parts"][0]["inlineData"]["data"]
        .as_str()
        .ok_or(())?;
    let pcm = b64_decode(b64).ok_or(())?;
    if pcm.is_empty() {
        return Err(());
    }
    let wav = if pcm.starts_with(b"RIFF") {
        pcm
    } else {
        // Gemini TTS returns raw 24 kHz 16-bit signed mono PCM.
        encode_wav_rate(&pcm, 24_000)
    };
    play_wav_interruptible(&wav);
    Ok(())
}

fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn b64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((((b & 0x0F) << 4) | (c >> 2)) as u8);
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((((c & 0x03) << 6) | d) as u8);
            }
        }
    }
    Some(out)
}

/// Returns true when the user issues an instant stop/silence command ("Jarvis, parar", "silêncio", "cancela", "não precisa falar").
pub fn is_stop_command(text: &str) -> bool {
    let lower = normalize_word(text);
    if lower.is_empty() {
        return false;
    }
    if matches!(
        lower.as_str(),
        "para"
            | "parar"
            | "pare"
            | "stop"
            | "quiet"
            | "silencio"
            | "quieto"
            | "chega"
            | "cancela"
            | "cancelar"
            | "cancel"
            | "shush"
    ) {
        return true;
    }
    let words: Vec<&str> = lower.split_whitespace().collect();
    if words.len() <= 5
        && words.iter().any(|w| {
            matches!(
                *w,
                "parar"
                    | "pare"
                    | "silencio"
                    | "quieto"
                    | "chega"
                    | "cancela"
                    | "cancelar"
                    | "stop"
            )
        })
    {
        return true;
    }
    [
        "pode parar",
        "para de falar",
        "pare de falar",
        "para ai",
        "parar agora",
        "cala a boca",
        "fica quieto",
        "fique quieto",
        "nao precisa falar",
        "nao fale",
        "nao fala",
        "deixa pra la",
        "esquece",
        "cancelar tudo",
        "shut up",
        "stop talking",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Returns true if the utterance contains both the assistant's name (anywhere in the sentence) and a stop/silence command
/// (e.g. "Jarvis, parar", "para aí Jarvis", "não precisa falar nada não, Jarvis").
fn is_stop_with_wake(text: &str, assistant_name: &str) -> bool {
    let wake = normalize_word(assistant_name);
    if wake.is_empty() {
        return false;
    }
    let norm = normalize_word(text);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let wake_parts: Vec<&str> = wake.split_whitespace().collect();
    let has_wake = !wake_parts.is_empty()
        && words.len() >= wake_parts.len()
        && (0..=words.len() - wake_parts.len()).any(|i| {
            wake_parts
                .iter()
                .enumerate()
                .all(|(j, part)| fuzzy_word_match(words[i + j], part))
        });
    if !has_wake {
        return false;
    }
    // Check both the full sentence and the sentence with the assistant's name removed.
    let without_wake: String = words
        .iter()
        .copied()
        .filter(|w| !wake_parts.iter().any(|p| fuzzy_word_match(w, p)))
        .collect::<Vec<_>>()
        .join(" ");
    is_stop_command(&norm) || is_stop_command(&without_wake)
}

/// Returns true when the user signals the conversation is over (e.g. "por enquanto é só isso", "valeu Jarvis").
pub fn is_farewell(text: &str) -> bool {
    let lower = normalize_word(text);
    [
        "por enquanto e so",
        "e so isso",
        "so isso",
        "pode fechar",
        "tchau",
        "ate mais",
        "encerra",
        "encerrar",
        "para de ouvir",
        "obrigado",
        "obrigada",
        "valeu",
        "beleza e isso",
        "era so isso",
        "thats all",
        "goodbye",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Strips light Markdown formatting (`**`, `` ` ``, bullet markers) so spoken answers sound natural.
fn clean_for_speech(text: &str) -> String {
    text.replace("**", "")
        .replace('`', "")
        .lines()
        .map(|line| {
            line.trim()
                .trim_start_matches("- ")
                .trim_start_matches("* ")
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(". ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_word_matches_with_and_without_command() {
        assert_eq!(match_wake_word("Jarvis", "Jarvis"), Some(String::new()));
        assert_eq!(
            match_wake_word("Ei Jarvis, bom dia!", "Jarvis"),
            Some("bom dia!".into())
        );
        assert_eq!(
            match_wake_word("Olá Sexta-Feira, abre o WhatsApp", "Sexta-Feira"),
            Some("abre o WhatsApp".into())
        );
        assert_eq!(match_wake_word("Bom dia pessoal", "Jarvis"), None);
    }
}
