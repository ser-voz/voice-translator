use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use rdev::{Button, EventType, Key};

use crate::audio::{wav_bytes, Rec};
use crate::config::{log, Shared};
use crate::translate::Translator;
use crate::{Msg, Notifier};

/// Клавиша или кнопка мыши для push-to-talk.
#[derive(Clone, Copy, PartialEq)]
pub enum Trigger {
    Key(Key),
    Button(Button),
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
pub struct Combo {
    ctrl: bool,
    alt: bool,
    shift: bool,
    key: Key,
}

impl Combo {
    pub fn parse(s: &str) -> Option<Combo> {
        let mut c = Combo { ctrl: false, alt: false, shift: false, key: Key::Unknown(0) };
        let mut key = None;
        for part in s.split('+').map(norm) {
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

fn norm(s: &str) -> String {
    s.trim().to_lowercase().replace([' ', '_', '-'], "")
}

fn letter(c: char) -> Option<Key> {
    Some(match c {
        'a' => Key::KeyA, 'b' => Key::KeyB, 'c' => Key::KeyC, 'd' => Key::KeyD,
        'e' => Key::KeyE, 'f' => Key::KeyF, 'g' => Key::KeyG, 'h' => Key::KeyH,
        'i' => Key::KeyI, 'j' => Key::KeyJ, 'k' => Key::KeyK, 'l' => Key::KeyL,
        'm' => Key::KeyM, 'n' => Key::KeyN, 'o' => Key::KeyO, 'p' => Key::KeyP,
        'q' => Key::KeyQ, 'r' => Key::KeyR, 's' => Key::KeyS, 't' => Key::KeyT,
        'u' => Key::KeyU, 'v' => Key::KeyV, 'w' => Key::KeyW, 'x' => Key::KeyX,
        'y' => Key::KeyY, 'z' => Key::KeyZ,
        _ => return None,
    })
}

fn digit(c: char) -> Option<Key> {
    Some(match c {
        '0' => Key::Num0, '1' => Key::Num1, '2' => Key::Num2, '3' => Key::Num3,
        '4' => Key::Num4, '5' => Key::Num5, '6' => Key::Num6, '7' => Key::Num7,
        '8' => Key::Num8, '9' => Key::Num9,
        _ => return None,
    })
}

/// Понимает и «человеческие» имена (f8, caps lock, x), и имена из режима «нажми клавишу» (KeyX, Num1).
fn parse_key(s: &str) -> Option<Key> {
    let s = norm(s);
    let chars: Vec<char> = s.chars().collect();
    if chars.len() == 1 {
        return letter(chars[0]).or_else(|| digit(chars[0])).or(match chars[0] {
            '`' | '~' => Some(Key::BackQuote),
            _ => None,
        });
    }
    if chars.len() == 4 && s.starts_with("key") {
        return letter(chars[3]);
    }
    if chars.len() == 4 && s.starts_with("num") {
        return digit(chars[3]);
    }
    Some(match s.as_str() {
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
        "ctrl" | "leftctrl" | "controlleft" => Key::ControlLeft,
        "rightctrl" | "controlright" => Key::ControlRight,
        "shift" | "leftshift" | "shiftleft" => Key::ShiftLeft,
        "rightshift" | "shiftright" => Key::ShiftRight,
        "tab" => Key::Tab,
        "backquote" | "tilde" => Key::BackQuote,
        _ => return None,
    })
}

pub fn parse_trigger(s: &str) -> Option<Trigger> {
    match norm(s).as_str() {
        "mouse3" | "mousemiddle" => Some(Trigger::Button(Button::Middle)),
        "mouse4" | "xbutton1" => Some(Trigger::Button(Button::Unknown(1))),
        "mouse5" | "xbutton2" => Some(Trigger::Button(Button::Unknown(2))),
        other => parse_key(other).map(Trigger::Key),
    }
}

/// Имя для config.json при назначении клавиши нажатием. None — нельзя назначить.
fn trigger_name(t: Trigger) -> Option<String> {
    let name = match t {
        Trigger::Key(k) => format!("{k:?}"),
        Trigger::Button(Button::Middle) => "Mouse3".into(),
        Trigger::Button(Button::Unknown(1)) => "Mouse4".into(),
        Trigger::Button(Button::Unknown(2)) => "Mouse5".into(),
        Trigger::Button(_) => return None, // левую/правую кнопку не даём
    };
    parse_trigger(&name).is_some().then_some(name)
}

pub fn spawn_hotkeys(shared: Arc<Shared>, rec: Rec, tr: Arc<Translator>, n: Notifier) {
    std::thread::spawn(move || {
        let n_err = n.clone();
        let mut mods = Mods::default();

        let res = rdev::listen(move |ev| {
            let (trig, down) = match ev.event_type {
                EventType::KeyPress(k) => (Trigger::Key(k), true),
                EventType::KeyRelease(k) => (Trigger::Key(k), false),
                EventType::ButtonPress(b) => (Trigger::Button(b), true),
                EventType::ButtonRelease(b) => (Trigger::Button(b), false),
                _ => return, // движения мыши и колесо — сразу мимо, чтобы не тормозить
            };
            if let Trigger::Key(k) = trig {
                mods.update(k, down);
            }

            // Режим «нажми клавишу» из окна настроек
            if shared.capturing.load(Ordering::SeqCst) {
                if down {
                    if let Some(name) = trigger_name(trig) {
                        if let Ok(mut c) = shared.captured.lock() {
                            *c = Some(name);
                        }
                        shared.capturing.store(false, Ordering::SeqCst);
                        n.send(Msg::Repaint);
                    }
                }
                return;
            }

            let cfg = shared.cfg();
            if Some(trig) == parse_trigger(&cfg.hotkey) {
                if down {
                    if !rec.ok {
                        n.send(Msg::Error("Микрофон не подключён".into()));
                    } else if !rec.on.load(Ordering::SeqCst) {
                        if let Ok(mut b) = rec.buf.lock() {
                            b.clear();
                        }
                        rec.on.store(true, Ordering::SeqCst);
                        n.send(Msg::Listening);
                    }
                } else if rec.on.swap(false, Ordering::SeqCst) {
                    let samples = rec.buf.lock().map(|mut b| std::mem::take(&mut *b)).unwrap_or_default();
                    let min_samples = (cfg.min_record_seconds * rec.sr as f32) as usize;
                    if samples.len() < min_samples {
                        n.send(Msg::Hide);
                        return;
                    }
                    n.send(Msg::Working);
                    let (tr, n2, sr) = (tr.clone(), n.clone(), rec.sr);
                    let (copy, log_tr) = (cfg.copy_to_clipboard, cfg.log_translations);
                    std::thread::spawn(move || work(samples, sr, &tr, &n2, copy, log_tr));
                }
                return;
            }

            if let (Trigger::Key(k), true) = (trig, down) {
                if Combo::parse(&cfg.repeat_hotkey).map_or(false, |c| c.matches(k, &mods)) {
                    n.send(Msg::Repeat);
                } else if Combo::parse(&cfg.exit_hotkey).map_or(false, |c| c.matches(k, &mods)) {
                    n.send(Msg::Exit);
                }
            }
        });
        if let Err(e) = res {
            n_err.send(Msg::Error(format!("Горячие клавиши не работают: {e:?}")));
        }
    });
}

fn work(samples: Vec<f32>, sr: u32, tr: &Translator, n: &Notifier, copy: bool, log_tr: bool) {
    let t0 = Instant::now();
    match wav_bytes(&samples, sr).and_then(|w| tr.translate_audio(&w)) {
        Ok((original, t, provider)) if !t.is_empty() => {
            if copy {
                if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(t.clone())) {
                    log(&format!("clipboard: {e}"));
                }
            }
            if log_tr {
                log(&format!("[{provider}] {original} -> {t}"));
            }
            n.send(Msg::Result { tr: t, original, provider, secs: t0.elapsed().as_secs_f32() });
        }
        Ok(_) => n.send(Msg::Error("Не расслышал, попробуй ещё раз".into())),
        Err(e) => n.send(Msg::Error(format!("{e:#}"))),
    }
}
