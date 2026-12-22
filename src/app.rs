use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui;

use crate::{
    api,
    config::LocalConfig,
    models::{AuthPayload, PublicUser},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthTab {
    Login,
    Register,
}

enum Session {
    SignedOut,
    Guest { nickname: String },
    Account { user: PublicUser, token: String },
}

enum AsyncEvent {
    AuthDone(Result<AuthPayload, String>),
    ResumeDone(Result<PublicUser, String>),
}

pub struct OneTableApp {
    config: LocalConfig,
    session: Session,

    // Login / Register form state
    tab: AuthTab,
    server_url: String,
    username: String,
    password: String,
    display_name: String,
    guest_name: String,

    busy: bool,
    status_error: Option<String>,
    status_info: Option<String>,

    tx: Sender<AsyncEvent>,
    rx: Receiver<AsyncEvent>,
}

impl OneTableApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_chinese_font(&cc.egui_ctx);
        apply_clean_style(&cc.egui_ctx);

        let config = LocalConfig::load();
        let (tx, rx) = mpsc::channel();

        let mut app = Self {
            server_url: config.server_url.clone(),
            username: config.last_username.clone(),
            config,
            session: Session::SignedOut,
            tab: AuthTab::Login,
            password: String::new(),
            display_name: String::new(),
            guest_name: "游客".to_string(),
            busy: false,
            status_error: None,
            status_info: None,
            tx,
            rx,
        };

        // Try resuming saved login session silently on startup.
        if let Some(token) = app.config.token.clone() {
            app.busy = true;
            app.status_info = Some("正在恢复上次登录状态…".to_string());
            let base = app.server_url.clone();
            let tx = app.tx.clone();
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                let res = api::fetch_me(&base, &token);
                let _ = tx.send(AsyncEvent::ResumeDone(res));
                ctx.request_repaint();
            });
        }

        app
    }

    fn poll_events(&mut self) {
        while let Ok(evt) = self.rx.try_recv() {
            self.busy = false;
            match evt {
                AsyncEvent::AuthDone(Ok(payload)) => {
                    self.status_error = None;
                    self.status_info = None;
                    self.password.clear();
                    self.config.server_url = self.server_url.trim().to_string();
                    self.config.last_username = payload.user.username.clone();
                    self.config.token = Some(payload.token.clone());
                    self.config.save();
                    self.session = Session::Account {
                        user: payload.user,
                        token: payload.token,
                    };
                }
                AsyncEvent::AuthDone(Err(err)) => {
                    self.status_info = None;
                    self.status_error = Some(err);
                }
                AsyncEvent::ResumeDone(Ok(user)) => {
                    self.status_error = None;
                    self.status_info = None;
                    if let Some(token) = self.config.token.clone() {
                        self.session = Session::Account { user, token };
                    }
                }
                AsyncEvent::ResumeDone(Err(_)) => {
                    // Saved token expired or server unreachable; clear token cleanly.
                    self.status_info = None;
                    self.config.token = None;
                    self.config.save();
                }
            }
        }
    }

    fn submit_auth(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let base = self.server_url.trim().to_string();
        let username = self.username.trim().to_string();
        let password = self.password.clone();
        let display_name = self.display_name.trim().to_string();

        if base.is_empty() {
            self.status_error = Some("请填写信令服务器地址".to_string());
            return;
        }
        if username.is_empty() || password.is_empty() {
            self.status_error = Some("请输入用户名和密码".to_string());
            return;
        }

        self.busy = true;
        self.status_error = None;
        self.status_info = Some(match self.tab {
            AuthTab::Login => "正在登录…".to_string(),
            AuthTab::Register => "正在注册…".to_string(),
        });

        let tab = self.tab;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = match tab {
                AuthTab::Login => api::login(&base, &username, &password),
                AuthTab::Register => api::register(&base, &username, &password, &display_name),
            };
            let _ = tx.send(AsyncEvent::AuthDone(res));
            ctx.request_repaint();
        });
    }

    fn do_logout(&mut self) {
        if let Session::Account { token, .. } = &self.session {
            let base = self.server_url.trim().to_string();
            let token = token.clone();
            std::thread::spawn(move || {
                let _ = api::logout(&base, &token);
            });
        }
        self.config.token = None;
        self.config.save();
        self.session = Session::SignedOut;
        self.status_error = None;
        self.status_info = None;
    }

    fn render_signed_out(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(28.0);
            ui.label(
                egui::RichText::new("oneTable")
                    .size(28.0)
                    .strong()
                    .color(egui::Color32::from_rgb(24, 24, 27)),
            );
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("轻量 P2P 联机工具 · 游客直连 / 登录模式")
                    .size(13.0)
                    .color(egui::Color32::from_rgb(113, 113, 122)),
            );
            ui.add_space(22.0);
        });

        egui::Frame::NONE
            .fill(egui::Color32::WHITE)
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(228, 228, 231)))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::same(20))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                // Tabs
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(self.tab == AuthTab::Login, "登录")
                        .clicked()
                    {
                        self.tab = AuthTab::Login;
                        self.status_error = None;
                    }
                    if ui
                        .selectable_label(self.tab == AuthTab::Register, "注册")
                        .clicked()
                    {
                        self.tab = AuthTab::Register;
                        self.status_error = None;
                    }
                });
                ui.separator();
                ui.add_space(8.0);

                ui.label(egui::RichText::new("信令服务器").size(12.0).color(egui::Color32::GRAY));
                ui.add(
                    egui::TextEdit::singleline(&mut self.server_url)
                        .desired_width(f32::INFINITY)
                        .hint_text("http://121.36.250.174:8090"),
                );
                ui.add_space(8.0);

                ui.label(egui::RichText::new("用户名").size(12.0).color(egui::Color32::GRAY));
                ui.add(
                    egui::TextEdit::singleline(&mut self.username)
                        .desired_width(f32::INFINITY)
                        .hint_text("3～32 位字母/数字/_/-"),
                );
                ui.add_space(8.0);

                ui.label(egui::RichText::new("密码").size(12.0).color(egui::Color32::GRAY));
                let pw_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.password)
                        .password(true)
                        .desired_width(f32::INFINITY)
                        .hint_text("至少 6 位"),
                );
                if pw_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.submit_auth(ctx);
                }

                if self.tab == AuthTab::Register {
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new("昵称（可选）").size(12.0).color(egui::Color32::GRAY));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.display_name)
                            .desired_width(f32::INFINITY)
                            .hint_text("用于房间内显示"),
                    );
                }

                ui.add_space(14.0);

                if let Some(err) = &self.status_error {
                    ui.colored_label(egui::Color32::from_rgb(220, 38, 38), err);
                    ui.add_space(6.0);
                }
                if let Some(info) = &self.status_info {
                    ui.colored_label(egui::Color32::from_rgb(113, 113, 122), info);
                    ui.add_space(6.0);
                }

                let btn_label = match self.tab {
                    AuthTab::Login => {
                        if self.busy { "登录中…" } else { "登录" }
                    }
                    AuthTab::Register => {
                        if self.busy { "注册中…" } else { "注册并登录" }
                    }
                };
                let btn = egui::Button::new(
                    egui::RichText::new(btn_label)
                        .color(egui::Color32::WHITE)
                        .strong(),
                )
                .fill(egui::Color32::from_rgb(24, 24, 27))
                .min_size(egui::vec2(ui.available_width(), 36.0));
                if ui.add_enabled(!self.busy, btn).clicked() {
                    self.submit_auth(ctx);
                }
            });

        ui.add_space(14.0);

        // Guest mode card (no server needed)
        egui::Frame::NONE
            .fill(egui::Color32::WHITE)
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(228, 228, 231)))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("游客模式").strong());
                    ui.label(
                        egui::RichText::new("不走服务器")
                            .size(11.5)
                            .color(egui::Color32::from_rgb(15, 118, 110)),
                    );
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.guest_name)
                            .desired_width(ui.available_width() - 96.0)
                            .hint_text("输入昵称"),
                    );
                    if ui
                        .add_sized([88.0, 28.0], egui::Button::new("进入游客"))
                        .clicked()
                    {
                        let nick = self.guest_name.trim();
                        let name = if nick.is_empty() { "游客" } else { nick };
                        self.session = Session::Guest {
                            nickname: name.to_string(),
                        };
                        self.status_error = None;
                        self.status_info = None;
                    }
                });
            });
    }

    fn render_signed_in(&mut self, ui: &mut egui::Ui) {
        let (title, subtitle, badge) = match &self.session {
            Session::Account { user, .. } => (
                user.display_name.clone(),
                format!("@{} · {}", user.username, self.server_url),
                "登录模式",
            ),
            Session::Guest { nickname } => (
                nickname.clone(),
                "本地游客会话（不连接服务器）".to_string(),
                "游客模式",
            ),
            Session::SignedOut => return,
        };

        egui::Frame::NONE
            .fill(egui::Color32::WHITE)
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(228, 228, 231)))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::same(18))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(&title).size(18.0).strong());
                            ui.label(
                                egui::RichText::new(badge)
                                    .size(11.5)
                                    .color(egui::Color32::from_rgb(15, 118, 110)),
                            );
                        });
                        ui.label(
                            egui::RichText::new(subtitle)
                                .size(12.0)
                                .color(egui::Color32::from_rgb(113, 113, 122)),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("退出").clicked() {
                            self.do_logout();
                        }
                    });
                });
            });

        ui.add_space(16.0);

        egui::Frame::NONE
            .fill(egui::Color32::WHITE)
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(228, 228, 231)))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::same(24))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.label(egui::RichText::new("基础登录已完成").strong().size(15.0));
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("下一步将接入：好友列表、实时在线状态、房间创建与游客直连。")
                            .size(12.5)
                            .color(egui::Color32::from_rgb(113, 113, 122)),
                    );
                });
            });
    }
}

impl eframe::App for OneTableApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events();

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(245, 245, 244))
                    .inner_margin(egui::Margin::same(24)),
            )
            .show(ctx, |ui| {
                let max_w = 440.0;
                let side = ((ui.available_width() - max_w) * 0.5).max(0.0);
                ui.horizontal(|ui| {
                    ui.add_space(side);
                    ui.vertical(|ui| {
                        ui.set_max_width(max_w.min(ui.available_width()));
                        match &self.session {
                            Session::SignedOut => self.render_signed_out(ctx, ui),
                            _ => self.render_signed_in(ui),
                        }
                    });
                });
            });
    }
}

fn apply_clean_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::light();
    visuals.window_corner_radius = egui::CornerRadius::same(8);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(6);
    visuals.selection.bg_fill = egui::Color32::from_rgb(24, 24, 27);
    ctx.set_visuals(visuals);
}

fn install_chinese_font(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyhl.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "cjk".to_string(),
                egui::FontData::from_owned(bytes).into(),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_string());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_string());
            ctx.set_fonts(fonts);
            return;
        }
    }
}
