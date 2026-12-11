#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use eframe::egui;
use serde::Deserialize;

const SEMIBOLD_FAMILY: &str = "semibold";

// Color system (Dark Minimal / Dark Enterprise)
const BG_PRIMARY: egui::Color32 = egui::Color32::from_rgb(11, 12, 16);       // #0B0C10
const BG_SECONDARY: egui::Color32 = egui::Color32::from_rgb(17, 19, 25);     // #111319
const SURFACE: egui::Color32 = egui::Color32::from_rgb(23, 25, 34);          // #171922
const SURFACE_HOVER: egui::Color32 = egui::Color32::from_rgb(31, 34, 46);    // #1F222E
const BORDER: egui::Color32 = egui::Color32::from_rgb(41, 44, 55);           // #292C37
const BORDER_SUBTLE: egui::Color32 = egui::Color32::from_rgb(32, 35, 45);    // #20232D
const TEXT_PRIMARY: egui::Color32 = egui::Color32::from_rgb(230, 232, 240);  // #E6E8F0
const TEXT_SECONDARY: egui::Color32 = egui::Color32::from_rgb(146, 151, 168);// #9297A8
const ACCENT_PURPLE: egui::Color32 = egui::Color32::from_rgb(145, 71, 255);  // #9147FF
const STATUS_GREEN: egui::Color32 = egui::Color32::from_rgb(16, 185, 129);   // #10B981
const STATUS_RED: egui::Color32 = egui::Color32::from_rgb(239, 68, 68);      // #EF4444
const STATUS_YELLOW: egui::Color32 = egui::Color32::from_rgb(234, 179, 8);   // #EAB308
const STATUS_BLUE: egui::Color32 = egui::Color32::from_rgb(59, 130, 246);    // #3B82F6
const STATUS_CYAN: egui::Color32 = egui::Color32::from_rgb(56, 189, 248);    // #38BDF8

fn semibold_family() -> egui::FontFamily {
    egui::FontFamily::Name(SEMIBOLD_FAMILY.into())
}

fn semibold_text(text: impl Into<String>, size: f32, color: egui::Color32) -> egui::RichText {
    egui::RichText::new(text)
        .font(egui::FontId::new(size, semibold_family()))
        .color(color)
}

#[derive(Debug, Clone, Deserialize)]
struct GameStateInfo {
    #[serde(default)]
    order: u64,
    count: usize,
    active_count: usize,
    waiting_count: usize,
    is_active: bool,
    streamers: Vec<String>,
    min_watched: i32,
    required_minutes: i32,
    #[allow(dead_code)]
    left_minutes: i32,
    time_left: String,
    drop_index: i32,
    drop_total: i32,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkerStateFile {
    updated_at: u64,
    #[allow(dead_code)]
    start_time: u64,
    uptime_seconds: u64,
    node_name: String,
    master_url: String,
    master_connected: bool,
    #[allow(dead_code)]
    parent_pid: u32,
    #[allow(dead_code)]
    cpu_percent: f64,
    ram_used_mb: f64,
    ram_total_mb: f64,
    total_accounts: usize,
    max_containers: usize,
    games: BTreeMap<String, GameStateInfo>,
}

enum ConnectionStatus {
    Online,
    Offline,
    Connecting,
}

struct TdcDashboardApp {
    state: Option<WorkerStateFile>,
    last_read: SystemTime,
}

impl Default for TdcDashboardApp {
    fn default() -> Self {
        Self {
            state: None,
            last_read: SystemTime::UNIX_EPOCH,
        }
    }
}

impl TdcDashboardApp {
    fn reload_state(&mut self) {
        let candidates = [
            Path::new(".worker_state.json"),
            Path::new("../.worker_state.json"),
        ];

        for p in &candidates {
            if p.exists() {
                if let Ok(content) = fs::read_to_string(p) {
                    if let Ok(st) = serde_json::from_str::<WorkerStateFile>(&content) {
                        self.state = Some(st);
                        self.last_read = SystemTime::now();
                        return;
                    }
                }
            }
        }
        self.last_read = SystemTime::now();
    }
}

impl eframe::App for TdcDashboardApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render_ui(ctx);
    }
}

