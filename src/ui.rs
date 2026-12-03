use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText, ViewportCommand, ViewportId};

use crate::audio::input_device_names;
use crate::config::{load_prompt, log, prompt_path, save_config, Config, LimitInfo, Shared, LIMIT_LLM, LIMIT_STT};
use crate::hotkeys::{parse_trigger, Combo};
use crate::translate::Translator;
use crate::{Msg, Notifier};

/// 22500 сек -> "6 ч 15 мин"
fn human_secs(s: f64) -> String {
    let s = s.round() as u64;
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h} ч {m} мин")
    } else if m > 0 {
        format!("{m} мин")
    } else {
        format!("{sec} с")
    }
}

fn limit_text(l: &Option<LimitInfo>) -> (String, Color32) {
    match l {
        None => ("нет данных — появятся после первого перевода".into(), FG_SUB),
        Some(l) => {
            let color = if l.limit > 0 && l.remaining * 10 < l.limit { FG_ERROR } else { FG_OK };
            let reset = l.reset_left();
            let tail = if reset > 0.0 { format!(" · полный сброс через {}", human_secs(reset)) } else { String::new() };
            (format!("осталось {} из {}{tail}", l.remaining, l.limit), color)
        }
    }
}

const FG_SUB: Color32 = Color32::from_rgb(139, 147, 161);
const FG_STATUS: Color32 = Color32::from_rgb(245, 196, 81);
const FG_ERROR: Color32 = Color32::from_rgb(255, 107, 107);
const FG_OK: Color32 = Color32::from_rgb(110, 200, 120);
const REC_RED: Color32 = Color32::from_rgb(239, 68, 68);

fn root_cmd(ctx: &egui::Context, cmd: ViewportCommand) {
    ctx.send_viewport_cmd_to(ViewportId::ROOT, cmd);
}

fn settings_id() -> ViewportId {
    ViewportId::from_hash_of("vt_settings")
}

pub struct App {
    shared: Arc<Shared>,
    rx: Receiver<Msg>,
    // оверлей
    visible: bool,
    recording: bool,
    main: String,
    sub: String,
    color: Option<Color32>, // None — цвет текста из настроек
    hide_at: Option<Instant>,
    last: Option<(String, String)>,
    last_size: (f32, f32),
    save_pos_at: Option<Instant>,
    next_top: Instant,
    // настройки
    settings_open: bool,
    draft: Config,
    show_keys: bool,
    note: (String, Color32),
    mics: Vec<String>,
    translator: Arc<Translator>,
    notifier: Notifier,
    _tray: Option<tray_icon::TrayIcon>,
}

