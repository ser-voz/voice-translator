// Voice Translator — push-to-talk голосовой переводчик для игр.
// Зажал клавишу -> сказал -> отпустил -> перевод поверх игры + в буфере обмена.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use base64::Engine as _;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::FromSample;
use eframe::egui::{self, Color32, RichText, ViewportCommand};
use rdev::{EventType, Key};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const DEFAULT_PROMPT: &str = include_str!("../prompt.txt");

const WHISPER_JUNK: &[&str] = &[
    "продолжение следует", "субтитры", "dimatorzok", "спасибо за просмотр",
    "редактор субтитров", "корректор", "подписывайтесь на канал",
    "thanks for watching", "thank you for watching",
];

const GEMINI_AUDIO_SUFFIX: &str = "\n\nThe input is an AUDIO voice message. Respond with JSON: \
\"original\" = exact transcript in the spoken language, \"translation\" = the chat translation \
following the rules above. If there is no clear speech, return empty strings.";

const FG: Color32 = Color32::WHITE;
const FG_SUB: Color32 = Color32::from_rgb(139, 147, 161);
const FG_STATUS: Color32 = Color32::from_rgb(245, 196, 81);
const FG_ERROR: Color32 = Color32::from_rgb(255, 107, 107);

// ------------------------------------------------------------------ config

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Config {
    groq_api_key: String,
    gemini_api_key: String,
    providers: Vec<String>,
    hotkey: String,
    repeat_hotkey: String,
    exit_hotkey: String,
    source_language: String,
    groq_stt_model: String,
    groq_llm_model: String,
    gemini_model: String,
    temperature: f32,
    copy_to_clipboard: bool,
    show_original: bool,
    autohide_seconds: f32,
    position: [f32; 2],
    width: f32,
    font_size: f32,
    opacity: f32,
    mic_device: Option<String>,
    min_record_seconds: f32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            groq_api_key: String::new(),
            gemini_api_key: String::new(),
            providers: vec!["groq".into(), "gemini".into()],
            hotkey: "F8".into(),
            repeat_hotkey: "F9".into(),
            exit_hotkey: "Ctrl+Alt+Q".into(),
            source_language: "ru".into(),
            groq_stt_model: "whisper-large-v3-turbo".into(),
            groq_llm_model: "openai/gpt-oss-120b".into(),
            gemini_model: "gemini-flash-lite-latest".into(),
            temperature: 0.3,
            copy_to_clipboard: true,
            show_original: true,
            autohide_seconds: 12.0,
            position: [100.0, 100.0],
            width: 700.0,
            font_size: 22.0,
            opacity: 0.88,
            mic_device: None,
            min_record_seconds: 0.4,
        }
    }
}

fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn config_path() -> PathBuf {
    app_dir().join("config.json")
}

fn load_config() -> (Config, bool) {
    let path = config_path();
    match std::fs::read_to_string(&path) {
        Ok(s) => match serde_json::from_str::<Config>(&s) {
            Ok(mut c) => {
                // Groq отключил Llama на бесплатном тарифе — переводим старые конфиги на новую модель
                if c.groq_llm_model.starts_with("llama-") {
                    c.groq_llm_model = Config::default().groq_llm_model;
                    save_config(&c);
                }
                (c, false)
            }
            Err(e) => {
                log(&format!("config.json: {e}"));
                (Config::default(), false)
            }
        },
        Err(_) => {
            let c = Config::default();
            save_config(&c);
            (c, true)
        }
    }
}

fn save_config(c: &Config) {
    if let Ok(s) = serde_json::to_string_pretty(c) {
        let _ = std::fs::write(config_path(), s);
    }
}

fn load_prompt() -> String {
    let path = app_dir().join("prompt.txt");
    match std::fs::read_to_string(&path) {
        Ok(s) if !s.trim().is_empty() => s,
        _ => {
            let _ = std::fs::write(&path, DEFAULT_PROMPT);
            DEFAULT_PROMPT.to_string()
        }
    }
}