impl TdcDashboardApp {
    fn render_ui(&mut self, ctx: &egui::Context) {
        // Poll state file every 500ms
        if self.last_read.elapsed().unwrap_or(Duration::from_secs(10)) > Duration::from_millis(500) {
            self.reload_state();
        }

        ctx.request_repaint_after(Duration::from_millis(500));

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Preserve exact connection status logic (fresh within 6s + master_connected)
        let (conn_status, updated_sec_ago) = if let Some(ref st) = self.state {
            let diff = now_secs.saturating_sub(st.updated_at);
            let status = if st.master_connected && diff <= 6 {
                ConnectionStatus::Online
            } else {
                ConnectionStatus::Offline
            };
            (status, diff)
        } else {
            (ConnectionStatus::Connecting, 999)
        };

        // TOP HEADER PANEL
        egui::TopBottomPanel::top("header_panel")
            .frame(
                egui::Frame::none()
                    .fill(BG_SECONDARY)
                    .inner_margin(egui::Margin::symmetric(16.0, 11.0))
                    .stroke(egui::Stroke::NONE),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    draw_brand_logo(ui, 24.0, BG_SECONDARY);
                    ui.add_space(6.0);
                    ui.label(semibold_text("Twitch Drops Cluster", 16.5, TEXT_PRIMARY));

                    // Vertical divider
                    ui.add_space(6.0);
                    let (div_rect, _) = ui.allocate_exact_size(egui::vec2(1.0, 16.0), egui::Sense::hover());
                    ui.painter().rect_filled(div_rect, egui::Rounding::ZERO, BORDER);
                    ui.add_space(6.0);

                    ui.label(egui::RichText::new("Worker Dashboard").size(13.0).color(TEXT_SECONDARY));

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        draw_status_badge(ui, &conn_status);
                    });
                });

                // Crisp 1px bottom border across full width
                let rect = ui.max_rect();
                let y = rect.bottom() + 11.0;
                ui.painter().line_segment(
                    [egui::pos2(rect.left() - 16.0, y), egui::pos2(rect.right() + 16.0, y)],
                    egui::Stroke::new(1.0_f32, BORDER),
                );
            });

        // BOTTOM STATUS BAR
        egui::TopBottomPanel::bottom("footer_panel")
            .frame(
                egui::Frame::none()
                    .fill(BG_SECONDARY)
                    .inner_margin(egui::Margin::symmetric(16.0, 8.0)),
            )
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                let top_y = rect.top() - 8.0;
                ui.painter().line_segment(
                    [egui::pos2(rect.left() - 16.0, top_y), egui::pos2(rect.right() + 16.0, top_y)],
                    egui::Stroke::new(1.0_f32, BORDER),
                );

                ui.horizontal(|ui| {
                    draw_icon(ui, IconKind::Campaigns, 13.0, TEXT_SECONDARY);
                    ui.add_space(2.0);
                    ui.label(egui::RichText::new("TDC Native Dashboard").size(11.5).color(TEXT_SECONDARY));

                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("•").size(11.5).color(BORDER));
                    ui.add_space(6.0);

                    draw_icon(ui, IconKind::Uptime, 13.0, TEXT_SECONDARY);
                    ui.add_space(2.0);
                    let sync_text = if self.state.is_none() {
                        "Синхронизация: ожидание...".to_string()
                    } else if updated_sec_ago < 2 {
                        "Синхронизация: живая (1с)".to_string()
                    } else {
                        format!("Синхронизация: {}с назад", updated_sec_ago)
                    };
                    ui.label(egui::RichText::new(sync_text).size(11.5).color(TEXT_SECONDARY));

                    if let Some(ref st) = self.state {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let url_disp = st.master_url.replace("ws://", "").replace("wss://", "");
                            ui.label(
                                egui::RichText::new(format!("Сервер: {}", url_disp))
                                    .size(11.5)
                                    .color(TEXT_SECONDARY),
                            );
                            ui.add_space(2.0);
                            draw_icon(ui, IconKind::Server, 13.0, TEXT_SECONDARY);
                        });
                    }
                });
            });

        // MAIN WORKSPACE
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG_PRIMARY)
                    .inner_margin(egui::Margin::symmetric(16.0, 14.0)),
            )
            .show(ctx, |ui| {
                if let Some(st) = self.state.clone() {
                    // METRICS PANEL
                    draw_metrics_grid(ui, &st);

                    ui.add_space(14.0);

                    // CAMPAIGNS WORKSPACE CONTAINER
                    let avail = ui.available_size();
                    egui::Frame::none()
                        .fill(BG_SECONDARY)
                        .stroke(egui::Stroke::new(1.0_f32, BORDER))
                        .rounding(egui::Rounding::ZERO)
                        .show(ui, |ui| {
                            ui.set_min_size(avail);

                            // Workspace Header
                            egui::Frame::none()
                                .fill(SURFACE)
                                .inner_margin(egui::Margin::symmetric(14.0, 9.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        // Thin vertical purple accent bar
                                        let (bar_rect, _) = ui.allocate_exact_size(
                                            egui::vec2(3.0, 16.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().rect_filled(bar_rect, egui::Rounding::ZERO, ACCENT_PURPLE);
                                        ui.add_space(4.0);

                                        ui.label(semibold_text("Активные кампании", 14.0, TEXT_PRIMARY));
                                        ui.add_space(2.0);
                                        ui.label(
                                            egui::RichText::new("(сгруппировано по играм)")
                                                .size(12.0)
                                                .color(TEXT_SECONDARY),
                                        );

                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            if draw_refresh_button(ui) {
                                                self.reload_state();
                                            }
                                        });
                                    });
                                });

                            // Header bottom divider
                            let sep_rect = ui.available_rect_before_wrap();
                            ui.painter().line_segment(
                                [
                                    egui::pos2(sep_rect.left(), sep_rect.top()),
                                    egui::pos2(sep_rect.right(), sep_rect.top()),
                                ],
                                egui::Stroke::new(1.0_f32, BORDER),
                            );

                            // Workspace Body
                            egui::Frame::none()
                                .inner_margin(egui::Margin::same(14.0))
                                .show(ui, |ui| {
                                    if st.games.is_empty() {
                                        draw_empty_campaigns(ui);
                                    } else {
                                        egui::ScrollArea::vertical()
                                            .auto_shrink([false, false])
                                            .show(ui, |ui| {
                                                let mut ordered_games: Vec<(&String, &GameStateInfo)> =
                                                    st.games.iter().collect();
                                                ordered_games.sort_by(|(name_a, a), (name_b, b)| {
                                                    a.order.cmp(&b.order).then_with(|| name_a.cmp(name_b))
                                                });

                                                for (idx, (game_name, g)) in ordered_games.iter().enumerate() {
                                                    if idx > 0 {
                                                        ui.add_space(10.0);
                                                    }
                                                    draw_game_card(ui, game_name, g);
                                                }
                                            });
                                    }
                                });
                        });
                } else {
                    // CONNECTING / WAITING FOR WORKER STATE
                    let avail = ui.available_size();
                    egui::Frame::none()
                        .fill(BG_SECONDARY)
                        .stroke(egui::Stroke::new(1.0_f32, BORDER))
                        .rounding(egui::Rounding::ZERO)
                        .show(ui, |ui| {
                            ui.set_min_size(avail);
                            draw_waiting_for_worker(ui);
                        });
                }
            });
    }
}