impl App {
    pub fn new(
        shared: Arc<Shared>,
        rx: Receiver<Msg>,
        translator: Arc<Translator>,
        notifier: Notifier,
        tray: Option<tray_icon::TrayIcon>,
    ) -> Self {
        let draft = shared.cfg();
        Self {
            shared,
            rx,
            translator,
            notifier,
            visible: false,
            recording: false,
            main: String::new(),
            sub: String::new(),
            color: None,
            hide_at: None,
            last: None,
            last_size: (0.0, 0.0),
            save_pos_at: None,
            next_top: Instant::now(),
            settings_open: false,
            draft,
            show_keys: false,
            note: (String::new(), FG_SUB),
            mics: Vec::new(),
            _tray: tray,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, main: String, sub: String, color: Option<Color32>, autohide: bool) {
        let cfg = self.shared.cfg();
        self.main = main;
        self.sub = sub;
        self.color = color;
        self.recording = false;
        if !self.visible {
            self.visible = true;
            let [x, y] = cfg.position;
            root_cmd(ctx, ViewportCommand::OuterPosition(egui::pos2(x, y)));
            root_cmd(ctx, ViewportCommand::MousePassthrough(false));
            root_cmd(ctx, ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        }
        self.hide_at = (autohide && cfg.autohide_seconds > 0.0)
            .then(|| Instant::now() + Duration::from_secs_f32(cfg.autohide_seconds));
        ctx.request_repaint();
    }

    fn hide(&mut self, ctx: &egui::Context) {
        self.hide_at = None;
        self.recording = false;
        if self.visible {
            self.visible = false;
            // Уводим окно за экран и пропускаем клики сквозь него
            root_cmd(ctx, ViewportCommand::MousePassthrough(true));
            root_cmd(ctx, ViewportCommand::OuterPosition(egui::pos2(-20000.0, -20000.0)));
        }
    }

    fn open_settings(&mut self, ctx: &egui::Context) {
        if self.settings_open {
            ctx.send_viewport_cmd_to(settings_id(), ViewportCommand::Focus);
            return;
        }
        self.settings_open = true;
        self.draft = self.shared.cfg();
        self.note = (String::new(), FG_SUB);
        self.mics = input_device_names();
    }

    fn sub_for(&self, original: &str) -> String {
        if self.shared.cfg().show_original { original.to_string() } else { String::new() }
    }

    fn handle(&mut self, ctx: &egui::Context, m: Msg) {
        match m {
            Msg::Listening => {
                self.show(ctx, "Слушаю...".into(), String::new(), Some(FG_STATUS), false);
                self.recording = true;
            }
            Msg::Working => self.show(ctx, "Перевожу...".into(), String::new(), Some(FG_STATUS), false),
            Msg::Hide => self.hide(ctx),
            Msg::Error(e) => self.show(ctx, e, String::new(), Some(FG_ERROR), true),
            Msg::Result { tr, original, provider, secs } => {
                let sub = self.sub_for(&original);
                let sub = if sub.is_empty() { sub } else { format!("{sub}   ·  {provider} {secs:.1}s") };
                self.last = Some((tr.clone(), original));
                self.show(ctx, tr, sub, None, true);
            }
            Msg::Repeat => {
                if let Some((tr, original)) = self.last.clone() {
                    let sub = self.sub_for(&original);
                    self.show(ctx, tr, sub, None, true);
                }
            }
            Msg::OpenSettings => self.open_settings(ctx),
            Msg::Repaint => {}
            Msg::Exit => root_cmd(ctx, ViewportCommand::Close),
        }
    }

    fn draw_overlay(&mut self, ctx: &egui::Context, look: &Config) {
        let mut want_hide = false;
        let mut drag_started = false;
        let mut drag_stopped = false;
        let mut height = None;

        let visible = self.visible;
        let recording = self.recording;
        let main = &self.main;
        let sub = &self.sub;
        let [tr, tg, tb] = look.text_color;
        let color = self.color.unwrap_or(Color32::from_rgb(tr, tg, tb));

        egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
            if !visible {
                return;
            }
            let alpha = (look.opacity.clamp(0.2, 1.0) * 255.0) as u8;
            let [r, g, b] = look.bg_color;
            let [br, bg, bb] = look.border_color;
            let fs = look.font_size;
            let stroke = if look.border_width > 0.0 {
                egui::Stroke::new(look.border_width, Color32::from_rgba_unmultiplied(br, bg, bb, 200))
            } else {
                egui::Stroke::NONE
            };
            let shadow = if look.shadow {
                egui::epaint::Shadow {
                    offset: egui::vec2(0.0, 3.0),
                    blur: 12.0,
                    spread: 1.0,
                    color: Color32::from_black_alpha(170),
                }
            } else {
                egui::epaint::Shadow::NONE
            };
            let inner = egui::Frame::none()
                .fill(Color32::from_rgba_unmultiplied(r, g, b, alpha))
                .stroke(stroke)
                .shadow(shadow)
                .rounding(10.0)
                // запас прозрачного места вокруг, чтобы тень не обрезалась краем окна
                .outer_margin(egui::Margin::same(if look.shadow { 14.0 } else { 2.0 }))
                .inner_margin(egui::Margin::symmetric(16.0, 10.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if recording {
                        ui.horizontal(|ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(egui::vec2(fs * 0.8, fs * 1.2), egui::Sense::hover());
                            ui.painter().circle_filled(rect.center(), fs * 0.3, REC_RED);
                            ui.label(RichText::new(main.as_str()).size(fs).strong().color(color));
                        });
                    } else {
                        ui.label(RichText::new(main.as_str()).size(fs).strong().color(color));
                    }
                    if !sub.is_empty() {
                        ui.label(RichText::new(sub.as_str()).size((fs * 0.55).max(11.0)).color(FG_SUB));
                    }
                });
            let rect = inner.response.rect;
            // поля сверху и снизу одинаковые: max.y + min.y = полная высота с запасом под тень
            height = Some(rect.max.y + rect.min.y);
            let resp = ui.interact(rect, egui::Id::new("overlay_drag"), egui::Sense::click_and_drag());
            drag_started = resp.drag_started();
            drag_stopped = resp.drag_stopped();
            want_hide = resp.secondary_clicked();
        });

