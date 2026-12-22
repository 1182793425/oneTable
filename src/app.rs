use eframe::egui;

use crate::config::LocalConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Settings,
    OnlineRoom { is_host: bool },
    DirectRoom { is_host: bool },
}

pub struct OneTableApp {
    config: LocalConfig,
    page: Page,

    nickname: String,
    server_url: String,

    // Online room (via signalbox server)
    room_name: String,
    room_password: String,
    join_room_id: String,

    // Direct mode (no server)
    direct_link_input: String,

    status_text: String,
    status_is_error: bool,
}

impl OneTableApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_chinese_font(&cc.egui_ctx);
        apply_compact_style(&cc.egui_ctx);

        let config = LocalConfig::load();
        Self {
            nickname: config.nickname.clone(),
            server_url: config.server_url.clone(),
            config,
            page: Page::Home,
            room_name: String::new(),
            room_password: String::new(),
            join_room_id: String::new(),
            direct_link_input: String::new(),
            status_text: "就绪".to_string(),
            status_is_error: false,
        }
    }

    fn save_nickname(&mut self) -> Option<String> {
        let nick = self.nickname.trim().to_string();
        if nick.is_empty() {
            self.status_is_error = true;
            self.status_text = "请先填写昵称".to_string();
            return None;
        }
        self.nickname = nick.clone();
        self.config.nickname = nick.clone();
        self.config.save();
        self.status_is_error = false;
        Some(nick)
    }

    fn render_top_bar(&mut self, ctx: &egui::Context, title: &str, show_back: bool, show_settings: bool) {
        egui::TopBottomPanel::top("top_bar")
            .exact_height(34.0)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(245, 245, 245))
                    .stroke(egui::Stroke::new(0.5_f32, egui::Color32::from_rgb(212, 212, 216)))
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(egui::RichText::new(title).strong().size(13.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if show_back && ui.small_button("返回").clicked() {
                            if self.page == Page::Settings {
                                self.server_url = self.config.server_url.clone();
                            }
                            self.page = Page::Home;
                            self.status_is_error = false;
                            self.status_text = "就绪".to_string();
                        }
                        if show_settings && ui.small_button("设置").clicked() {
                            self.server_url = self.config.server_url.clone();
                            self.page = Page::Settings;
                        }
                    });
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

    fn render_section_header(ui: &mut egui::Ui, label: &str) {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(label)
                    .size(11.5)
                    .strong()
                    .color(egui::Color32::from_rgb(82, 82, 91)),
            );
            ui.add(egui::Separator::default().horizontal());
        });
    }

    fn render_home(&mut self, ctx: &egui::Context) {
        self.render_top_bar(ctx, "oneTable", false, true);
        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(14, 14)),
            )
            .show(ctx, |ui| {
                // Shared identity
                ui.horizontal(|ui| {
                    ui.label("昵称");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.nickname)
                            .desired_width(f32::INFINITY)
                            .hint_text("输入显示昵称"),
                    );
                });

                ui.add_space(16.0);

                // Section 1: Via signaling server (Create + Join by Room ID)
                Self::render_section_header(ui, "通过服务器");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_sized([86.0, 28.0], egui::Button::new("创建房间"))
                        .clicked()
                    {
                        if self.save_nickname().is_some() {
                            self.page = Page::OnlineRoom { is_host: true };
                            self.status_text = "服务器 · 创建房间".to_string();
                        }
                    }

                    let input_w = (ui.available_width() - 58.0).max(80.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.join_room_id)
                            .desired_width(input_w)
                            .hint_text("房间号"),
                    );
                    if ui
                        .add_sized([52.0, 28.0], egui::Button::new("加入"))
                        .clicked()
                    {
                        if self.save_nickname().is_some() {
                            if self.join_room_id.trim().is_empty() {
                                self.status_is_error = true;
                                self.status_text = "请输入房间号".to_string();
                            } else {
                                self.page = Page::OnlineRoom { is_host: false };
                                self.status_text = format!("准备加入房间 {}", self.join_room_id.trim());
                            }
                        }
                    }
                });

                ui.add_space(16.0);

                // Section 2: Serverless direct connect (Generate link + Join by link)
                Self::render_section_header(ui, "无服务器直连");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_sized([86.0, 28.0], egui::Button::new("生成链接"))
                        .clicked()
                    {
                        if self.save_nickname().is_some() {
                            self.page = Page::DirectRoom { is_host: true };
                            self.status_text = "无服直连 · 生成链接".to_string();
                        }
                    }

                    let input_w = (ui.available_width() - 58.0).max(80.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.direct_link_input)
                            .desired_width(input_w)
                            .hint_text("onetable://..."),
                    );
                    if ui
                        .add_sized([52.0, 28.0], egui::Button::new("加入"))
                        .clicked()
                    {
                        if self.save_nickname().is_some() {
                            if self.direct_link_input.trim().is_empty() {
                                self.status_is_error = true;
                                self.status_text = "请粘贴直连链接".to_string();
                            } else {
                                self.page = Page::DirectRoom { is_host: false };
                                self.status_text = "准备通过直连链接加入".to_string();
                            }
                        }
                    }
                });
            });
    }

    fn render_online_room(&mut self, ctx: &egui::Context, is_host: bool) {
        self.render_top_bar(
            ctx,
            if is_host {
                "服务器 · 创建房间"
            } else {
                "服务器 · 加入房间"
            },
            true,
            true,
        );
        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(14, 14)),
            )
            .show(ctx, |ui| {
                egui::Grid::new("online_room_grid")
                    .num_columns(2)
                    .spacing([10.0, 10.0])
                    .show(ui, |ui| {
                        if is_host {
                            ui.label("房间名");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.room_name)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("例如：今晚开黑"),
                            );
                            ui.end_row();
                        } else {
                            ui.label("房间号");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.join_room_id)
                                    .desired_width(f32::INFINITY),
                            );
                            ui.end_row();
                        }
                        ui.label("密码");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.room_password)
                                .password(true)
                                .desired_width(f32::INFINITY)
                                .hint_text("可选"),
                        );
                        ui.end_row();
                    });

                ui.add_space(12.0);
                ui.label(
                    egui::RichText::new(format!("信令：{}", self.config.server_url))
                        .size(11.5)
                        .color(egui::Color32::GRAY),
                );
            });
    }

    fn render_direct_room(&mut self, ctx: &egui::Context, is_host: bool) {
        self.render_top_bar(
            ctx,
            if is_host {
                "直连 · 生成链接"
            } else {
                "直连 · 加入链接"
            },
            true,
            false,
        );
        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(14, 14)),
            )
            .show(ctx, |ui| {
                if is_host {
                    ui.label(
                        egui::RichText::new("将在本机监听 UDP 端口并生成直连链接，发送给好友即可加入。")
                            .size(12.0)
                            .color(egui::Color32::GRAY),
                    );
                } else {
                    ui.label("直连链接");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.direct_link_input)
                            .desired_width(f32::INFINITY)
                            .hint_text("onetable://..."),
                    );
                }
            });
    }

    fn render_settings(&mut self, ctx: &egui::Context) {
        self.render_top_bar(ctx, "设置", true, false);
        self.render_status_bar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(14, 14)),
            )
            .show(ctx, |ui| {
                Self::render_section_header(ui, "信令服务器");
                ui.add_space(6.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.server_url)
                        .desired_width(f32::INFINITY)
                        .hint_text(crate::config::DEFAULT_SERVER_URL),
                );

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_sized([72.0, 26.0], egui::Button::new("保存"))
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
                            self.status_text = "已保存设置".to_string();
                            self.page = Page::Home;
                        }
                    }
                    if ui
                        .add_sized([84.0, 26.0], egui::Button::new("恢复默认"))
                        .clicked()
                    {
                        self.server_url = crate::config::DEFAULT_SERVER_URL.to_string();
                    }
                });
            });
    }
}

impl eframe::App for OneTableApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        match self.page {
            Page::Home => self.render_home(ctx),
            Page::Settings => self.render_settings(ctx),
            Page::OnlineRoom { is_host } => self.render_online_room(ctx, is_host),
            Page::DirectRoom { is_host } => self.render_direct_room(ctx, is_host),
        }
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
