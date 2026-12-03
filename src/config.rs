use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, RwLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};

pub const DEFAULT_PROMPT: &str = include_str!("../prompt.txt");

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct Config {
    pub groq_api_key: String,
    pub gemini_api_key: String,
    pub providers: Vec<String>,
    pub hotkey: String,
    pub repeat_hotkey: String,
    pub exit_hotkey: String,
    pub source_language: String,
    pub groq_stt_model: String,
    pub groq_llm_model: String,
    pub gemini_model: String,
    pub temperature: f32,
    pub copy_to_clipboard: bool,
    pub show_original: bool,
    pub autohide_seconds: f32,
    pub position: [f32; 2],
    pub width: f32,
    pub font_size: f32,
    pub opacity: f32,
    pub text_color: [u8; 3],
    pub bg_color: [u8; 3],
    pub border_color: [u8; 3],
    pub border_width: f32,
    pub shadow: bool,
    pub mic_device: Option<String>,
    pub min_record_seconds: f32,
    pub log_translations: bool,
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
            text_color: [255, 255, 255],
            bg_color: [20, 22, 26],
            border_color: [91, 140, 255],
            border_width: 1.5,
            shadow: true,
            mic_device: None,
            min_record_seconds: 0.4,
            log_translations: false,
        }
    }
}

/// Остаток дневного лимита Groq по одной модели (из заголовков ответа API).
#[derive(Clone)]
pub struct LimitInfo {
    pub model: String,
    pub remaining: u64,
    pub limit: u64,
    pub reset_secs: f64,
    pub at: Instant,
}

impl LimitInfo {
    /// Сколько секунд осталось до сброса на текущий момент.
    pub fn reset_left(&self) -> f64 {
        (self.reset_secs - self.at.elapsed().as_secs_f64()).max(0.0)
    }
}

pub const LIMIT_STT: usize = 0;
pub const LIMIT_LLM: usize = 1;

/// Общее состояние для всех потоков: настройки, промпт, режим «назначить клавишу», лимиты.
pub struct Shared {
    pub cfg: RwLock<Config>,
    pub prompt: RwLock<String>,
    pub capturing: AtomicBool,
    pub captured: Mutex<Option<String>>,
    pub limits: Mutex<[Option<LimitInfo>; 2]>,
    pub limits_busy: AtomicBool,
}

impl Shared {
    pub fn new(cfg: Config, prompt: String) -> Self {
        Self {
            cfg: RwLock::new(cfg),
            prompt: RwLock::new(prompt),
            capturing: AtomicBool::new(false),
            captured: Mutex::new(None),
            limits: Mutex::new([None, None]),
            limits_busy: AtomicBool::new(false),
        }
    }

    pub fn limits(&self) -> [Option<LimitInfo>; 2] {
        self.limits.lock().map(|l| l.clone()).unwrap_or_default()
    }

    pub fn cfg(&self) -> Config {
        self.cfg.read().map(|c| c.clone()).unwrap_or_default()
    }

    pub fn prompt(&self) -> String {
        self.prompt.read().map(|p| p.clone()).unwrap_or_default()
    }

    pub fn set_cfg(&self, c: Config) {
        if let Ok(mut g) = self.cfg.write() {
            *g = c;
        }
    }
}

pub fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.json")
}

pub fn prompt_path() -> PathBuf {
    app_dir().join("prompt.txt")
}

/// (настройки, первый запуск)
pub fn load_config() -> (Config, bool) {
    match std::fs::read_to_string(config_path()) {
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

pub fn save_config(c: &Config) {
    if let Ok(s) = serde_json::to_string_pretty(c) {
        if let Err(e) = std::fs::write(config_path(), s) {
            log(&format!("save config: {e}"));
        }
    }
}

pub fn load_prompt() -> String {
    let path = prompt_path();
    match std::fs::read_to_string(&path) {
        Ok(s) if !s.trim().is_empty() => s,
        _ => {
            let _ = std::fs::write(&path, DEFAULT_PROMPT);
            DEFAULT_PROMPT.to_string()
        }
    }
}

const LOG_MAX_BYTES: u64 = 1024 * 1024;

pub fn log(msg: &str) {
    eprintln!("{msg}");
    let path = app_dir().join("translator.log");
    // Лог больше 1 МБ — оставляем только свежую половину
    if std::fs::metadata(&path).map(|m| m.len() > LOG_MAX_BYTES).unwrap_or(false) {
        if let Ok(old) = std::fs::read(&path) {
            let half = &old[old.len() / 2..];
            let start = half.iter().position(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
            let _ = std::fs::write(&path, &half[start..]);
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{msg}");
    }
}
