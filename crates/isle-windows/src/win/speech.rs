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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Media::SpeechSynthesis::SpeechSynthesizer;
use windows::Storage::Streams::{Buffer, DataReader, InputStreamOptions};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Media::Audio::{
    HWAVEIN, PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_PURGE, SND_SYNC, WAVE_FORMAT_PCM,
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
const SPEECH_RMS_THRESHOLD: f32 = 0.018;
/// How long silence after speech ends an utterance (ms).
const SILENCE_END_MS: u64 = 1200;
/// Maximum single utterance duration (s).
const MAX_UTTERANCE_S: u64 = 15;
/// Pre-roll chunks kept before speech starts so the first syllable is never clipped (300 ms).
const PREROLL_CHUNKS: usize = 3;
/// Minimum active speech chunks required to send audio to STT (300 ms).
const MIN_SPEECH_CHUNKS: usize = 3;

/// Global flag set while TTS is speaking so the wake-word listener pauses and never hears itself.
static SPEAKING: AtomicBool = AtomicBool::new(false);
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
}

/// Snapshot of speech-relevant settings shared with the background worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub wake_enabled: bool,
    pub assistant_name: String,
    pub tts_enabled: bool,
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

    pub fn resolved_stt_url(&self) -> String {
        if !self.stt_url.is_empty() {
            return self.stt_url.clone();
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

    /// Immediately stops any ongoing TTS playback.
    pub fn stop_speaking(&self) {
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
            // Pause wake listening while TTS is speaking so it doesn't trigger on itself.
            if SPEAKING.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            cancel.store(false, Ordering::Relaxed);
            // Wait up to 1.5s for speech onset; if silent, loop to re-check commands/config.
            match record_utterance(&cancel, Duration::from_millis(1500), false) {
                Ok(Some(wav)) => {
                    if SPEAKING.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    if let Ok(text) = transcribe_wav(&config, &wav)
                        && let Some(after_wake) = match_wake_word(&text, &config.assistant_name)
                    {
                        if after_wake.is_empty() {
                            // User said just the wake word (e.g. "Jarvis") -> open listening and capture command!
                            push_event(hwnd_raw, &events, Event::WakeTriggered);
                            push_event(hwnd_raw, &events, Event::ListeningStarted);
                            match record_utterance(&cancel, Duration::from_secs(6), true) {
                                Ok(Some(cmd_wav)) => match transcribe_wav(&config, &cmd_wav) {
                                    Ok(cmd_text) => {
                                        let trimmed = cmd_text.trim().to_owned();
                                        if trimmed.is_empty() {
                                            push_event(hwnd_raw, &events, Event::ListeningStopped);
                                        } else {
                                            push_event(hwnd_raw, &events, Event::Command(trimmed));
                                        }
                                    }
                                    Err(err) => push_event(hwnd_raw, &events, Event::Error(err)),
                                },
                                Ok(None) => push_event(hwnd_raw, &events, Event::ListeningStopped),
                                Err(err) => push_event(hwnd_raw, &events, Event::Error(err)),
                            }
                            MIC_LEVEL.store(0, Ordering::Relaxed);
                        } else {
                            // User said wake word + full command in one breath (e.g. "Jarvis, abre o WhatsApp")!
                            push_event(hwnd_raw, &events, Event::Command(after_wake));
                        }
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    // Microphone temporarily unavailable; back off briefly.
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
            if last_voice.elapsed() >= Duration::from_millis(SILENCE_END_MS)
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

/// Wraps raw 16 kHz 16-bit mono PCM bytes in a standard RIFF WAVE header.
fn encode_wav(pcm: &[u8]) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let byte_rate = SAMPLE_RATE * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8);
    let block_align = CHANNELS * (BITS_PER_SAMPLE / 8);
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&CHANNELS.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

/// Sends a WAV buffer to a Whisper-compatible `/audio/transcriptions` endpoint using `multipart/form-data`.
fn transcribe_wav(config: &Config, wav: &[u8]) -> Result<String, String> {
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

    // Look for the wake name near the beginning of the utterance (within the first 3 words, e.g. "Ei Jarvis, ...").
    let search_limit = words.len().saturating_sub(wake_parts.len()).min(3);
    for i in 0..=search_limit {
        let matched = wake_parts
            .iter()
            .enumerate()
            .all(|(j, part)| words[i + j].2 == *part);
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
                SPEAKING.store(true, Ordering::Relaxed);
                let _ = synthesize_and_play(&text, &config.language);
                SPEAKING.store(false, Ordering::Relaxed);
                push_event(hwnd_raw, &events, Event::TtsFinished);
            }
            Cmd::StopSpeak => {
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

    // Play the synthesized WAV synchronously on this dedicated TTS thread; StopSpeak cancels it with SND_PURGE.
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav_bytes.as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_SYNC | SND_NODEFAULT,
        );
    }
    let _ = wav_bytes.as_ptr() as *const c_void;
    Ok(())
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