fn log(msg: &str) {
    eprintln!("{msg}");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(app_dir().join("translator.log"))
    {
        let _ = writeln!(f, "{msg}");
    }
}

// ------------------------------------------------------------------ audio

#[derive(Clone)]
struct Rec {
    buf: Arc<Mutex<Vec<f32>>>,
    on: Arc<AtomicBool>,
    sr: u32,
    ok: bool,
}

fn open_mic(device_name: &Option<String>, rec: &mut Rec) -> Result<cpal::Stream> {
    let host = cpal::default_host();
    let device = match device_name {
        Some(name) if !name.is_empty() => {
            let needle = name.to_lowercase();
            host.input_devices()?
                .find(|d| d.name().map(|n| n.to_lowercase().contains(&needle)).unwrap_or(false))
                .ok_or_else(|| anyhow!("микрофон «{name}» не найден"))?
        }
        _ => host.default_input_device().ok_or_else(|| anyhow!("микрофон не найден"))?,
    };
    let supported = device.default_input_config()?;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    rec.sr = config.sample_rate.0;

    let stream = match format {
        cpal::SampleFormat::F32 => build_stream::<f32>(&device, &config, rec),
        cpal::SampleFormat::I16 => build_stream::<i16>(&device, &config, rec),
        cpal::SampleFormat::U16 => build_stream::<u16>(&device, &config, rec),
        cpal::SampleFormat::I32 => build_stream::<i32>(&device, &config, rec),
        other => bail!("неподдерживаемый формат микрофона: {other:?}"),
    }?;
    stream.play()?;
    rec.ok = true;
    Ok(stream)
}

fn build_stream<T>(device: &cpal::Device, config: &cpal::StreamConfig, rec: &Rec) -> Result<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels.max(1) as usize;
    let buf = rec.buf.clone();
    let on = rec.on.clone();
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            if !on.load(Ordering::Relaxed) {
                return;
            }
            if let Ok(mut b) = buf.lock() {
                for frame in data.chunks(channels) {
                    let sum: f32 = frame.iter().map(|&s| f32::from_sample_(s)).sum();
                    b.push(sum / frame.len() as f32);
                }
            }
        },
        |e| log(&format!("audio: {e}")),
        None,
    )?;
    Ok(stream)
}

/// Моно f32 -> WAV 16 бит. Если частота кратна 16 кГц — уменьшаем до 16 кГц (меньше трафика).
fn wav_bytes(samples: &[f32], sr: u32) -> Result<Vec<u8>> {
    let (data, rate): (Vec<f32>, u32) = if sr > 16000 && sr % 16000 == 0 {
        let k = (sr / 16000) as usize;
        (samples.chunks(k).map(|c| c.iter().sum::<f32>() / c.len() as f32).collect(), 16000)
    } else {
        (samples.to_vec(), sr)
    };
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cur = std::io::Cursor::new(Vec::new());
    {
        let mut w = hound::WavWriter::new(&mut cur, spec)?;
        for s in data {
            w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16)?;
        }
        w.finalize()?;
    }
    Ok(cur.into_inner())
}

// ------------------------------------------------------------------ translation

fn clean(s: &str) -> String {
    let t = s.trim();
    let pairs = [('"', '"'), ('\'', '\''), ('«', '»'), ('“', '”')];
    for (a, b) in pairs {
        if t.chars().count() >= 2 && t.starts_with(a) && t.ends_with(b) {
            let inner: String = t.chars().skip(1).take(t.chars().count() - 2).collect();
            return inner.trim().to_string();
        }
    }
    t.to_string()
}

fn is_junk(s: &str) -> bool {
    let t = s.to_lowercase();
    !t.chars().any(|c| c.is_alphanumeric()) || WHISPER_JUNK.iter().any(|j| t.contains(j))
}