fn draw_status_badge(ui: &mut egui::Ui, status: &ConnectionStatus) {
    let (label, color) = match status {
        ConnectionStatus::Online => ("ONLINE", STATUS_GREEN),
        ConnectionStatus::Offline => ("OFFLINE (НЕТ СВЯЗИ)", STATUS_RED),
        ConnectionStatus::Connecting => ("CONNECTING", STATUS_YELLOW),
    };

    egui::Frame::none()
        .fill(SURFACE)
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .rounding(egui::Rounding::ZERO)
        .inner_margin(egui::Margin::symmetric(10.0, 4.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (dot_rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 3.5, color);
                ui.add_space(2.0);
                ui.label(semibold_text(label, 12.0, color));
            });
        });
}

fn draw_refresh_button(ui: &mut egui::Ui) -> bool {
    let desired = egui::vec2(96.0, 26.0);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click());
    let hovered = response.hovered();

    let fill = if hovered { SURFACE_HOVER } else { BG_SECONDARY };
    let border_col = if hovered { ACCENT_PURPLE } else { BORDER };

    ui.painter().rect(
        rect,
        egui::Rounding::ZERO,
        fill,
        egui::Stroke::new(1.0_f32, border_col),
    );

    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 16.0, rect.center().y),
        egui::vec2(13.0, 13.0),
    );
    paint_icon(ui.painter(), icon_rect, IconKind::Refresh, TEXT_PRIMARY);

    ui.painter().text(
        egui::pos2(rect.left() + 28.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        "Обновить",
        egui::FontId::new(12.0, semibold_family()),
        TEXT_PRIMARY,
    );

    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    response.clicked()
}

fn draw_metrics_grid(ui: &mut egui::Ui, st: &WorkerStateFile) {
    let acc_str = format!("{} / {}", st.total_accounts, st.max_containers);
    let camp_str = format!("{}", st.games.len());
    let ram_str = if st.ram_total_mb > 0.0 {
        format!("{:.1} GB", st.ram_used_mb / 1024.0)
    } else {
        format!("{:.0} MB", st.ram_used_mb)
    };
    let uptime_str = format_uptime(st.uptime_seconds);
    let cap_str = format!("{}", st.max_containers);
    let build_str = format!("#{}", include_str!("../../BUILD_NUMBER").trim());

    let metrics: [(&str, &str, IconKind, egui::Color32, egui::Color32); 7] = [
        ("Нода", &st.node_name, IconKind::Node, TEXT_SECONDARY, TEXT_PRIMARY),
        ("Аккаунтов", &acc_str, IconKind::Accounts, ACCENT_PURPLE, ACCENT_PURPLE),
        ("Кампаний", &camp_str, IconKind::Campaigns, STATUS_BLUE, STATUS_BLUE),
        ("RAM", &ram_str, IconKind::Memory, STATUS_YELLOW, STATUS_YELLOW),
        ("Аптайм", &uptime_str, IconKind::Uptime, STATUS_CYAN, TEXT_PRIMARY),
        ("Вместимость", &cap_str, IconKind::Capacity, STATUS_GREEN, STATUS_GREEN),
        ("Сборка", &build_str, IconKind::Build, STATUS_GREEN, STATUS_CYAN),
    ];

    let avail_w = ui.available_width().max(240.0);
    let gap = 8.0;
    let min_tile_w = 114.0;
    let cols = ((avail_w + gap) / (min_tile_w + gap)).floor().clamp(2.0, 7.0) as usize;
    let tile_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
    let tile_h = 52.0;

    for row in metrics.chunks(cols) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (label, value, icon, icon_color, val_color) in row {
                draw_metric_tile(ui, tile_w, tile_h, label, value, *icon, *icon_color, *val_color);
            }
        });
        ui.add_space(6.0);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_metric_tile(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    label: &str,
    value: &str,
    icon: IconKind,
    icon_color: egui::Color32,
    val_color: egui::Color32,
) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let hovered = response.hovered();

    let fill = if hovered { SURFACE_HOVER } else { SURFACE };
    let stroke_col = if hovered { egui::Color32::from_rgb(58, 63, 79) } else { BORDER };

    ui.painter().rect(
        rect,
        egui::Rounding::ZERO,
        fill,
        egui::Stroke::new(1.0_f32, stroke_col),
    );

    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 20.0, rect.center().y),
        egui::vec2(16.0, 16.0),
    );
    paint_icon(ui.painter(), icon_rect, icon, icon_color);

    let text_x = rect.left() + 36.0;
    ui.painter().text(
        egui::pos2(text_x, rect.top() + 14.0),
        egui::Align2::LEFT_CENTER,
        format!("{}:", label),
        egui::FontId::new(11.5, egui::FontFamily::Proportional),
        TEXT_SECONDARY,
    );

    ui.painter().text(
        egui::pos2(text_x, rect.bottom() - 16.0),
        egui::Align2::LEFT_CENTER,
        value,
        egui::FontId::new(13.5, semibold_family()),
        val_color,
    );
}

