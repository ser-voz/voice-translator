// Voice Translator — push-to-talk голосовой переводчик для игр.
// Зажал клавишу -> сказал -> отпустил -> перевод поверх игры + в буфере обмена.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod hotkeys;
mod translate;
mod ui;

use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;

use eframe::egui;

use config::{load_config, load_prompt, log, Shared};

pub enum Msg {
    Listening,
    Working,
    Result { tr: String, original: String, provider: &'static str, secs: f32 },
    Error(String),
    Hide,
    Repeat,
    OpenSettings,
    Repaint,
    Exit,
}

#[derive(Clone)]
pub struct Notifier {
    tx: Sender<Msg>,
    ctx: egui::Context,
}

impl Notifier {
    pub fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
        self.ctx.request_repaint();
    }
}

/// Порт-«замок»: если он занят нашей же программой — просим её открыть настройки и выходим.
const INSTANCE_PORT: u16 = 47863;

fn main() {
    let listener = match TcpListener::bind(("127.0.0.1", INSTANCE_PORT)) {
        Ok(l) => Some(l),
        Err(_) => {
            if TcpStream::connect(("127.0.0.1", INSTANCE_PORT)).is_ok() {
                return; // уже запущена — та копия откроет настройки
            }
            None
        }
    };

    let (cfg, _first_run) = load_config();
    let no_keys = cfg.groq_api_key.trim().is_empty() && cfg.gemini_api_key.trim().is_empty();
    let shared = Arc::new(Shared::new(cfg.clone(), load_prompt()));

    let mut rec = audio::Rec::new();
    let mut mic_error = None;
    // Поток микрофона должен жить всё время работы программы
    let _stream = match audio::open_mic(&cfg.mic_device, &mut rec) {
        Ok(s) => Some(s),
        Err(e) => {
            log(&format!("mic: {e:#}"));
            mic_error = Some(format!("Микрофон: {e:#}"));
            None
        }
    };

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
            ui::apply_style(&cc.egui_ctx);
            let (tx, rx) = channel();
            let n = Notifier { tx, ctx: cc.egui_ctx.clone() };

            let translator = Arc::new(translate::Translator::new(shared.clone()));
            hotkeys::spawn_hotkeys(shared.clone(), rec, translator.clone(), n.clone());

            if let Some(l) = listener {
                let n = n.clone();
                std::thread::spawn(move || {
                    for s in l.incoming() {
                        if s.is_ok() {
                            n.send(Msg::OpenSettings);
                        }
                    }
                });
            }

            let tray = ui::make_tray(n.clone());
            let mut app = ui::App::new(shared.clone(), rx, translator, n.clone(), tray);
            let hotkey = shared.cfg().hotkey;
            app.show(
                &cc.egui_ctx,
                "Voice Translator готов".into(),
                format!("Зажми {hotkey} и говори  ·  настройки — значок в трее"),
                None,
                true,
            );
            if let Some(e) = mic_error {
                n.send(Msg::Error(e));
            }
            if no_keys {
                n.send(Msg::OpenSettings);
            }
            Ok(Box::new(app))
        }),
    );
    if let Err(e) = result {
        log(&format!("window: {e}"));
    }
}