fn check(r: reqwest::blocking::Response, name: &str) -> Result<Value> {
    let status = r.status();
    let text = r.text()?;
    if status.as_u16() == 429 {
        bail!("{name}: лимит запросов исчерпан (429)");
    }
    if !status.is_success() {
        let short: String = text.chars().take(200).collect();
        bail!("{name}: HTTP {status} {short}");
    }
    serde_json::from_str(&text).with_context(|| format!("{name}: не удалось разобрать ответ"))
}

struct Translator {
    cfg: Config,
    prompt: String,
    http: reqwest::blocking::Client,
}

impl Translator {
    fn new(cfg: Config, prompt: String) -> Self {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(25))
            .build()
            .expect("http client");
        Self { cfg, prompt, http }
    }

    /// (оригинал, перевод, провайдер)
    fn translate_audio(&self, wav: &[u8]) -> Result<(String, String, &'static str)> {
        let mut errors = Vec::new();
        for p in &self.cfg.providers {
            let res = match p.as_str() {
                "groq" if !self.cfg.groq_api_key.is_empty() => self.groq(wav).map(|(o, t)| (o, t, "groq")),
                "gemini" if !self.cfg.gemini_api_key.is_empty() => {
                    self.gemini_audio(wav).map(|(o, t)| (o, t, "gemini"))
                }
                _ => continue,
            };
            match res {
                Ok(v) => return Ok(v),
                Err(e) => {
                    log(&format!("{e:#}"));
                    errors.push(format!("{e:#}"));
                }
            }
        }
        if errors.is_empty() {
            bail!("Нет API-ключей в config.json");
        }
        bail!(errors.join(" | "))
    }

    fn groq(&self, wav: &[u8]) -> Result<(String, String)> {
        let original = self.groq_stt(wav)?;
        if is_junk(&original) {
            return Ok((String::new(), String::new()));
        }
        let tr = self.groq_llm(&original)?;
        Ok((original, tr))
    }

    fn groq_stt(&self, wav: &[u8]) -> Result<String> {
        use reqwest::blocking::multipart::{Form, Part};
        let part = Part::bytes(wav.to_vec()).file_name("speech.wav").mime_str("audio/wav")?;
        let mut form = Form::new()
            .text("model", self.cfg.groq_stt_model.clone())
            .text("response_format", "json")
            .text("temperature", "0")
            .part("file", part);
        if !self.cfg.source_language.is_empty() {
            form = form.text("language", self.cfg.source_language.clone());
        }
        let r = self
            .http
            .post("https://api.groq.com/openai/v1/audio/transcriptions")
            .bearer_auth(&self.cfg.groq_api_key)
            .multipart(form)
            .send()?;
        let v = check(r, "Groq Whisper")?;
        Ok(v["text"].as_str().unwrap_or("").trim().to_string())
    }

    fn groq_llm(&self, text: &str) -> Result<String> {
        let mut body = json!({
            "model": self.cfg.groq_llm_model,
            "temperature": self.cfg.temperature,
            "max_tokens": 1024,
            "messages": [
                {"role": "system", "content": self.prompt},
                {"role": "user", "content": text},
            ],
        });
        // gpt-oss — «думающая» модель: минимум рассуждений = быстрее ответ
        if self.cfg.groq_llm_model.contains("gpt-oss") {
            body["reasoning_effort"] = json!("low");
        }
        let r = self
            .http
            .post("https://api.groq.com/openai/v1/chat/completions")
            .bearer_auth(&self.cfg.groq_api_key)
            .json(&body)
            .send()?;
        let v = check(r, "Groq LLM")?;
        Ok(clean(v["choices"][0]["message"]["content"].as_str().unwrap_or("")))
    }

    fn gemini_audio(&self, wav: &[u8]) -> Result<(String, String)> {
        let body = json!({
            "systemInstruction": {"parts": [{"text": format!("{}{}", self.prompt, GEMINI_AUDIO_SUFFIX)}]},
            "contents": [{"role": "user", "parts": [
                {"inline_data": {"mime_type": "audio/wav",
                                 "data": base64::engine::general_purpose::STANDARD.encode(wav)}},
                {"text": "Translate this voice message."}
            ]}],
            "generationConfig": {
                "temperature": self.cfg.temperature,
                "maxOutputTokens": 1024,
                "responseMimeType": "application/json",
                "responseSchema": {
                    "type": "OBJECT",
                    "properties": {"original": {"type": "STRING"}, "translation": {"type": "STRING"}},
                    "required": ["original", "translation"]
                }
            }
        });
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
            self.cfg.gemini_model
        );
        let r = self
            .http
            .post(url)
            .header("x-goog-api-key", &self.cfg.gemini_api_key)
            .json(&body)
            .send()?;
        let v = check(r, "Gemini")?;
        let text: String = v["candidates"][0]["content"]["parts"]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .filter(|p| !p["thought"].as_bool().unwrap_or(false))
                    .filter_map(|p| p["text"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        let data: Value = serde_json::from_str(&text).context("Gemini: ответ не JSON")?;
        let original = data["original"].as_str().unwrap_or("").trim().to_string();
        if is_junk(&original) {
            return Ok((String::new(), String::new()));
        }
        Ok((original, clean(data["translation"].as_str().unwrap_or(""))))
    }
}