fn draw_empty_campaigns(ui: &mut egui::Ui) {
    let avail = ui.available_size();
    let box_h = avail.y.max(220.0);
    ui.allocate_ui_with_layout(
        egui::vec2(avail.x, box_h),
        egui::Layout::centered_and_justified(egui::Direction::TopDown),
        |ui| {
            ui.vertical_centered(|ui| {
                let offset = ((box_h - 120.0) * 0.42).max(16.0);
                ui.add_space(offset);
                draw_brand_logo(ui, 44.0, BG_SECONDARY);
                ui.add_space(14.0);
                ui.label(semibold_text("Нет активных задач фарма", 16.0, TEXT_PRIMARY));
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("Ожидание назначения кампаний от главного сервера...")
                        .size(12.5)
                        .color(TEXT_SECONDARY),
                );
            });
        },
    );
}

fn draw_waiting_for_worker(ui: &mut egui::Ui) {
    let avail = ui.available_size();
    let box_h = avail.y.max(220.0);
    ui.allocate_ui_with_layout(
        egui::vec2(avail.x, box_h),
        egui::Layout::centered_and_justified(egui::Direction::TopDown),
        |ui| {
            ui.vertical_centered(|ui| {
                let offset = ((box_h - 110.0) * 0.42).max(16.0);
                ui.add_space(offset);
                draw_icon(ui, IconKind::Search, 36.0, STATUS_YELLOW);
                ui.add_space(12.0);
                ui.label(semibold_text("Поиск запущенного воркера...", 15.5, TEXT_PRIMARY));
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("Ожидание файла состояния .worker_state.json")
                        .size(12.5)
                        .color(TEXT_SECONDARY),
                );
            });
        },
    );
}

fn draw_game_card(ui: &mut egui::Ui, game_name: &str, g: &GameStateInfo) {
    let frame = egui::Frame::none()
        .fill(SURFACE)
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .inner_margin(egui::Margin::same(12.0))
        .rounding(egui::Rounding::ZERO);

    let resp = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());

        // Game Header
        ui.horizontal(|ui| {
            draw_icon(ui, IconKind::Gamepad, 16.0, ACCENT_PURPLE);
            ui.add_space(4.0);
            ui.label(semibold_text(game_name, 15.0, TEXT_PRIMARY));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let badge_text = format!("{} аккаунтов", g.count);
                egui::Frame::none()
                    .fill(BG_PRIMARY)
                    .stroke(egui::Stroke::new(1.0_f32, BORDER))
                    .rounding(egui::Rounding::ZERO)
                    .inner_margin(egui::Margin::symmetric(8.0, 2.0))
                    .show(ui, |ui| {
                        ui.label(semibold_text(badge_text, 12.0, ACCENT_PURPLE));
                    });
            });
        });

        ui.add_space(8.0);

        // Streamers and Drop details (wraps cleanly on narrow windows)
        ui.horizontal_wrapped(|ui| {
            let streamers_str = if g.streamers.is_empty() {
                "Поиск стримеров...".to_string()
            } else {
                g.streamers.join(", ")
            };
            draw_icon(ui, IconKind::Stream, 14.0, TEXT_SECONDARY);
            ui.add_space(2.0);
            ui.label(egui::RichText::new("Стример:").size(12.5).color(TEXT_SECONDARY));
            ui.label(semibold_text(streamers_str, 12.5, TEXT_PRIMARY));

            ui.add_space(14.0);

            draw_icon(ui, IconKind::DropTarget, 14.0, TEXT_SECONDARY);
            ui.add_space(2.0);
            ui.label(egui::RichText::new("Предмет:").size(12.5).color(TEXT_SECONDARY));
            let drop_str = if g.drop_total > 1 {
                format!("Дроп {}/{}", g.drop_index, g.drop_total)
            } else {
                "Дроп".to_string()
            };
            ui.label(semibold_text(drop_str, 12.5, STATUS_YELLOW));
        });

        ui.add_space(8.0);

        // Flat enterprise progress bar
        let pct = if g.required_minutes > 0 {
            (g.min_watched as f32 / g.required_minutes as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let progress_label = format!("{}/{} мин ({:.1}%)", g.min_watched, g.required_minutes, pct * 100.0);
        let fill_color = if g.is_active { STATUS_GREEN } else { STATUS_BLUE };
        draw_flat_progress_bar(ui, pct, &progress_label, fill_color);

        ui.add_space(8.0);

        // Sub-details: Accounts breakdown & Time left
        ui.horizontal(|ui| {
            let (dot_active, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
            ui.painter().circle_filled(dot_active.center(), 3.2, STATUS_GREEN);
            ui.label(egui::RichText::new("Фармят:").size(12.5).color(TEXT_SECONDARY));
            ui.label(semibold_text(format!("{}", g.active_count), 12.5, TEXT_PRIMARY));

            ui.add_space(12.0);

            let (dot_wait, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
            ui.painter().circle_stroke(dot_wait.center(), 3.2, egui::Stroke::new(1.3_f32, STATUS_YELLOW));
            ui.label(egui::RichText::new("В очереди:").size(12.5).color(TEXT_SECONDARY));
            ui.label(semibold_text(format!("{}", g.waiting_count), 12.5, TEXT_PRIMARY));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(semibold_text(format!("~{}", g.time_left), 12.5, TEXT_PRIMARY));
                ui.label(egui::RichText::new("Осталось:").size(12.5).color(TEXT_SECONDARY));
                ui.add_space(2.0);
                draw_icon(ui, IconKind::Clock, 13.0, TEXT_SECONDARY);
            });
        });
    });

    // Subtle left status strip on active campaigns
    if g.is_active {
        let r = resp.response.rect;
        let strip = egui::Rect::from_min_max(r.min, egui::pos2(r.left() + 2.0, r.bottom()));
        ui.painter().rect_filled(strip, egui::Rounding::ZERO, ACCENT_PURPLE);
    }
}

