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

    tab: AuthTab,
    server_url: String,
    username: String,
    password: String,
    display_name: String,
    guest_name: String,

    busy: bool,
    settings_open: bool,
    guest_dialog_open: bool,
    guest_error: Option<String>,
    status_text: String,
    status_is_error: bool,

    tx: Sender<AsyncEvent>,
    rx: Receiver<AsyncEvent>,
}

impl OneTableApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_chinese_font(&cc.egui_ctx);
        apply_compact_style(&cc.egui_ctx);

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
            guest_name: String::new(),
            busy: false,
            settings_open: false,
            guest_dialog_open: false,
            guest_error: None,
            status_text: "就绪".to_string(),
            status_is_error: false,
            tx,
            rx,
        };

        if let Some(token) = app.config.token.clone() {
            app.busy = true;
            app.status_text = "恢复会话…".to_string();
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

    fn poll_events(&mut self, ctx: &egui::Context) {
        while let Ok(evt) = self.rx.try_recv() {
            self.busy = false;
            match evt {
                AsyncEvent::AuthDone(Ok(payload)) => {
                    self.status_is_error = false;
                    self.status_text = "已连接".to_string();
                    self.password.clear();
                    self.config.server_url = self.server_url.trim().to_string();
                    self.config.last_username = payload.user.username.clone();
                    self.config.token = Some(payload.token.clone());
                    self.config.save();
                    self.session = Session::Account {
                        user: payload.user,
                        token: payload.token,
                    };
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(380.0, 500.0)));
                }
                AsyncEvent::AuthDone(Err(err)) => {
                    self.status_is_error = true;
                    self.status_text = err;
                }
                AsyncEvent::ResumeDone(Ok(user)) => {
                    self.status_is_error = false;
                    self.status_text = "已连接".to_string();
                    if let Some(token) = self.config.token.clone() {
                        self.session = Session::Account { user, token };
                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(380.0, 500.0)));
                    }
                }
                AsyncEvent::ResumeDone(Err(_)) => {
                    self.status_is_error = false;
                    self.status_text = "就绪".to_string();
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

        if base.is_empty() || username.is_empty() || password.is_empty() {
            self.status_is_error = true;
            self.status_text = "请填写完整信息".to_string();
            return;
        }

        self.busy = true;
        self.status_is_error = false;
        self.status_text = if self.tab == AuthTab::Login {
            "登录中…".to_string()
        } else {
            "注册中…".to_string()
        };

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

    fn enter_guest(&mut self, ctx: &egui::Context) {
        let nick = self.guest_name.trim().to_string();
        if nick.is_empty() {
            self.guest_error = Some("请输入昵称".to_string());
            return;
        }
        self.guest_error = None;
        self.guest_dialog_open = false;
        self.session = Session::Guest { nickname: nick };
        self.status_is_error = false;
        self.status_text = "游客模式".to_string();
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(380.0, 500.0)));
    }

    fn render_guest_dialog(&mut self, ctx: &egui::Context) {
        if !self.guest_dialog_open {
            return;
        }
        let mut open = self.guest_dialog_open;
        let mut confirm = false;
        let mut cancel = false;

        egui::Window::new("游客进入")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .fixed_size(egui::vec2(260.0, 100.0))
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("请输入昵称").size(12.0).color(egui::Color32::GRAY));
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.guest_name)
                        .desired_width(f32::INFINITY)
                        .hint_text("例如：小明"),
                );
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    confirm = true;
                }
                if let Some(err) = &self.guest_error {
                    ui.colored_label(egui::Color32::from_rgb(200, 30, 30), err);
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("进入").clicked() {
                        confirm = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                        self.guest_error = None;
                    }
                });
            });

        self.guest_dialog_open = open && !cancel;
        if confirm {
            self.enter_guest(ctx);
        }
    }

    fn do_logout(&mut self, ctx: &egui::Context) {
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
        self.status_is_error = false;
        self.status_text = "已退出".to_string();
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(340.0, 270.0)));
    }

    fn render_settings_page(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("settings_header")
            .exact_height(34.0)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(245, 245, 245))
                    .stroke(egui::Stroke::new(0.5_f32, egui::Color32::from_rgb(212, 212, 216)))
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(egui::RichText::new("设置").strong().size(13.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("返回").clicked() {
                            self.server_url = self.config.server_url.clone();
                            self.settings_open = false;
                        }
                    });
                });
            });

        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(16, 16)),
            )
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("连接").strong().size(13.0));
                ui.separator();
                ui.add_space(6.0);

                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([10.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("信令服务器");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.server_url)
                                .desired_width(f32::INFINITY)
                                .hint_text(crate::config::DEFAULT_SERVER_URL),
                        );
                        ui.end_row();
                    });

                ui.add_space(16.0);
                ui.separator();
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new("保存").min_size(egui::vec2(72.0, 26.0)))
                        .clicked()
                    {
                        let trimmed = self.server_url.trim().to_string();
                        if trimmed.is_empty() {
                            self.status_is_error = true;
                            self.status_text = "服务器地址不能为空".to_string();
                        } else {
                            self.server_url = trimmed.clone();
                            self.config.server_url = trimmed;
                            self.config.save();
                            self.status_is_error = false;
                            self.status_text = "已保存服务器设置".to_string();
                            self.settings_open = false;
                        }
                    }
                    if ui
                        .add(egui::Button::new("恢复默认").min_size(egui::vec2(84.0, 26.0)))
                        .clicked()
                    {
                        self.server_url = crate::config::DEFAULT_SERVER_URL.to_string();
                    }
                });
            });
    }

    fn render_status_bar(&self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_bar")
            .exact_height(24.0)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(240, 240, 240))
                    .stroke(egui::Stroke::new(0.5_f32, egui::Color32::from_rgb(212, 212, 216)))
                    .inner_margin(egui::Margin::symmetric(8, 2)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let color = if self.status_is_error {
                        egui::Color32::from_rgb(200, 30, 30)
                    } else {
                        egui::Color32::from_rgb(82, 82, 91)
                    };
                    ui.label(egui::RichText::new(&self.status_text).size(11.5).color(color));
                });
            });
    }

    fn render_signed_out(&mut self, ctx: &egui::Context) {
        // Compact top bar (Radmin-style minimal header)
        egui::TopBottomPanel::top("login_header")
            .exact_height(34.0)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(245, 245, 245))
                    .stroke(egui::Stroke::new(0.5_f32, egui::Color32::from_rgb(212, 212, 216)))
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(egui::RichText::new("oneTable").strong().size(13.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("设置").clicked() {
                            self.settings_open = true;
                        }
                        if ui
                            .selectable_label(self.tab == AuthTab::Register, "注册")
                            .clicked()
                        {
                            self.tab = AuthTab::Register;
                            self.status_is_error = false;
                            self.status_text = "就绪".to_string();
                        }
                        if ui
                            .selectable_label(self.tab == AuthTab::Login, "登录")
                            .clicked()
                        {
                            self.tab = AuthTab::Login;
                            self.status_is_error = false;
                            self.status_text = "就绪".to_string();
                        }
                    });
                });
            });

        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(16, 16)),
            )
            .show(ctx, |ui| {
                egui::Grid::new("auth_grid")
                    .num_columns(2)
                    .spacing([10.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("用户名");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.username)
                                .desired_width(f32::INFINITY),
                        );
                        ui.end_row();

                        ui.label("密码");
                        let pw = ui.add(
                            egui::TextEdit::singleline(&mut self.password)
                                .password(true)
                                .desired_width(f32::INFINITY),
                        );
                        if pw.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            self.submit_auth(ctx);
                        }
                        ui.end_row();

                        if self.tab == AuthTab::Register {
                            ui.label("昵称");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.display_name)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("可选"),
                            );
                            ui.end_row();
                        }
                    });

                ui.add_space(16.0);
                ui.separator();
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    let action_text = match self.tab {
                        AuthTab::Login => "登录",
                        AuthTab::Register => "注册",
                    };
                    if ui
                        .add_enabled(
                            !self.busy,
                            egui::Button::new(action_text).min_size(egui::vec2(88.0, 28.0)),
                        )
                        .clicked()
                    {
                        self.submit_auth(ctx);
                    }

                    if ui
                        .add_enabled(
                            !self.busy,
                            egui::Button::new("游客进入").min_size(egui::vec2(88.0, 28.0)),
                        )
                        .clicked()
                    {
                        self.guest_error = None;
                        self.guest_dialog_open = true;
                    }
                });
            });
    }

    fn render_signed_in(&mut self, ctx: &egui::Context) {
        let (name, mode_tag, is_online) = match &self.session {
            Session::Account { user, .. } => {
                (format!("{} (@{})", user.display_name, user.username), "登录", true)
            }
            Session::Guest { nickname } => (nickname.clone(), "游客", false),
            Session::SignedOut => return,
        };

        // Top header bar (Radmin VPN style: identity + power/logout)
        egui::TopBottomPanel::top("main_header")
            .exact_height(38.0)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(245, 245, 245))
                    .stroke(egui::Stroke::new(0.5_f32, egui::Color32::from_rgb(212, 212, 216)))
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let dot_color = if is_online {
                        egui::Color32::from_rgb(22, 163, 74)
                    } else {
                        egui::Color32::from_rgb(161, 161, 170)
                    };
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                    ui.painter().circle_filled(rect.center(), 4.0, dot_color);
                    ui.label(egui::RichText::new(&name).strong().size(13.0));
                    ui.label(
                        egui::RichText::new(format!("[{mode_tag}]"))
                            .size(11.5)
                            .color(egui::Color32::GRAY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("退出").clicked() {
                            self.do_logout(ctx);
                        }
                        if ui.small_button("设置").clicked() {
                            self.settings_open = true;
                        }
                    });
                });
            });

        // Compact action toolbar
        egui::TopBottomPanel::top("main_toolbar")
            .exact_height(32.0)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(250, 250, 250))
                    .stroke(egui::Stroke::new(0.5_f32, egui::Color32::from_rgb(228, 228, 231)))
                    .inner_margin(egui::Margin::symmetric(8, 3)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let _ = ui.add_enabled(false, egui::Button::new("创建网络").small());
                    let _ = ui.add_enabled(false, egui::Button::new("加入网络").small());
                    let _ = ui.add_enabled(false, egui::Button::new("添加好友").small());
                });
            });

        self.render_status_bar(ctx);

        // Dense list area (ready for friends & rooms tree)
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::same(10)),
            )
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("（暂无好友 / 网络，下一步接入）")
                        .size(12.0)
                        .color(egui::Color32::GRAY),
                );
            });
    }
}

impl eframe::App for OneTableApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events(ctx);
        if self.settings_open {
            self.render_settings_page(ctx);
            return;
        }
        match &self.session {
            Session::SignedOut => self.render_signed_out(ctx),
            _ => self.render_signed_in(ctx),
        }
        self.render_guest_dialog(ctx);
    }
}

fn apply_compact_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::light();
    style.visuals.window_corner_radius = egui::CornerRadius::same(2);
    style.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(3);
    style.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(3);
    style.visuals.widgets.active.corner_radius = egui::CornerRadius::same(3);
    style.spacing.item_spacing = egui::vec2(6.0, 6.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::proportional(13.0),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::proportional(12.5),
    );
    ctx.set_style(style);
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