// ------------------------------------------------------------------ hotkeys

enum Msg {
    Listening,
    Working,
    Result { tr: String, original: String, provider: &'static str, secs: f32 },
    Error(String),
    Hide,
    Repeat,
    Exit,
}

#[derive(Clone)]
struct Notifier {
    tx: Sender<Msg>,
    ctx: egui::Context,
}

impl Notifier {
    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
        self.ctx.request_repaint();
    }
}

#[derive(Default)]
struct Mods {
    ctrl: bool,
    alt: bool,
    shift: bool,
}

impl Mods {
    fn update(&mut self, k: Key, down: bool) {
        match k {
            Key::ControlLeft | Key::ControlRight => self.ctrl = down,
            Key::Alt | Key::AltGr => self.alt = down,
            Key::ShiftLeft | Key::ShiftRight => self.shift = down,
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
struct Combo {
    ctrl: bool,
    alt: bool,
    shift: bool,
    key: Key,
}

impl Combo {
    fn parse(s: &str) -> Option<Combo> {
        let mut c = Combo { ctrl: false, alt: false, shift: false, key: Key::Unknown(0) };
        let mut key = None;
        for part in s.split('+').map(|p| p.trim().to_lowercase()) {
            match part.as_str() {
                "ctrl" | "control" => c.ctrl = true,
                "alt" => c.alt = true,
                "shift" => c.shift = true,
                "" => {}
                other => key = parse_key(other),
            }
        }
        c.key = key?;
        Some(c)
    }

    fn matches(&self, k: Key, m: &Mods) -> bool {
        k == self.key && m.ctrl == self.ctrl && m.alt == self.alt && m.shift == self.shift
    }
}

fn parse_key(s: &str) -> Option<Key> {
    let s = s.trim().to_lowercase().replace([' ', '_', '-'], "");
    let k = match s.as_str() {
        "f1" => Key::F1, "f2" => Key::F2, "f3" => Key::F3, "f4" => Key::F4,
        "f5" => Key::F5, "f6" => Key::F6, "f7" => Key::F7, "f8" => Key::F8,
        "f9" => Key::F9, "f10" => Key::F10, "f11" => Key::F11, "f12" => Key::F12,
        "capslock" | "caps" => Key::CapsLock,
        "scrolllock" => Key::ScrollLock,
        "pause" => Key::Pause,
        "insert" | "ins" => Key::Insert,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "pgup" => Key::PageUp,
        "pagedown" | "pgdn" => Key::PageDown,
        "alt" | "leftalt" => Key::Alt,
        "altgr" | "rightalt" => Key::AltGr,
        "ctrl" | "leftctrl" => Key::ControlLeft,
        "rightctrl" => Key::ControlRight,
        "shift" | "leftshift" => Key::ShiftLeft,
        "rightshift" => Key::ShiftRight,
        "tab" => Key::Tab,
        "`" | "~" | "backquote" | "tilde" => Key::BackQuote,
        "a" => Key::KeyA, "b" => Key::KeyB, "c" => Key::KeyC, "d" => Key::KeyD,
        "e" => Key::KeyE, "f" => Key::KeyF, "g" => Key::KeyG, "h" => Key::KeyH,
        "i" => Key::KeyI, "j" => Key::KeyJ, "k" => Key::KeyK, "l" => Key::KeyL,
        "m" => Key::KeyM, "n" => Key::KeyN, "o" => Key::KeyO, "p" => Key::KeyP,
        "q" => Key::KeyQ, "r" => Key::KeyR, "s" => Key::KeyS, "t" => Key::KeyT,
        "u" => Key::KeyU, "v" => Key::KeyV, "w" => Key::KeyW, "x" => Key::KeyX,
        "y" => Key::KeyY, "z" => Key::KeyZ,
        "0" => Key::Num0, "1" => Key::Num1, "2" => Key::Num2, "3" => Key::Num3,
        "4" => Key::Num4, "5" => Key::Num5, "6" => Key::Num6, "7" => Key::Num7,
        "8" => Key::Num8, "9" => Key::Num9,
        _ => return None,
    };
    Some(k)
}

fn spawn_hotkeys(cfg: Config, rec: Rec, tr: Arc<Translator>, n: Notifier) {
    let ptt = parse_key(&cfg.hotkey);
    let repeat = Combo::parse(&cfg.repeat_hotkey);
    let exit = Combo::parse(&cfg.exit_hotkey);

    std::thread::spawn(move || {
        let Some(ptt) = ptt else {
            n.send(Msg::Error(format!("Неизвестная клавиша \"{}\" в config.json", cfg.hotkey)));
            return;
        };
        let n_err = n.clone();
        let mut mods = Mods::default();
        let min_samples = (cfg.min_record_seconds * rec.sr as f32) as usize;
        let copy = cfg.copy_to_clipboard;

        let res = rdev::listen(move |ev| match ev.event_type {
            EventType::KeyPress(k) => {
                mods.update(k, true);
                if k == ptt {
                    if !rec.ok {
                        n.send(Msg::Error("Микрофон не подключён".into()));
                    } else if !rec.on.load(Ordering::SeqCst) {
                        if let Ok(mut b) = rec.buf.lock() {
                            b.clear();
                        }
                        rec.on.store(true, Ordering::SeqCst);
                        n.send(Msg::Listening);
                    }
                } else if repeat.map_or(false, |c| c.matches(k, &mods)) {
                    n.send(Msg::Repeat);
                } else if exit.map_or(false, |c| c.matches(k, &mods)) {
                    n.send(Msg::Exit);
                }
            }
            EventType::KeyRelease(k) => {
                mods.update(k, false);
                if k == ptt && rec.on.swap(false, Ordering::SeqCst) {
                    let samples = rec.buf.lock().map(|mut b| std::mem::take(&mut *b)).unwrap_or_default();
                    if samples.len() < min_samples {
                        n.send(Msg::Hide);
                        return;
                    }
                    n.send(Msg::Working);
                    let (tr, n2, sr) = (tr.clone(), n.clone(), rec.sr);
                    std::thread::spawn(move || work(samples, sr, &tr, &n2, copy));
                }
            }
            _ => {}
        });
        if let Err(e) = res {
            n_err.send(Msg::Error(format!("Горячие клавиши не работают: {e:?}")));
        }
    });
}

fn work(samples: Vec<f32>, sr: u32, tr: &Translator, n: &Notifier, copy: bool) {
    let t0 = Instant::now();
    match wav_bytes(&samples, sr).and_then(|w| tr.translate_audio(&w)) {
        Ok((original, t, provider)) if !t.is_empty() => {
            if copy {
                if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(t.clone())) {
                    log(&format!("clipboard: {e}"));
                }
            }
            log(&format!("[{provider}] {original} -> {t}"));
            n.send(Msg::Result { tr: t, original, provider, secs: t0.elapsed().as_secs_f32() });
        }
        Ok(_) => n.send(Msg::Error("Не расслышал, попробуй ещё раз".into())),
        Err(e) => n.send(Msg::Error(format!("{e:#}"))),
    }
}

// ------------------------------------------------------------------ overlay

struct App {
    cfg: Config,
    rx: Receiver<Msg>,
    visible: bool,
    main: String,
    sub: String,
    color: Color32,
    hide_at: Option<Instant>,
    last: Option<(String, String)>,
    last_h: f32,
    save_pos_at: Option<Instant>,
    next_top: Instant,
}

impl App {
    fn show(&mut self, ctx: &egui::Context, main: String, sub: String, color: Color32, autohide: bool) {
        self.main = main;
        self.sub = sub;
        self.color = color;
        if !self.visible {
            self.visible = true;
            let [x, y] = self.cfg.position;
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(x, y)));
            ctx.send_viewport_cmd(ViewportCommand::MousePassthrough(false));
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        }
        self.hide_at = (autohide && self.cfg.autohide_seconds > 0.0)
            .then(|| Instant::now() + Duration::from_secs_f32(self.cfg.autohide_seconds));
    }