        if drag_started {
            root_cmd(ctx, ViewportCommand::StartDrag);
        }
        if drag_stopped || drag_started {
            self.save_pos_at = Some(Instant::now() + Duration::from_millis(600));
        }
        if let Some(h) = height {
            let size = (look.width, h);
            if (size.0 - self.last_size.0).abs() > 1.0 || (size.1 - self.last_size.1).abs() > 1.0 {
                self.last_size = size;
                root_cmd(ctx, ViewportCommand::InnerSize(egui::vec2(size.0, size.1)));
            }
        }
        if want_hide {
            self.hide(ctx);
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if let Ok(mut c) = self.shared.captured.lock() {
            if let Some(k) = c.take() {
                self.draft.hotkey = k;
            }
        }
        let capturing = self.shared.capturing.load(Ordering::SeqCst);

        let mut close = false;
        let mut save = false;
        let mut test = false;
        let mut start_capture = false;
        let mut open_prompt = false;

        let mut refresh = false;
        let limits = self.shared.limits();
        let limits_busy = self.shared.limits_busy.load(Ordering::SeqCst);

        let draft = &mut self.draft;
        let show_keys = &mut self.show_keys;
        let note = self.note.clone();
        let mics = &self.mics;

        ctx.show_viewport_immediate(
            settings_id(),
            egui::ViewportBuilder::default()
                .with_title("Voice Translator — настройки")
                .with_inner_size([520.0, 700.0])
                .with_min_inner_size([420.0, 400.0]),
            |ctx, _class| {
                egui::TopBottomPanel::bottom("settings_buttons").show(ctx, |ui| {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button(RichText::new("  Сохранить  ").strong()).clicked() {
                            save = true;
                        }
                        if ui.button("Показать пример").clicked() {
                            test = true;
                        }
                        if ui.button("Закрыть").clicked() {
                            close = true;
                        }
                    });
                    if !note.0.is_empty() {
                        ui.label(RichText::new(&note.0).color(note.1));
                    }
                    ui.add_space(8.0);
                });

                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        ui.heading("API-ключи");
                        ui.add_space(4.0);
                        egui::Grid::new("keys").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                            ui.label("Groq");
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.groq_api_key)
                                    .password(!*show_keys)
                                    .hint_text("gsk_...")
                                    .desired_width(320.0),
                            );
                            ui.end_row();
                            ui.label("Gemini (запасной)");
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.gemini_api_key)
                                    .password(!*show_keys)
                                    .hint_text("необязательно")
                                    .desired_width(320.0),
                            );
                            ui.end_row();
                        });
                        ui.horizontal(|ui| {
                            ui.checkbox(show_keys, "Показать");
                            ui.hyperlink_to("Получить ключ Groq", "https://console.groq.com/keys");
                            ui.hyperlink_to("ключ Gemini", "https://aistudio.google.com/apikey");
                        });

                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.heading("Лимиты Groq на сегодня");
                            let btn = if limits_busy { "Проверяю..." } else { "Обновить" };
                            if ui
                                .add_enabled(!limits_busy, egui::Button::new(btn))
                                .on_hover_text("Делает один маленький запрос к модели перевода")
                                .clicked()
                            {
                                refresh = true;
                            }
                        });
                        ui.add_space(4.0);
                        egui::Grid::new("limits").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                            for (title, slot) in [("Распознавание речи", LIMIT_STT), ("Перевод", LIMIT_LLM)] {
                                ui.label(title);
                                let (text, color) = limit_text(&limits[slot]);
                                let r = ui.label(RichText::new(text).color(color));
                                if let Some(l) = &limits[slot] {
                                    r.on_hover_text(format!("Модель: {}", l.model));
                                }
                                ui.end_row();
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.hyperlink_to("Статистика Groq", "https://console.groq.com");
                            ui.label(RichText::new("· остаток Gemini виден только в").color(FG_SUB));
                            ui.hyperlink_to("AI Studio", "https://aistudio.google.com");
                        });

                        ui.separator();
                        ui.heading("Управление");
                        ui.add_space(4.0);
                        egui::Grid::new("keys2").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                            ui.label("Говорить (зажать)");
                            let label = if capturing {
                                "Нажми клавишу или боковую кнопку мыши...".to_string()
                            } else {
                                draft.hotkey.clone()
                            };
                            if ui.button(label).on_hover_text("Нажми и затем нажми нужную клавишу").clicked() {
                                start_capture = true;
                            }
                            ui.end_row();
                            ui.label("Повторить перевод");
                            ui.add(egui::TextEdit::singleline(&mut draft.repeat_hotkey).desired_width(160.0));
                            ui.end_row();
                            ui.label("Выход");
                            ui.add(egui::TextEdit::singleline(&mut draft.exit_hotkey).desired_width(160.0));
                            ui.end_row();
                        });

                        ui.separator();
                        ui.heading("Перевод");
                        ui.add_space(4.0);
                        egui::Grid::new("tr").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                            ui.label("Язык речи");
                            let lang = match draft.source_language.as_str() {
                                "ru" => "Русский",
                                "uk" => "Українська",
                                "" => "Автоопределение",
                                other => other,
                            }
                            .to_string();
                            egui::ComboBox::new("lang", "").selected_text(lang).show_ui(ui, |ui| {
                                ui.selectable_value(&mut draft.source_language, "ru".to_string(), "Русский");
                                ui.selectable_value(&mut draft.source_language, "uk".to_string(), "Українська");
                                ui.selectable_value(&mut draft.source_language, String::new(), "Автоопределение");
                            });
                            ui.end_row();

                            ui.label("Микрофон");
                            let mic = draft.mic_device.clone().unwrap_or_else(|| "По умолчанию".into());
                            egui::ComboBox::new("mic", "").selected_text(mic).width(320.0).show_ui(ui, |ui| {
                                ui.selectable_value(&mut draft.mic_device, None, "По умолчанию");
                                for name in mics {
                                    ui.selectable_value(&mut draft.mic_device, Some(name.clone()), name.as_str());
                                }
                            });
                            ui.end_row();

                            ui.label("Модель Groq");
                            egui::ComboBox::new("model", "")
                                .selected_text(draft.groq_llm_model.clone())
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut draft.groq_llm_model,
                                        "openai/gpt-oss-120b".to_string(),
                                        "openai/gpt-oss-120b (точнее)",
                                    );
                                    ui.selectable_value(
                                        &mut draft.groq_llm_model,
                                        "openai/gpt-oss-20b".to_string(),
                                        "openai/gpt-oss-20b (быстрее)",
                                    );
                                });
                            ui.end_row();
                        });
                        ui.checkbox(&mut draft.copy_to_clipboard, "Копировать перевод в буфер обмена");
                        ui.checkbox(&mut draft.show_original, "Показывать распознанную фразу");
                        if ui.button("Стиль перевода (prompt.txt)...").clicked() {
                            open_prompt = true;
                        }

                        ui.separator();
                        ui.heading("Окно перевода");
                        ui.add_space(4.0);
                        egui::Grid::new("look").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                            ui.label("Цвет текста");
                            ui.color_edit_button_srgb(&mut draft.text_color);
                            ui.end_row();
                            ui.label("Цвет фона");
                            ui.color_edit_button_srgb(&mut draft.bg_color);
                            ui.end_row();
                            ui.label("Рамка");
                            ui.horizontal(|ui| {
                                ui.color_edit_button_srgb(&mut draft.border_color);
                                ui.add(egui::Slider::new(&mut draft.border_width, 0.0..=5.0).text("толщина"))
                                    .on_hover_text("0 — без рамки");
                            });
                            ui.end_row();
                            ui.label("Тень");
                            ui.checkbox(&mut draft.shadow, "");
                            ui.end_row();
                            ui.label("Непрозрачность");
                            ui.add(egui::Slider::new(&mut draft.opacity, 0.2..=1.0));
                            ui.end_row();
                            ui.label("Размер шрифта");
                            ui.add(egui::Slider::new(&mut draft.font_size, 12.0..=48.0));
                            ui.end_row();
                            ui.label("Ширина");
                            ui.add(egui::Slider::new(&mut draft.width, 300.0..=1600.0));
                            ui.end_row();
                            ui.label("Скрывать через, сек");
                            ui.add(egui::Slider::new(&mut draft.autohide_seconds, 0.0..=60.0))
                                .on_hover_text("0 — не скрывать");
                            ui.end_row();
                        });
                        ui.label(
                            RichText::new("Окно перевода можно перетащить мышкой. Правый клик — скрыть.")
                                .color(FG_SUB),
                        );
                    });
                });

                if ctx.input(|i| i.viewport().close_requested()) {
                    close = true;
                }
            },
        );

        if start_capture {
            self.shared.capturing.store(true, Ordering::SeqCst);
        }
        if refresh {
            self.refresh_limits();
        }
        // Обновляем обратный отсчёт до сброса лимитов, пока открыты настройки
        ctx.request_repaint_after(Duration::from_secs(1));
        if open_prompt {
            let _ = std::process::Command::new("notepad").arg(prompt_path()).spawn();
            self.note = ("После правки prompt.txt сохрани файл и нажми «Сохранить» здесь.".into(), FG_SUB);
        }
        if save {
            self.save_settings();
        }
        if test {
            self.show(
                ctx,
                "gg wp, ty".into(),
                "Хорошо сыграли, спасибо   ·  пример".into(),
                None,
                true,
            );
        }
        if close {
            self.settings_open = false;
            self.shared.capturing.store(false, Ordering::SeqCst);
        }
    }

    fn refresh_limits(&mut self) {
        if self.shared.cfg().groq_api_key.trim().is_empty() {
            self.note = ("Сначала впиши и сохрани ключ Groq.".into(), FG_ERROR);
            return;
        }
        self.shared.limits_busy.store(true, Ordering::SeqCst);
        let (tr, n, shared) = (self.translator.clone(), self.notifier.clone(), self.shared.clone());
        std::thread::spawn(move || {
            let res = tr.refresh_limits();
            shared.limits_busy.store(false, Ordering::SeqCst);
            match res {
                Ok(()) => n.send(Msg::Repaint),
                Err(e) => {
                    log(&format!("limits: {e:#}"));
                    n.send(Msg::Error(format!("Лимиты: {e:#}")));
                }
            }
        });
    }

    fn save_settings(&mut self) {
        let d = &self.draft;
        if parse_trigger(&d.hotkey).is_none() {
            self.note = (format!("Неизвестная клавиша «{}»", d.hotkey), FG_ERROR);
            return;
        }
        for (name, v) in [("Повторить", &d.repeat_hotkey), ("Выход", &d.exit_hotkey)] {
            if !v.trim().is_empty() && Combo::parse(v).is_none() {
                self.note = (format!("{name}: не понял сочетание «{v}» (пример: F9, Ctrl+Alt+Q)"), FG_ERROR);
                return;
            }
        }
        let current = self.shared.cfg();
        let mut d = d.clone();
        d.position = current.position; // позицию меняет перетаскивание, а не форма
        let mic_changed = d.mic_device != current.mic_device;
        self.shared.set_cfg(d.clone());
        save_config(&d);
        self.draft = d;
        if let Ok(mut p) = self.shared.prompt.write() {
            *p = load_prompt();
        }
        self.note = if mic_changed {
            ("Сохранено. Новый микрофон заработает после перезапуска программы.".into(), FG_STATUS)
        } else {
            ("Сохранено.".into(), FG_OK)
        };
    }
}

