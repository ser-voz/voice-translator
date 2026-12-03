use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText, ViewportCommand, ViewportId};

use crate::audio::input_device_names;
use crate::config::{app_dir, load_prompt, log, prompt_path, save_config, Config, LimitInfo, Shared, LIMIT_LLM, LIMIT_STT};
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

/// Полоска остатка лимита + время до сброса.
fn limit_widget(ui: &mut egui::Ui, l: &Option<LimitInfo>) {
    match l {
        None => {
            ui.label(RichText::new("нет данных — появятся после первого перевода").color(MUTED));
        }
        Some(l) => {
            let frac = if l.limit > 0 { l.remaining as f32 / l.limit as f32 } else { 0.0 };
            let color = if frac < 0.1 { L_ERR } else if frac < 0.3 { L_WARN } else { Color32::from_rgb(120, 160, 250) };
            ui.vertical(|ui| {
                ui.add(
                    egui::ProgressBar::new(frac)
                        .desired_width(260.0)
                        .fill(color)
                        .text(format!("{} из {}", l.remaining, l.limit)),
                )
                .on_hover_text(format!("Модель: {}", l.model));
                let reset = l.reset_left();
                if reset > 0.0 {
                    ui.label(
                        RichText::new(format!("полностью восстановится через {}", human_secs(reset)))
                            .size(12.0)
                            .color(MUTED),
                    );
                }
            });
        }
    }
}

/// Блок настроек в виде карточки с заголовком.
fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(8.0);
    egui::Frame::none()
        .fill(BG_CARD)
        .stroke(egui::Stroke::new(1.0, BORDER_CARD))
        .rounding(10.0)
        .inner_margin(egui::Margin::same(14.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(15.5).strong().color(TITLE));
            ui.add_space(8.0);
            add(ui);
        });
}

/// Тёмная тема с акцентным цветом и скруглениями — только стили egui, без лишнего веса.
pub fn apply_style(ctx: &egui::Context) {
    let mut v = egui::Visuals::light();
    v.panel_fill = BG_PANEL;
    v.window_fill = BG_PANEL;
    v.extreme_bg_color = BG_FIELD;
    v.faint_bg_color = Color32::from_rgb(247, 248, 250);
    v.hyperlink_color = Color32::from_rgb(40, 100, 220);
    v.selection.bg_fill = Color32::from_rgb(196, 214, 255);
    v.selection.stroke = egui::Stroke::new(1.0, TITLE);
    v.window_rounding = egui::Rounding::same(10.0);
    v.menu_rounding = egui::Rounding::same(8.0);

    v.widgets.inactive.bg_fill = Color32::from_rgb(233, 236, 241);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(233, 236, 241);
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, BORDER_CARD);
    v.widgets.hovered.bg_fill = Color32::from_rgb(222, 229, 242);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(222, 229, 242);
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    v.widgets.active.bg_fill = ACCENT;
    v.widgets.active.weak_bg_fill = ACCENT;
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.rounding = egui::Rounding::same(6.0);
    }
    ctx.set_visuals(v);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 5.0);
    style.spacing.interact_size.y = 26.0;
    style.spacing.slider_width = 200.0;
    use egui::{FontId, TextStyle};
    style.text_styles.insert(TextStyle::Body, FontId::proportional(14.5));
    style.text_styles.insert(TextStyle::Button, FontId::proportional(14.5));
    style.text_styles.insert(TextStyle::Heading, FontId::proportional(18.0));
    style.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
    ctx.set_style(style);
}

