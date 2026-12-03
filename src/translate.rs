use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use base64::Engine as _;
use serde_json::{json, Value};

use crate::config::{log, Config, Shared};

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
        let v = check(r, "Groq Whisper")?;
        Ok(v["text"].as_str().unwrap_or("").trim().to_string())
    }

    fn groq_llm(&self, c: &Config, p: &str, text: &str) -> Result<String> {
        let mut body = json!({
            "model": c.groq_llm_model,
            "temperature": c.temperature,
            "max_tokens": 1024,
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