fn draw_flat_progress_bar(ui: &mut egui::Ui, pct: f32, text: &str, fill_color: egui::Color32) {
    let desired = egui::vec2(ui.available_width(), 20.0);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());

    ui.painter().rect(
        rect,
        egui::Rounding::ZERO,
        BG_PRIMARY,
        egui::Stroke::new(1.0_f32, BORDER),
    );

    if pct > 0.0 {
        let inner = rect.shrink(1.0);
        let fill_w = (inner.width() * pct).max(2.0);
        let fill_rect = egui::Rect::from_min_size(inner.min, egui::vec2(fill_w, inner.height()));
        ui.painter().rect_filled(fill_rect, egui::Rounding::ZERO, fill_color);
    }

    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::new(11.5, semibold_family()),
        TEXT_PRIMARY,
    );
}

#[derive(Clone, Copy)]
enum IconKind {
    Node,
    Accounts,
    Campaigns,
    Memory,
    Uptime,
    Capacity,
    Build,
    Refresh,
    Gamepad,
    Stream,
    DropTarget,
    Clock,
    Server,
    Search,
}

fn draw_brand_logo(ui: &mut egui::Ui, size: f32, eye_cutout: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let p = ui.painter();
    let s = size / 24.0;
    let pt = |x: f32, y: f32| egui::pos2(rect.left() + x * s, rect.top() + y * s);

    // Geometric Twitch-style chat bubble silhouette
    let outline = vec![
        pt(4.0, 2.0),
        pt(21.0, 2.0),
        pt(21.0, 14.0),
        pt(16.0, 19.0),
        pt(12.0, 19.0),
        pt(8.5, 22.0),
        pt(8.5, 19.0),
        pt(3.0, 19.0),
        pt(3.0, 6.0),
    ];
    p.add(egui::Shape::convex_polygon(
        outline,
        ACCENT_PURPLE,
        egui::Stroke::NONE,
    ));

    // Inner dark screen
    let screen = egui::Rect::from_min_max(pt(5.5, 4.5), pt(18.5, 14.5));
    p.rect_filled(screen, egui::Rounding::ZERO, eye_cutout);

    // Purple inner frame / eyes
    let eye_l = egui::Rect::from_min_max(pt(9.5, 7.0), pt(11.3, 11.8));
    let eye_r = egui::Rect::from_min_max(pt(14.2, 7.0), pt(16.0, 11.8));
    p.rect_filled(eye_l, egui::Rounding::ZERO, ACCENT_PURPLE);
    p.rect_filled(eye_r, egui::Rounding::ZERO, ACCENT_PURPLE);
}

fn draw_icon(ui: &mut egui::Ui, kind: IconKind, size: f32, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    paint_icon(ui.painter(), rect, kind, color);
}