    fn hide(&mut self, ctx: &egui::Context) {
        self.hide_at = None;
        if self.visible {
            self.visible = false;
            // Уводим окно за экран и пропускаем клики сквозь него
            ctx.send_viewport_cmd(ViewportCommand::MousePassthrough(true));
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(-20000.0, -20000.0)));
        }
    }

    fn sub_for(&self, original: &str) -> String {
        if self.cfg.show_original { original.to_string() } else { String::new() }
    }
}

impl eframe::App for App {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Listening => self.show(ctx, "● Слушаю...".into(), String::new(), FG_STATUS, false),
                Msg::Working => self.show(ctx, "Перевожу...".into(), String::new(), FG_STATUS, false),
                Msg::Hide => self.hide(ctx),
                Msg::Error(e) => self.show(ctx, e, String::new(), FG_ERROR, true),
                Msg::Result { tr, original, provider, secs } => {
                    let sub = self.sub_for(&original);
                    let sub = if sub.is_empty() { sub } else { format!("{sub}   ·  {provider} {secs:.1}s") };
                    self.last = Some((tr.clone(), original));
                    self.show(ctx, tr, sub, FG, true);
                }
                Msg::Repeat => {
                    if let Some((tr, original)) = self.last.clone() {
                        let sub = self.sub_for(&original);
                        self.show(ctx, tr, sub, FG, true);
                    }
                }
                Msg::Exit => ctx.send_viewport_cmd(ViewportCommand::Close),
            }
        }

        let now = Instant::now();
        if let Some(t) = self.hide_at {
            if now >= t {
                self.hide(ctx);
            } else {
                ctx.request_repaint_after(t - now);
            }
        }

        // Сохраняем позицию после перетаскивания
        if let Some(t) = self.save_pos_at {
            if now >= t {
                self.save_pos_at = None;
                if let Some(r) = ctx.input(|i| i.viewport().outer_rect) {
                    if r.min.x > -10000.0 {
                        self.cfg.position = [r.min.x, r.min.y];
                        save_config(&self.cfg);
                    }
                }
            } else {
                ctx.request_repaint_after(t - now);
            }
        }

        // Игры иногда перекрывают окно — периодически возвращаемся наверх
        if self.visible && now >= self.next_top {
            self.next_top = now + Duration::from_secs(2);
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        }
        if self.visible {
            ctx.request_repaint_after(Duration::from_secs(2));
        }

        let mut want_hide = false;
        let mut drag_started = false;
        let mut drag_stopped = false;
        let mut height = None;

        egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
            if !self.visible {
                return;
            }
            let alpha = (self.cfg.opacity.clamp(0.2, 1.0) * 255.0) as u8;
            let fs = self.cfg.font_size;
            let inner = egui::Frame::none()
                .fill(Color32::from_rgba_unmultiplied(20, 22, 26, alpha))
                .rounding(10.0)
                .inner_margin(egui::Margin::symmetric(16.0, 10.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(&self.main).size(fs).strong().color(self.color));
                    if !self.sub.is_empty() {
                        ui.label(RichText::new(&self.sub).size((fs * 0.55).max(11.0)).color(FG_SUB));
                    }
                });
            let rect = inner.response.rect;
            height = Some(rect.height());
            let resp = ui.interact(rect, egui::Id::new("overlay_drag"), egui::Sense::click_and_drag());
            drag_started = resp.drag_started();
            drag_stopped = resp.drag_stopped();
            want_hide = resp.secondary_clicked();
        });

        if drag_started {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        if drag_stopped || drag_started {
            self.save_pos_at = Some(Instant::now() + Duration::from_millis(600));
        }
        if let Some(h) = height {
            if (h - self.last_h).abs() > 1.0 {
                self.last_h = h;
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(self.cfg.width, h)));
            }
        }
        if want_hide {
            self.hide(ctx);
        }
    }
}

