use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use base64::Engine as _;
use serde_json::{json, Value};

use crate::config::{log, Config, LimitInfo, Shared, LIMIT_LLM, LIMIT_STT};

const WHISPER_JUNK: &[&str] = &[
    "продолжение следует", "субтитры", "dimatorzok", "спасибо за просмотр",
    "редактор субтитров", "корректор", "подписывайтесь на канал",
    "thanks for watching", "thank you for watching",
];

const GEMINI_AUDIO_SUFFIX: &str = "\n\nThe input is an AUDIO voice message. Respond with JSON: \
\"original\" = exact transcript in the spoken language, \"translation\" = the chat translation \
following the rules above. If there is no clear speech, return empty strings.";

fn clean(s: &str) -> String {
    let t = s.trim();
    let n = t.chars().count();
    for (a, b) in [('"', '"'), ('\'', '\''), ('«', '»'), ('“', '”')] {
        if n >= 2 && t.starts_with(a) && t.ends_with(b) {
            let inner: String = t.chars().skip(1).take(n - 2).collect();
            return inner.trim().to_string();
        }
    }
    t.to_string()
}

fn is_junk(s: &str) -> bool {
    let t = s.to_lowercase();
    !t.chars().any(|c| c.is_alphanumeric()) || WHISPER_JUNK.iter().any(|j| t.contains(j))
}

/// Длительность в формате Groq ("6h12m3.5s", "2m59.56s", "850ms") -> секунды.
pub fn parse_duration(s: &str) -> Option<f64> {
    let mut total = 0.0;
    let mut num = String::new();
    let mut chars = s.trim().chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let v: f64 = num.parse().ok()?;
        num.clear();
        let mult = match c {
            'h' => 3600.0,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                0.001
            }
            'm' => 60.0,
            's' => 1.0,
            _ => return None,
        };
        total += v * mult;
        any = true;
    }
    if !num.is_empty() {
        total += num.parse::<f64>().ok()?;
        any = true;
    }
    any.then_some(total)
}

fn header_u64(r: &reqwest::blocking::Response, name: &str) -> Option<u64> {
    r.headers().get(name)?.to_str().ok()?.trim().parse().ok()
}

fn check(r: reqwest::blocking::Response, name: &str) -> Result<Value> {
    let status = r.status();
    let text = r.text()?;
    if status.as_u16() == 429 {
        bail!("{name}: лимит запросов исчерпан (429)");
    }
    if status.as_u16() == 401 {
        bail!("{name}: неверный API-ключ");
    }
    if !status.is_success() {
        let short: String = text.chars().take(200).collect();
        bail!("{name}: HTTP {status} {short}");
    }
    serde_json::from_str(&text).with_context(|| format!("{name}: не удалось разобрать ответ"))
}

pub struct Translator {
    shared: Arc<Shared>,
    http: reqwest::blocking::Client,
}