fn paint_icon(painter: &egui::Painter, rect: egui::Rect, kind: IconKind, color: egui::Color32) {
    let s = rect.width() / 16.0;
    let stroke = egui::Stroke::new((1.4 * s).max(1.1), color);
    let pt = |x: f32, y: f32| egui::pos2(rect.left() + x * s, rect.top() + y * s);

    match kind {
        IconKind::Node => {
            painter.rect_stroke(
                egui::Rect::from_min_max(pt(2.0, 2.5), pt(14.0, 7.0)),
                egui::Rounding::ZERO,
                stroke,
            );
            painter.rect_stroke(
                egui::Rect::from_min_max(pt(2.0, 9.0), pt(14.0, 13.5)),
                egui::Rounding::ZERO,
                stroke,
            );
            painter.circle_filled(pt(4.5, 4.75), 1.0 * s, color);
            painter.circle_filled(pt(4.5, 11.25), 1.0 * s, color);
        }
        IconKind::Accounts => {
            painter.circle_stroke(pt(8.0, 8.0), 5.5 * s, stroke);
            painter.circle_filled(pt(8.0, 8.0), 1.6 * s, color);
            painter.line_segment([pt(8.0, 1.0), pt(8.0, 4.0)], stroke);
            painter.line_segment([pt(8.0, 12.0), pt(8.0, 15.0)], stroke);
            painter.line_segment([pt(1.0, 8.0), pt(4.0, 8.0)], stroke);
            painter.line_segment([pt(12.0, 8.0), pt(15.0, 8.0)], stroke);
        }
        IconKind::Campaigns => {
            // Stacked layers diamond
            painter.line_segment([pt(8.0, 2.0), pt(14.0, 5.5)], stroke);
            painter.line_segment([pt(14.0, 5.5), pt(8.0, 9.0)], stroke);
            painter.line_segment([pt(8.0, 9.0), pt(2.0, 5.5)], stroke);
            painter.line_segment([pt(2.0, 5.5), pt(8.0, 2.0)], stroke);
            painter.line_segment([pt(2.0, 8.5), pt(8.0, 12.0)], stroke);
            painter.line_segment([pt(8.0, 12.0), pt(14.0, 8.5)], stroke);
            painter.line_segment([pt(2.0, 11.5), pt(8.0, 14.5)], stroke);
            painter.line_segment([pt(8.0, 14.5), pt(14.0, 11.5)], stroke);
        }
        IconKind::Memory => {
            painter.rect_stroke(
                egui::Rect::from_min_max(pt(4.0, 4.0), pt(12.0, 12.0)),
                egui::Rounding::ZERO,
                stroke,
            );
            painter.rect_filled(
                egui::Rect::from_min_max(pt(6.2, 6.2), pt(9.8, 9.8)),
                egui::Rounding::ZERO,
                color,
            );
            for p in [5.5, 8.0, 10.5] {
                painter.line_segment([pt(p, 1.5), pt(p, 4.0)], stroke);
                painter.line_segment([pt(p, 12.0), pt(p, 14.5)], stroke);
                painter.line_segment([pt(1.5, p), pt(4.0, p)], stroke);
                painter.line_segment([pt(12.0, p), pt(14.5, p)], stroke);
            }
        }
        IconKind::Uptime | IconKind::Clock => {
            painter.circle_stroke(pt(8.0, 8.0), 5.8 * s, stroke);
            painter.line_segment([pt(8.0, 4.5), pt(8.0, 8.2)], stroke);
            painter.line_segment([pt(8.0, 8.2), pt(10.8, 9.8)], stroke);
        }
        IconKind::Capacity => {
            // Gauge arc approximation + needle
            painter.line_segment([pt(2.5, 11.5), pt(3.5, 6.5)], stroke);
            painter.line_segment([pt(3.5, 6.5), pt(8.0, 4.0)], stroke);
            painter.line_segment([pt(8.0, 4.0), pt(12.5, 6.5)], stroke);
            painter.line_segment([pt(12.5, 6.5), pt(13.5, 11.5)], stroke);
            painter.line_segment([pt(8.0, 11.5), pt(11.0, 7.5)], stroke);
            painter.circle_filled(pt(8.0, 11.5), 1.4 * s, color);
        }
        IconKind::Build => {
            painter.circle_stroke(pt(8.0, 8.0), 5.8 * s, stroke);
            painter.line_segment([pt(5.2, 8.2), pt(7.2, 10.4)], stroke);
            painter.line_segment([pt(7.2, 10.4), pt(11.2, 5.8)], stroke);
        }
        IconKind::Refresh => {
            painter.line_segment([pt(3.5, 6.0), pt(6.0, 3.5)], stroke);
            painter.line_segment([pt(6.0, 3.5), pt(11.0, 3.5)], stroke);
            painter.line_segment([pt(11.0, 3.5), pt(13.0, 6.0)], stroke);
            painter.line_segment([pt(12.5, 10.0), pt(10.0, 12.5)], stroke);
            painter.line_segment([pt(10.0, 12.5), pt(5.0, 12.5)], stroke);
            painter.line_segment([pt(5.0, 12.5), pt(3.0, 10.0)], stroke);
            // Arrowheads
            painter.line_segment([pt(13.0, 3.0), pt(13.0, 6.0)], stroke);
            painter.line_segment([pt(10.2, 6.0), pt(13.0, 6.0)], stroke);
            painter.line_segment([pt(3.0, 13.0), pt(3.0, 10.0)], stroke);
            painter.line_segment([pt(3.0, 10.0), pt(5.8, 10.0)], stroke);
        }
        IconKind::Gamepad => {
            painter.rect_stroke(
                egui::Rect::from_min_max(pt(1.8, 4.5), pt(14.2, 11.5)),
                egui::Rounding::ZERO,
                stroke,
            );
            painter.line_segment([pt(4.8, 6.5), pt(4.8, 9.5)], stroke);
            painter.line_segment([pt(3.3, 8.0), pt(6.3, 8.0)], stroke);
            painter.circle_filled(pt(10.5, 7.0), 0.9 * s, color);
            painter.circle_filled(pt(12.2, 9.0), 0.9 * s, color);
        }
        IconKind::Stream => {
            painter.rect_stroke(
                egui::Rect::from_min_max(pt(2.0, 4.0), pt(14.0, 12.5)),
                egui::Rounding::ZERO,
                stroke,
            );
            painter.line_segment([pt(5.5, 2.0), pt(8.0, 4.0)], stroke);
            painter.line_segment([pt(10.5, 2.0), pt(8.0, 4.0)], stroke);
        }
        IconKind::DropTarget => {
            painter.rect_stroke(
                egui::Rect::from_min_max(pt(2.5, 3.0), pt(13.5, 13.0)),
                egui::Rounding::ZERO,
                stroke,
            );
            painter.line_segment([pt(2.5, 6.5), pt(13.5, 6.5)], stroke);
            painter.line_segment([pt(8.0, 3.0), pt(8.0, 13.0)], stroke);
        }
        IconKind::Server => {
            painter.rect_stroke(
                egui::Rect::from_min_max(pt(2.5, 2.5), pt(13.5, 13.5)),
                egui::Rounding::ZERO,
                stroke,
            );
            painter.line_segment([pt(2.5, 6.2), pt(13.5, 6.2)], stroke);
            painter.line_segment([pt(2.5, 9.8), pt(13.5, 9.8)], stroke);
        }
        IconKind::Search => {
            painter.circle_stroke(pt(7.0, 7.0), 4.2 * s, stroke);
            painter.line_segment([pt(10.2, 10.2), pt(14.0, 14.0)], stroke);
        }
    }
}