// ------------------------------------------------------------------ main

fn main() {
    let (cfg, first_run) = load_config();
    let prompt = load_prompt();

    let mut rec = Rec {
        buf: Arc::new(Mutex::new(Vec::new())),
        on: Arc::new(AtomicBool::new(false)),
        sr: 16000,
        ok: false,
    };
    let mut startup_error = None;
    // Поток микрофона должен жить всё время работы программы
    let _stream = match open_mic(&cfg.mic_device, &mut rec) {
        Ok(s) => Some(s),
        Err(e) => {
            log(&format!("mic: {e:#}"));
            startup_error = Some(format!("Микрофон: {e:#}"));
            None
        }
    };

    let no_keys = cfg.groq_api_key.is_empty() && cfg.gemini_api_key.is_empty();
    if no_keys || first_run {
        let _ = std::process::Command::new("notepad").arg(config_path()).spawn();
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Voice Translator")
            .with_inner_size([cfg.width, 80.0])
            .with_position(cfg.position)
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_taskbar(false)
            .with_resizable(false),
        ..Default::default()
    };

    let result = eframe::run_native(
        "Voice Translator",
        options,
        Box::new(move |cc| {
            let (tx, rx) = channel();
            let n = Notifier { tx, ctx: cc.egui_ctx.clone() };
            let translator = Arc::new(Translator::new(cfg.clone(), prompt));
            spawn_hotkeys(cfg.clone(), rec, translator, n.clone());

            if let Some(e) = startup_error {
                n.send(Msg::Error(e));
            } else if no_keys {
                n.send(Msg::Error("Впиши API-ключ в config.json и перезапусти программу".into()));
            }

            let mut app = App {
                cfg,
                rx,
                visible: false,
                main: String::new(),
                sub: String::new(),
                color: FG,
                hide_at: None,
                last: None,
                last_h: 0.0,
                save_pos_at: None,
                next_top: Instant::now(),
            };
            let hint = format!(
                "Зажми {} и говори · {} — повтор · {} — выход",
                app.cfg.hotkey, app.cfg.repeat_hotkey, app.cfg.exit_hotkey
            );
            app.show(&cc.egui_ctx, "Voice Translator готов".into(), hint, FG, true);
            Ok(Box::new(app))
        }),
    );
    if let Err(e) = result {
        log(&format!("window: {e}"));
    }
}