impl Translator {
    pub fn new(shared: Arc<Shared>) -> Self {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(25))
            .build()
            .expect("http client");
        Self { shared, http }
    }

    /// (оригинал, перевод, провайдер)
    pub fn translate_audio(&self, wav: &[u8]) -> Result<(String, String, &'static str)> {
        let c = self.shared.cfg();
        let p = self.shared.prompt();
        let mut errors = Vec::new();
        for provider in &c.providers {
            let res = match provider.as_str() {
                "groq" if !c.groq_api_key.trim().is_empty() => {
                    self.groq(&c, &p, wav).map(|(o, t)| (o, t, "groq"))
                }
                "gemini" if !c.gemini_api_key.trim().is_empty() => {
                    self.gemini_audio(&c, &p, wav).map(|(o, t)| (o, t, "gemini"))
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
            bail!("Нет API-ключа: открой настройки в трее");
        }
        bail!(errors.join(" | "))
    }

    fn groq(&self, c: &Config, p: &str, wav: &[u8]) -> Result<(String, String)> {
        let original = self.groq_stt(c, wav)?;
        if is_junk(&original) {
            return Ok((String::new(), String::new()));
        }
        let tr = self.groq_llm(c, p, &original)?;
        Ok((original, tr))
    }

    fn groq_stt(&self, c: &Config, wav: &[u8]) -> Result<String> {
        use reqwest::blocking::multipart::{Form, Part};
        let part = Part::bytes(wav.to_vec()).file_name("speech.wav").mime_str("audio/wav")?;
        let mut form = Form::new()
            .text("model", c.groq_stt_model.clone())
            .text("response_format", "json")
            .text("temperature", "0")
            .part("file", part);
        if !c.source_language.is_empty() {
            form = form.text("language", c.source_language.clone());
        }
        let r = self
            .http
            .post("https://api.groq.com/openai/v1/audio/transcriptions")
            .bearer_auth(c.groq_api_key.trim())
            .multipart(form)
            .send()?;
        self.record_limits(LIMIT_STT, &c.groq_stt_model, &r);
        let v = check(r, "Groq Whisper")?;
        Ok(v["text"].as_str().unwrap_or("").trim().to_string())
    }

    /// Запоминаем остаток дневного лимита из заголовков ответа Groq.
    fn record_limits(&self, slot: usize, model: &str, r: &reqwest::blocking::Response) {
        let (Some(remaining), Some(limit)) = (
            header_u64(r, "x-ratelimit-remaining-requests"),
            header_u64(r, "x-ratelimit-limit-requests"),
        ) else {
            return;
        };
        let reset_secs = r
            .headers()
            .get("x-ratelimit-reset-requests")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_duration)
            .unwrap_or(0.0);
        if let Ok(mut l) = self.shared.limits.lock() {
            l[slot] = Some(LimitInfo { model: model.to_string(), remaining, limit, reset_secs, at: Instant::now() });
        }
    }

    /// Кнопка «Обновить» в настройках: один крошечный запрос к модели перевода, чтобы узнать остаток.
    pub fn refresh_limits(&self) -> Result<()> {
        let c = self.shared.cfg();
        if c.groq_api_key.trim().is_empty() {
            bail!("нет ключа Groq");
        }
        self.groq_llm_raw(&c, "Reply with: ok", "ok", 16)?;
        Ok(())
    }

    fn groq_llm(&self, c: &Config, p: &str, text: &str) -> Result<String> {
        self.groq_llm_raw(c, p, text, 1024)
    }

    fn groq_llm_raw(&self, c: &Config, p: &str, text: &str, max_tokens: u32) -> Result<String> {
        let mut body = json!({
            "model": c.groq_llm_model,
            "temperature": c.temperature,
            "max_tokens": max_tokens,
            "messages": [
                {"role": "system", "content": p},
                {"role": "user", "content": text},
            ],
        });
        // gpt-oss — «думающая» модель: минимум рассуждений = быстрее ответ
        if c.groq_llm_model.contains("gpt-oss") {
            body["reasoning_effort"] = json!("low");
        }
        let r = self
            .http
            .post("https://api.groq.com/openai/v1/chat/completions")
            .bearer_auth(c.groq_api_key.trim())
            .json(&body)
            .send()?;
        self.record_limits(LIMIT_LLM, &c.groq_llm_model, &r);
        let v = check(r, "Groq LLM")?;
        Ok(clean(v["choices"][0]["message"]["content"].as_str().unwrap_or("")))
    }

    fn gemini_audio(&self, c: &Config, p: &str, wav: &[u8]) -> Result<(String, String)> {
        let body = json!({
            "systemInstruction": {"parts": [{"text": format!("{p}{GEMINI_AUDIO_SUFFIX}")}]},
            "contents": [{"role": "user", "parts": [
                {"inline_data": {"mime_type": "audio/wav",
                                 "data": base64::engine::general_purpose::STANDARD.encode(wav)}},
                {"text": "Translate this voice message."}
            ]}],
            "generationConfig": {
                "temperature": c.temperature,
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
            c.gemini_model
        );
        let r = self
            .http
            .post(url)
            .header("x-goog-api-key", c.gemini_api_key.trim())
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