fn format_uptime(seconds: u64) -> String {
    let days = seconds / 86400;
    let rem = seconds % 86400;
    let hours = rem / 3600;
    let mins = (rem % 3600) / 60;

    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{}д", days));
    }
    if hours > 0 || days > 0 {
        parts.push(format!("{}ч", hours));
    }
    parts.push(format!("{}м", mins));
    parts.join(" ")
}

fn load_first_font(candidates: &[PathBuf], tweak: egui::FontTweak) -> Option<egui::FontData> {
    for path in candidates {
        if let Ok(bytes) = fs::read(path) {
            return Some(egui::FontData::from_owned(bytes).tweak(tweak));
        }
    }
    None
}

fn system_font_candidates(names: &[&str]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(windows)]
    {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let fonts_dir = windir.join("Fonts");
        for name in names {
            paths.push(fonts_dir.join(name));
        }
    }
    #[cfg(not(windows))]
    {
        let dirs = [
            "/usr/share/fonts/truetype/noto",
            "/usr/share/fonts/truetype/dejavu",
            "/usr/share/fonts/TTF",
            "/usr/share/fonts/noto",
        ];
        for dir in dirs {
            for name in names {
                paths.push(Path::new(dir).join(name));
            }
        }
    }
    paths
}

fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    let ui_tweak = egui::FontTweak {
        baseline_offset_factor: -0.05,
        ..Default::default()
    };
    let symbol_tweak = egui::FontTweak {
        scale: 0.96,
        baseline_offset_factor: -0.05,
        ..Default::default()
    };

    let mut prop_chain = Vec::new();
    let mut semibold_chain = Vec::new();
    let mut mono_chain = Vec::new();

    if let Some(regular) = load_first_font(
        &system_font_candidates(&["segoeui.ttf", "tahoma.ttf", "NotoSans-Regular.ttf", "DejaVuSans.ttf"]),
        ui_tweak,
    ) {
        fonts.font_data.insert("SystemUI-Regular".to_owned(), regular);
        prop_chain.push("SystemUI-Regular".to_owned());
    }

    if let Some(semibold) = load_first_font(
        &system_font_candidates(&["seguisb.ttf", "segoeuib.ttf", "tahomabd.ttf", "NotoSans-SemiBold.ttf", "DejaVuSans-Bold.ttf"]),
        ui_tweak,
    ) {
        fonts.font_data.insert("SystemUI-Semibold".to_owned(), semibold);
        semibold_chain.push("SystemUI-Semibold".to_owned());
    } else if prop_chain.contains(&"SystemUI-Regular".to_owned()) {
        semibold_chain.push("SystemUI-Regular".to_owned());
    }

    if let Some(mono) = load_first_font(
        &system_font_candidates(&["consola.ttf", "JetBrainsMono-Regular.ttf", "DejaVuSansMono.ttf"]),
        Default::default(),
    ) {
        fonts.font_data.insert("SystemUI-Mono".to_owned(), mono);
        mono_chain.push("SystemUI-Mono".to_owned());
    }

    if let Some(symbols) = load_first_font(
        &system_font_candidates(&["seguisym.ttf", "NotoSansSymbols2-Regular.ttf", "DejaVuSans.ttf"]),
        symbol_tweak,
    ) {
        fonts.font_data.insert("SystemUI-Symbols".to_owned(), symbols);
        prop_chain.push("SystemUI-Symbols".to_owned());
        semibold_chain.push("SystemUI-Symbols".to_owned());
        mono_chain.push("SystemUI-Symbols".to_owned());
    }

    let existing_prop = fonts.families.get(&egui::FontFamily::Proportional).cloned().unwrap_or_default();
    let existing_mono = fonts.families.get(&egui::FontFamily::Monospace).cloned().unwrap_or_default();

    prop_chain.extend(existing_prop.iter().cloned());
    semibold_chain.extend(existing_prop);
    mono_chain.extend(existing_mono);

    fonts.families.insert(egui::FontFamily::Proportional, prop_chain);
    fonts.families.insert(semibold_family(), semibold_chain);
    fonts.families.insert(egui::FontFamily::Monospace, mono_chain);

    ctx.set_fonts(fonts);
}