const FG_SUB: Color32 = Color32::from_rgb(139, 147, 161);
const FG_STATUS: Color32 = Color32::from_rgb(245, 196, 81);
const FG_ERROR: Color32 = Color32::from_rgb(255, 107, 107);
const REC_RED: Color32 = Color32::from_rgb(239, 68, 68);
const ACCENT: Color32 = Color32::from_rgb(66, 118, 240);
// светлая тема окна настроек
const MUTED: Color32 = Color32::from_rgb(105, 112, 125);
const TITLE: Color32 = Color32::from_rgb(28, 33, 43);
const L_OK: Color32 = Color32::from_rgb(34, 140, 70);
const L_WARN: Color32 = Color32::from_rgb(200, 125, 0);
const L_ERR: Color32 = Color32::from_rgb(210, 45, 45);
const BG_PANEL: Color32 = Color32::from_rgb(242, 244, 247);
const BG_HEADER: Color32 = Color32::WHITE;
const BG_CARD: Color32 = Color32::WHITE;
const BG_FIELD: Color32 = Color32::WHITE;
const BORDER_CARD: Color32 = Color32::from_rgb(221, 225, 232);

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
        self.note = (String::new(), MUTED);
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
        let mut open_folder = false;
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
                .with_inner_size([560.0, 760.0])
                .with_min_inner_size([460.0, 420.0]),
            |ctx, _class| {
                egui::TopBottomPanel::top("settings_header")
                    .frame(egui::Frame::none().fill(BG_HEADER).inner_margin(egui::Margin::symmetric(18.0, 14.0)))
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), egui::Sense::hover());
                            ui.painter().circle_filled(rect.center(), 12.0, ACCENT);
                            ui.painter().circle_filled(rect.center(), 4.5, Color32::WHITE);
                            ui.add_space(4.0);
                            ui.vertical(|ui| {
                                ui.label(RichText::new("Voice Translator").size(19.0).strong().color(TITLE));
                                ui.label(RichText::new("Голос → английский текст").size(12.5).color(MUTED));
                            });
                        });
                    });

                egui::TopBottomPanel::bottom("settings_buttons")
                    .frame(egui::Frame::none().fill(BG_HEADER).inner_margin(egui::Margin::symmetric(18.0, 12.0)))
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            let save_btn = egui::Button::new(RichText::new("Сохранить").strong().color(Color32::WHITE))
                                .fill(ACCENT)
                                .min_size(egui::vec2(120.0, 32.0));
                            if ui.add(save_btn).clicked() {
                                save = true;
                            }
                            if ui.add(egui::Button::new("Показать пример").min_size(egui::vec2(0.0, 32.0))).clicked() {
                                test = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.add(egui::Button::new("Закрыть").min_size(egui::vec2(0.0, 32.0))).clicked() {
                                    close = true;
                                }
                            });
                        });
                        if !note.0.is_empty() {
                            ui.add_space(4.0);
                            ui.label(RichText::new(&note.0).color(note.1));
                        }
                    });

                egui::CentralPanel::default()
                    .frame(egui::Frame::none().fill(BG_PANEL).inner_margin(egui::Margin::symmetric(14.0, 6.0)))
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                            section(ui, "API-ключи", |ui| {
                                egui::Grid::new("keys").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
                                    ui.label("Groq");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut draft.groq_api_key)
                                            .password(!*show_keys)
                                            .hint_text("gsk_...")
                                            .desired_width(f32::INFINITY),
                                    );
                                    ui.end_row();
                                    ui.label("Gemini");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut draft.gemini_api_key)
                                            .password(!*show_keys)
                                            .hint_text("запасной, необязательно")
                                            .desired_width(f32::INFINITY),
                                    );
                                    ui.end_row();
                                });
                                ui.horizontal(|ui| {
                                    ui.checkbox(show_keys, "Показать");
                                    ui.add_space(8.0);
                                    ui.hyperlink_to("Получить ключ Groq", "https://console.groq.com/keys");
                                    ui.label(RichText::new("·").color(MUTED));
                                    ui.hyperlink_to("ключ Gemini", "https://aistudio.google.com/apikey");
                                });
                            });

                            section(ui, "Лимиты Groq на сегодня", |ui| {
                                egui::Grid::new("limits").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                                    for (title, slot) in [("Распознавание", LIMIT_STT), ("Перевод", LIMIT_LLM)] {
                                        ui.label(title);
                                        limit_widget(ui, &limits[slot]);
                                        ui.end_row();
                                    }
                                });
                                ui.horizontal(|ui| {
                                    let btn = if limits_busy { "Проверяю..." } else { "Обновить" };
                                    if ui
                                        .add_enabled(!limits_busy, egui::Button::new(btn))
                                        .on_hover_text("Делает один маленький запрос к модели перевода")
                                        .clicked()
                                    {
                                        refresh = true;
                                    }
                                    ui.hyperlink_to("Статистика Groq", "https://console.groq.com");
                                    ui.label(RichText::new("· Gemini —").color(MUTED));
                                    ui.hyperlink_to("AI Studio", "https://aistudio.google.com");
                                });
                            });

                            section(ui, "Управление", |ui| {
                                egui::Grid::new("keys2").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
                                    ui.label("Говорить (зажать)");
                                    let (label, fill, fg) = if capturing {
                                        ("Нажми клавишу или кнопку мыши...".to_string(), ACCENT, Color32::WHITE)
                                    } else {
                                        (draft.hotkey.clone(), BG_FIELD, TITLE)
                                    };
                                    let btn = egui::Button::new(RichText::new(label).strong().color(fg))
                                        .fill(fill)
                                        .min_size(egui::vec2(140.0, 28.0));
                                    if ui.add(btn).on_hover_text("Нажми, затем нажми нужную клавишу").clicked() {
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
                            });

                            section(ui, "Перевод", |ui| {
                                egui::Grid::new("tr").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
                                    ui.label("Язык речи");
                                    let lang = match draft.source_language.as_str() {
                                        "ru" => "Русский",
                                        "uk" => "Українська",
                                        "" => "Автоопределение",
                                        other => other,
                                    }
                                    .to_string();
                                    egui::ComboBox::new("lang", "").selected_text(lang).width(220.0).show_ui(ui, |ui| {
                                        ui.selectable_value(&mut draft.source_language, "ru".to_string(), "Русский");
                                        ui.selectable_value(&mut draft.source_language, "uk".to_string(), "Українська");
                                        ui.selectable_value(&mut draft.source_language, String::new(), "Автоопределение");
                                    });
                                    ui.end_row();

                                    ui.label("Микрофон");
                                    let mic = draft.mic_device.clone().unwrap_or_else(|| "По умолчанию".into());
                                    egui::ComboBox::new("mic", "").selected_text(mic).width(300.0).show_ui(ui, |ui| {
                                        ui.selectable_value(&mut draft.mic_device, None, "По умолчанию");
                                        for name in mics {
                                            ui.selectable_value(&mut draft.mic_device, Some(name.clone()), name.as_str());
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("Модель");
                                    egui::ComboBox::new("model", "")
                                        .selected_text(draft.groq_llm_model.clone())
                                        .width(220.0)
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
                                ui.add_space(4.0);
                                ui.checkbox(&mut draft.copy_to_clipboard, "Копировать перевод в буфер обмена");
                                ui.checkbox(&mut draft.show_original, "Показывать распознанную фразу");
                                ui.checkbox(&mut draft.log_translations, "Записывать переводы в лог (translator.log)")
                                    .on_hover_text("Ошибки пишутся всегда. Лог сам обрезается после 1 МБ.");
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    if ui.button("Стиль перевода (prompt.txt)").clicked() {
                                        open_prompt = true;
                                    }
                                    if ui.button("Открыть папку программы").clicked() {
                                        open_folder = true;
                                    }
                                });
                            });

                            section(ui, "Окно перевода", |ui| {
                                egui::Grid::new("look").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
                                    ui.label("Цвета");
                                    ui.horizontal(|ui| {
                                        ui.color_edit_button_srgb(&mut draft.text_color);
                                        ui.label(RichText::new("текст").color(MUTED));
                                        ui.add_space(8.0);
                                        ui.color_edit_button_srgb(&mut draft.bg_color);
                                        ui.label(RichText::new("фон").color(MUTED));
                                        ui.add_space(8.0);
                                        ui.color_edit_button_srgb(&mut draft.border_color);
                                        ui.label(RichText::new("рамка").color(MUTED));
                                    });
                                    ui.end_row();
                                    ui.label("Рамка");
                                    ui.add(egui::Slider::new(&mut draft.border_width, 0.0..=5.0).suffix(" px"))
                                        .on_hover_text("0 — без рамки");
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
                                    ui.add(egui::Slider::new(&mut draft.width, 300.0..=1600.0).suffix(" px"));
                                    ui.end_row();
                                    ui.label("Скрывать через");
                                    ui.add(egui::Slider::new(&mut draft.autohide_seconds, 0.0..=60.0).suffix(" с"))
                                        .on_hover_text("0 — не скрывать");
                                    ui.end_row();
                                });
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new("Окно можно перетащить мышкой. Правый клик — скрыть.")
                                        .size(12.5)
                                        .color(MUTED),
                                );
                            });
                            ui.add_space(8.0);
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
            self.note = ("После правки prompt.txt сохрани файл и нажми «Сохранить» здесь.".into(), MUTED);
        }
        if open_folder {
            let _ = std::process::Command::new("explorer").arg(app_dir()).spawn();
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
            self.note = ("Сначала впиши и сохрани ключ Groq.".into(), L_ERR);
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
            self.note = (format!("Неизвестная клавиша «{}»", d.hotkey), L_ERR);
            return;
        }
        for (name, v) in [("Повторить", &d.repeat_hotkey), ("Выход", &d.exit_hotkey)] {
            if !v.trim().is_empty() && Combo::parse(v).is_none() {
                self.note = (format!("{name}: не понял сочетание «{v}» (пример: F9, Ctrl+Alt+Q)"), L_ERR);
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
            ("Сохранено. Новый микрофон заработает после перезапуска программы.".into(), L_WARN)
        } else {
            ("Сохранено.".into(), L_OK)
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