impl eframe::App for App {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(m) = self.rx.try_recv() {
            self.handle(ctx, m);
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
                        let mut c = self.shared.cfg();
                        c.position = [r.min.x, r.min.y];
                        self.shared.set_cfg(c.clone());
                        save_config(&c);
                    }
                }
            } else {
                ctx.request_repaint_after(t - now);
            }
        }

        // Игры иногда перекрывают окно — периодически возвращаемся наверх
        if self.visible && now >= self.next_top {
            self.next_top = now + Duration::from_secs(2);
            root_cmd(ctx, ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        }
        if self.visible {
            ctx.request_repaint_after(Duration::from_secs(2));
        }

        // Пока открыты настройки — оверлей сразу показывает новые цвета/размеры
        let look = if self.settings_open { self.draft.clone() } else { self.shared.cfg() };
        self.draw_overlay(ctx, &look);

        if self.settings_open {
            self.settings_window(ctx);
        }
    }
}

// ------------------------------------------------------------------ tray

fn tray_image() -> Option<tray_icon::Icon> {
    let s = 32u32;
    let mut v = Vec::with_capacity((s * s * 4) as usize);
    for y in 0..s {
        for x in 0..s {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let d = (dx * dx + dy * dy).sqrt();
            let px = if d < 5.5 {
                [255, 255, 255, 255]
            } else if d < 15.0 {
                [91, 140, 255, 255]
            } else {
                [0, 0, 0, 0]
            };
            v.extend_from_slice(&px);
        }
    }
    tray_icon::Icon::from_rgba(v, s, s).ok()
}

pub fn make_tray(n: Notifier) -> Option<tray_icon::TrayIcon> {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{TrayIconBuilder, TrayIconEvent};

    let menu = Menu::new();
    let settings = MenuItem::new("Настройки", true, None);
    let quit = MenuItem::new("Выход", true, None);
    if let Err(e) = menu.append_items(&[&settings, &PredefinedMenuItem::separator(), &quit]) {
        log(&format!("tray menu: {e}"));
        return None;
    }
    let (sid, qid) = (settings.id().clone(), quit.id().clone());
    let n1 = n.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        if e.id == sid {
            n1.send(Msg::OpenSettings);
        } else if e.id == qid {
            n1.send(Msg::Exit);
        }
    }));
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if matches!(e, TrayIconEvent::DoubleClick { .. }) {
            n.send(Msg::OpenSettings);
        }
    }));

    let mut builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Voice Translator");
    if let Some(icon) = tray_image() {
        builder = builder.with_icon(icon);
    }
    match builder.build() {
        Ok(t) => Some(t),
        Err(e) => {
            log(&format!("tray: {e}"));
            None
        }
    }
}