fn configure_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = BG_PRIMARY;
    style.visuals.window_fill = BG_SECONDARY;
    style.visuals.extreme_bg_color = BG_PRIMARY;
    style.visuals.faint_bg_color = SURFACE;
    style.visuals.override_text_color = Some(TEXT_PRIMARY);
    style.visuals.window_rounding = egui::Rounding::ZERO;
    style.visuals.menu_rounding = egui::Rounding::ZERO;
    style.visuals.widgets.noninteractive.rounding = egui::Rounding::ZERO;
    style.visuals.widgets.inactive.rounding = egui::Rounding::ZERO;
    style.visuals.widgets.hovered.rounding = egui::Rounding::ZERO;
    style.visuals.widgets.active.rounding = egui::Rounding::ZERO;
    style.visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER_SUBTLE);

    style.text_styles = [
        (egui::TextStyle::Heading, egui::FontId::new(18.0, semibold_family())),
        (egui::TextStyle::Body, egui::FontId::new(13.5, egui::FontFamily::Proportional)),
        (egui::TextStyle::Monospace, egui::FontId::new(13.0, egui::FontFamily::Monospace)),
        (egui::TextStyle::Button, egui::FontId::new(13.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Small, egui::FontId::new(11.5, egui::FontFamily::Proportional)),
    ]
    .into();

    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    ctx.set_style(style);
}

fn main() -> eframe::Result<()> {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Twitch Drops Cluster — Worker Dashboard")
            .with_inner_size([960.0, 620.0])
            .with_min_inner_size([580.0, 420.0])
            .with_active(true),
        ..Default::default()
    };

    eframe::run_native(
        "Twitch Drops Cluster Dashboard",
        native_options,
        Box::new(|cc| {
            configure_fonts(&cc.egui_ctx);
            configure_style(&cc.egui_ctx);

            Box::new(TdcDashboardApp::default())
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_dashboard_symbols_and_cyrillic_have_non_empty_glyphs() {
        let ctx = egui::Context::default();
        configure_fonts(&ctx);
        configure_style(&ctx);
        let _ = ctx.run(Default::default(), |_| {});

        let sample = "•АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯабвгдеёжзийклмнопрстуфхцчшщъыьэюя";

        ctx.fonts(|fonts| {
            for family in [egui::FontFamily::Proportional, semibold_family(), egui::FontFamily::Monospace] {
                let font_id = egui::FontId::new(16.0, family.clone());
                for ch in sample.chars() {
                    assert!(
                        fonts.has_glyph(&font_id, ch),
                        "Missing glyph for {:?} (U+{:04X}) in family {:?}",
                        ch,
                        ch as u32,
                        family
                    );
                    let galley = fonts.layout_no_wrap(ch.to_string(), font_id.clone(), egui::Color32::WHITE);
                    let glyph = &galley.rows[0].glyphs[0];
                    assert!(
                        !glyph.uv_rect.is_nothing() && glyph.uv_rect.size.x > 0.0 && glyph.uv_rect.size.y > 0.0,
                        "Empty outline for {:?} (U+{:04X}) in family {:?}",
                        ch,
                        ch as u32,
                        family
                    );
                }
            }
        });
    }

    #[test]
    fn ui_renders_all_states_and_sizes_without_panic() {
        let ctx = egui::Context::default();
        configure_fonts(&ctx);
        configure_style(&ctx);

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let sizes = [
            egui::vec2(580.0, 420.0),
            egui::vec2(960.0, 620.0),
            egui::vec2(1280.0, 800.0),
        ];

        // 1. Connecting state (state == None)
        let mut app_connecting = TdcDashboardApp::default();
        app_connecting.last_read = SystemTime::now();
        for size in sizes {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| app_connecting.render_ui(ctx));
        }

        // 2. Online + Empty campaigns
        let mut app_empty = TdcDashboardApp {
            state: Some(WorkerStateFile {
                updated_at: now_secs,
                start_time: now_secs.saturating_sub(120),
                uptime_seconds: 120,
                node_name: "test-node".to_string(),
                master_url: "ws://127.0.0.1:8000/ws/workers".to_string(),
                master_connected: true,
                parent_pid: 1234,
                cpu_percent: 2.4,
                ram_used_mb: 14336.0,
                ram_total_mb: 32768.0,
                total_accounts: 0,
                max_containers: 1000,
                games: BTreeMap::new(),
            }),
            last_read: SystemTime::now(),
        };
        for size in sizes {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| app_empty.render_ui(ctx));
        }

        // 3. Offline + Active campaigns
        let mut games = BTreeMap::new();
        games.insert(
            "Escape from Tarkov".to_string(),
            GameStateInfo {
                order: 1,
                count: 42,
                active_count: 38,
                waiting_count: 4,
                is_active: true,
                streamers: vec!["pestily".to_string(), "lvndmark".to_string()],
                min_watched: 45,
                required_minutes: 60,
                left_minutes: 15,
                time_left: "15м".to_string(),
                drop_index: 2,
                drop_total: 4,
            },
        );
        let mut app_active = TdcDashboardApp {
            state: Some(WorkerStateFile {
                updated_at: now_secs.saturating_sub(30),
                start_time: now_secs.saturating_sub(3665),
                uptime_seconds: 3665,
                node_name: "eu-west-01".to_string(),
                master_url: "wss://master.example.com/ws/workers".to_string(),
                master_connected: false,
                parent_pid: 1234,
                cpu_percent: 12.5,
                ram_used_mb: 8192.0,
                ram_total_mb: 32768.0,
                total_accounts: 42,
                max_containers: 500,
                games,
            }),
            last_read: SystemTime::now(),
        };
        for size in sizes {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| app_active.render_ui(ctx));
        }
    }
}
