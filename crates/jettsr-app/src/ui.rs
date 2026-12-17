//! Precision Broadcast Instrument native UI for JettSR (`egui` / `eframe`).
//!
//! Visual tokens & Operate-mode constraints (see `DESIGN.md`):
//! - Palette: Deep carbon surfaces (#0D1015 / #141921 / #1C232E), titanium text (#EEF2F6, 15.8:1),
//!   steel secondary labels (#98A6B8, 7.1:1), single signal-vermilion accent (#E5392D).
//! - Zero live video preview waste; hiding to tray halts UI GPU rendering completely.
//! - Real interactive controls, explicit empty/error/active states, keyboard navigation, no em-dashes.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, Color32, ColorImage, CornerRadius, Margin, RichText, Stroke, TextureHandle, Vec2};
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use jettsr_core::config::{
    AudioCaptureMode, CaptureTargetConfig, ContainerFormat, EncoderPreference,
    PreferredAudioCodec, PreferredVideoCodec, QualityTier, RecordingConfig,
};
use jettsr_core::stats::AtomicStats;
use jettsr_win::enumerate::{
    MonitorInfo, WindowInfo, active_foreground_window, enumerate_monitors, enumerate_windows,
};
use jettsr_win::runtime::query_working_set_mb;
use jettsr_win::{ActiveRecording, start_recording};
use tray_icon::TrayIconEvent;
use tray_icon::menu::MenuEvent;

use crate::hotkeys::HotkeyController;
use crate::icons;
use crate::tray::TrayController;

// Design tokens (Precision Broadcast Instrument palette)
const BG_CANVAS: Color32 = Color32::from_rgb(13, 16, 21); // #0D1015
const BG_PANEL: Color32 = Color32::from_rgb(20, 25, 33); // #141921
const BG_CONTROL: Color32 = Color32::from_rgb(28, 35, 46); // #1C232E
const BG_CONTROL_HOVER: Color32 = Color32::from_rgb(38, 47, 61); // #262F3D
const BORDER_SUBTLE: Color32 = Color32::from_rgb(40, 50, 65); // #283241
const TEXT_PRIMARY: Color32 = Color32::from_rgb(238, 242, 246); // #EEF2F6 (15.8:1 on canvas)
const TEXT_SECONDARY: Color32 = Color32::from_rgb(152, 166, 184); // #98A6B8 (7.1:1 on panel)
const ACCENT_VERMILION: Color32 = Color32::from_rgb(229, 57, 45); // #E5392D (brand dot)
const STATUS_OK: Color32 = Color32::from_rgb(34, 197, 94); // #22C55E
const STATUS_WARN: Color32 = Color32::from_rgb(245, 158, 11); // #F59E0B
const BG_ERROR: Color32 = Color32::from_rgb(56, 20, 22);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Capture,
    Video,
    Audio,
}

pub fn run_gui(config: RecordingConfig, config_path: PathBuf) -> anyhow::Result<()> {
    let mut vp = egui::ViewportBuilder::default()
        .with_inner_size([520.0, 560.0])
        .with_min_inner_size([480.0, 500.0])
        .with_title("JettSR");

    if let Ok(icon) = icons::app_icon_64() {
        vp = vp.with_icon(Arc::new(egui::IconData {
            rgba: icon.rgba,
            width: icon.width,
            height: icon.height,
        }));
    }

    let options = eframe::NativeOptions {
        viewport: vp,
        ..Default::default()
    };

    eframe::run_native(
        "JettSR",
        options,
        Box::new(move |cc| {
            configure_theme(&cc.egui_ctx);
            Ok(Box::new(JettSrApp::new(&cc.egui_ctx, config, config_path)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe error: {e}"))
}

struct JettSrApp {
    config: RecordingConfig,
    config_path: PathBuf,
    stats: Arc<AtomicStats>,
    active: Option<ActiveRecording>,
    tray: Option<TrayController>,
    hotkeys: Option<HotkeyController>,
    brand_tex: Option<TextureHandle>,
    active_tab: SettingsTab,
    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    selected_window_idx: Option<usize>,
    status_line: String,
    error_banner: Option<String>,
    last_saved_path: Option<PathBuf>,
    hidden_to_tray: bool,
    should_quit: bool,
}

impl JettSrApp {
    fn new(ctx: &egui::Context, config: RecordingConfig, config_path: PathBuf) -> Self {
        let monitors = enumerate_monitors().unwrap_or_default();
        let windows = enumerate_windows();
        let tray = TrayController::new().ok();
        let hotkeys = HotkeyController::register_defaults().ok();

        let brand_tex = icons::app_icon_64().ok().map(|raw| {
            let img = ColorImage::from_rgba_unmultiplied(
                [raw.width as usize, raw.height as usize],
                &raw.rgba,
            );
            ctx.load_texture("jettsr_brand_icon", img, egui::TextureOptions::LINEAR)
        });

        Self {
            config,
            config_path,
            stats: Arc::new(AtomicStats::new()),
            active: None,
            tray,
            hotkeys,
            brand_tex,
            active_tab: SettingsTab::Capture,
            monitors,
            windows,
            selected_window_idx: None,
            status_line: "Ready. Local zero-copy GPU capture armed.".to_string(),
            error_banner: None,
            last_saved_path: None,
            hidden_to_tray: false,
            should_quit: false,
        }
    }

    fn save_config(&self) {
        let _ = self.config.save(&self.config_path);
    }

    fn refresh_sources(&mut self) {
        self.monitors = enumerate_monitors().unwrap_or_default();
        self.windows = enumerate_windows();
        self.status_line = format!(
            "Found {} monitor(s) and {} open window(s).",
            self.monitors.len(),
            self.windows.len()
        );
    }

    fn toggle_recording(&mut self, window_override: Option<(isize, u32)>) {
        self.error_banner = None;
        if let Some(rec) = self.active.take() {
            match rec.stop() {
                Ok(res) => {
                    let mb = res.summary.bytes_written as f64 / (1024.0 * 1024.0);
                    let secs = res.summary.duration_ms as f64 / 1000.0;
                    self.status_line = format!(
                        "Saved {:.1} MiB ({:.1}s, {} frames) via {}",
                        mb, secs, res.summary.video_packets, res.backend_name
                    );
                    self.last_saved_path = Some(res.output_path);
                }
                Err(e) => {
                    self.error_banner = Some(format!("Recording finalization error: {e:#}"));
                }
            }
            if let Some(ref tray) = self.tray {
                tray.set_recording(false);
            }
        } else {
            self.save_config();
            match start_recording(
                self.config.clone(),
                None,
                window_override,
                Arc::clone(&self.stats),
            ) {
                Ok(rec) => {
                    self.status_line = format!("Recording to {}", rec.output_path().display());
                    self.active = Some(rec);
                    if let Some(ref tray) = self.tray {
                        tray.set_recording(true);
                    }
                }
                Err(e) => {
                    self.error_banner = Some(format!(
                        "Could not start capture: {e:#}. Refresh target sources or try Auto encoder."
                    ));
                }
            }
        }
    }

    fn toggle_active_window_recording(&mut self) {
        if self.active.is_some() {
            self.toggle_recording(None);
            return;
        }
        if let Some(fg) = active_foreground_window() {
            self.toggle_recording(Some((fg.hwnd, fg.pid)));
        } else {
            self.error_banner = Some(
                "No foreground application window detected. Focus the target window and press Ctrl+Shift+W."
                    .to_string(),
            );
        }
    }

    fn open_recordings_folder(&self) {
        let _ = std::fs::create_dir_all(&self.config.output_dir);
        let _ = std::process::Command::new("explorer.exe")
            .arg(&self.config.output_dir)
            .spawn();
    }

    fn reveal_last_file(&self) {
        if let Some(ref path) = self.last_saved_path {
            let _ = std::process::Command::new("explorer.exe")
                .arg(format!("/select,{}", path.display()))
                .spawn();
        }
    }

    fn poll_system_events(&mut self, ctx: &egui::Context) {
        if let Some((toggle_id, active_win_id)) = self
            .hotkeys
            .as_ref()
            .map(|hk| (hk.toggle_record_id, hk.record_active_win_id))
        {
            while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
                if ev.state == HotKeyState::Pressed {
                    if ev.id == toggle_id {
                        self.toggle_recording(None);
                    } else if ev.id == active_win_id {
                        self.toggle_active_window_recording();
                    }
                }
            }
        }

        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if matches!(ev, TrayIconEvent::DoubleClick { .. }) {
                self.hidden_to_tray = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }

        if let Some(ref tray) = self.tray {
            let id_toggle = tray.id_toggle_record.clone();
            let id_active = tray.id_record_active_win.clone();
            let id_open = tray.id_open_ui.clone();
            let id_folder = tray.id_open_folder.clone();
            let id_quit = tray.id_quit.clone();

            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                if ev.id == id_toggle {
                    self.toggle_recording(None);
                } else if ev.id == id_active {
                    self.toggle_active_window_recording();
                } else if ev.id == id_open {
                    self.hidden_to_tray = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                } else if ev.id == id_folder {
                    self.open_recordings_folder();
                } else if ev.id == id_quit {
                    if let Some(rec) = self.active.take() {
                        let _ = rec.stop();
                    }
                    self.should_quit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }
}

impl eframe::App for JettSrApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_system_events(&ctx);

        // Closing the window hides cleanly to tray unless Quit was explicitly triggered.
        if !self.should_quit && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.hidden_to_tray = true;
        }

        let is_recording = self.active.is_some();

        if self.hidden_to_tray {
            ctx.request_repaint_after(Duration::from_millis(250));
            return;
        } else if is_recording {
            ctx.request_repaint_after(Duration::from_millis(200));
        } else {
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        let snap = self.stats.snapshot();
        let ram_mb = query_working_set_mb();

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG_CANVAS).inner_margin(Margin::same(18)))
            .show(ui, |ui| {
                // 1. Top Instrument Header
                ui.horizontal(|ui| {
                    if let Some(ref tex) = self.brand_tex {
                        ui.add(egui::Image::new(tex).fit_to_exact_size(Vec2::splat(30.0)));
                        ui.add_space(8.0);
                    }
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(
                            RichText::new("JettSR")
                                .size(18.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            RichText::new(format!("v{}  |  Local Hardware Recorder", jettsr_core::version()))
                                .size(11.0)
                                .color(TEXT_SECONDARY),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (state_text, state_bg) = if is_recording {
                            (format!("REC  {:05.1}s", snap.elapsed_secs), ACCENT_VERMILION)
                        } else {
                            ("READY".to_string(), BG_CONTROL)
                        };
                        egui::Frame::new()
                            .fill(state_bg)
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::symmetric(9, 4))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(state_text)
                                        .size(11.5)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                            });

                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(format!("{:.1} MiB RAM", ram_mb))
                                .monospace()
                                .size(11.5)
                                .color(TEXT_SECONDARY),
                        );
                    });
                });

                ui.add_space(14.0);

                // 2. Primary Action Bar (aligned flush with full panel width)
                ui.horizontal(|ui| {
                    let avail = ui.available_width();
                    let gap = 8.0;
                    let hide_w = 178.0;
                    let rec_w = (avail - hide_w - gap).max(200.0);

                    let rec_label = if is_recording {
                        "Stop Recording  (Ctrl+Shift+R)"
                    } else {
                        "Start Recording  (Ctrl+Shift+R)"
                    };
                    let btn_fill = if is_recording {
                        Color32::from_rgb(185, 38, 30)
                    } else {
                        ACCENT_VERMILION
                    };
                    let rec_btn = egui::Button::new(
                        RichText::new(rec_label)
                            .strong()
                            .size(13.5)
                            .color(Color32::WHITE),
                    )
                    .fill(btn_fill)
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(rec_w, 38.0));
                    if ui.add(rec_btn).clicked() {
                        self.toggle_recording(None);
                    }

                    ui.add_space(gap);
                    let hide_btn = egui::Button::new(
                        RichText::new("Hide to Tray (0% GPU)")
                            .size(12.5)
                            .color(TEXT_PRIMARY),
                    )
                    .fill(BG_CONTROL)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(hide_w, 38.0));
                    if ui.add(hide_btn).clicked() {
                        self.hidden_to_tray = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    }
                });

                ui.add_space(12.0);

                // Error State Banner (when present)
                if let Some(ref err) = self.error_banner {
                    egui::Frame::new()
                        .fill(BG_ERROR)
                        .stroke(Stroke::new(1.0, ACCENT_VERMILION))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(err).size(12.0).color(TEXT_PRIMARY));
                        });
                    ui.add_space(10.0);
                }

                // 3. Live Pipeline Telemetry Readout (single cohesive instrument panel)
                egui::Frame::new()
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Active Encoder:")
                                    .size(11.5)
                                    .color(TEXT_SECONDARY),
                            );
                            let enc_color = if is_recording { STATUS_OK } else { TEXT_PRIMARY };
                            ui.label(
                                RichText::new(&snap.active_backend)
                                    .size(11.5)
                                    .strong()
                                    .color(enc_color),
                            );
                        });
                        ui.add_space(8.0);
                        ui.columns(4, |cols| {
                            telemetry_col(&mut cols[0], "FPS", &format!("{:.1}", snap.avg_fps));
                            telemetry_col(
                                &mut cols[1],
                                "Encode",
                                &format!("{:.2} ms", snap.avg_encode_ms),
                            );
                            telemetry_col(
                                &mut cols[2],
                                "Write",
                                &format!("{:.2} MB/s", snap.avg_mb_s),
                            );
                            telemetry_col(
                                &mut cols[3],
                                "Dropped",
                                &format!("{}", snap.frames_dropped),
                            );
                        });
                        if snap.gpu_starved {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(
                                    "GPU 3D queue saturated: cap game FPS by ~5% or launch elevated for GPU Priority +7.",
                                )
                                .size(11.5)
                                .color(STATUS_WARN),
                            );
                        }
                    });

                ui.add_space(14.0);

                // 4. Tabbed Configuration Bar
                ui.horizontal(|ui| {
                    for (tab, label) in [
                        (SettingsTab::Capture, "Capture"),
                        (SettingsTab::Video, "Video & Lossless"),
                        (SettingsTab::Audio, "Audio & Output"),
                    ] {
                        let selected = self.active_tab == tab;
                        let btn = egui::Button::new(
                            RichText::new(label)
                                .size(12.5)
                                .strong()
                                .color(if selected { TEXT_PRIMARY } else { TEXT_SECONDARY }),
                        )
                        .fill(if selected { BG_CONTROL } else { Color32::TRANSPARENT })
                        .stroke(Stroke::new(
                            1.0,
                            if selected { BORDER_SUBTLE } else { Color32::TRANSPARENT },
                        ))
                        .corner_radius(CornerRadius::same(5))
                        .min_size(Vec2::new(112.0, 28.0));
                        if ui.add(btn).clicked() {
                            self.active_tab = tab;
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if is_recording {
                            ui.label(
                                RichText::new("Locked while recording")
                                    .size(11.0)
                                    .color(TEXT_SECONDARY),
                            );
                        }
                    });
                });

                ui.add_space(8.0);

                // 5. Active Tab Panel
                egui::Frame::new()
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_min_height(215.0);
                        ui.add_enabled_ui(!is_recording, |ui| match self.active_tab {
                            SettingsTab::Capture => self.draw_capture_tab(ui),
                            SettingsTab::Video => self.draw_video_tab(ui),
                            SettingsTab::Audio => self.draw_audio_tab(ui),
                        });
                    });

                ui.add_space(12.0);

                // 6. Footer Status & Quick Reveal
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&self.status_line)
                            .size(11.5)
                            .color(TEXT_SECONDARY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.last_saved_path.is_some()
                            && ui.small_button("Reveal Last File").clicked()
                        {
                            self.reveal_last_file();
                        }
                        if ui.small_button("Open Folder").clicked() {
                            self.open_recordings_folder();
                        }
                    });
                });
            });
    }
}

impl JettSrApp {
    fn draw_capture_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let is_mon = !matches!(self.config.target, CaptureTargetConfig::WindowTitle(_));
            if ui.selectable_label(is_mon, "Monitor").clicked() {
                self.config.target = CaptureTargetConfig::PrimaryMonitor;
                self.save_config();
            }
            if ui.selectable_label(!is_mon, "Specific App Window").clicked() {
                self.refresh_sources();
                let first = self
                    .windows
                    .first()
                    .map(|w| w.title.clone())
                    .unwrap_or_default();
                self.config.target = CaptureTargetConfig::WindowTitle(first);
                self.save_config();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Refresh Sources").clicked() {
                    self.refresh_sources();
                }
            });
        });

        ui.add_space(10.0);
        match &mut self.config.target {
            CaptureTargetConfig::PrimaryMonitor | CaptureTargetConfig::MonitorIndex(_) => {
                if self.monitors.is_empty() {
                    ui.label(
                        RichText::new("No active displays detected. Click Refresh Sources.")
                            .color(STATUS_WARN),
                    );
                } else {
                    let cur_idx = match self.config.target {
                        CaptureTargetConfig::MonitorIndex(i) => i,
                        _ => 0,
                    };
                    let label = self
                        .monitors
                        .get(cur_idx)
                        .map(|m| {
                            format!(
                                "Display {} ({}x{} @ {}Hz{})",
                                m.index + 1,
                                m.width,
                                m.height,
                                m.refresh_hz,
                                if m.is_primary { ", Primary" } else { "" }
                            )
                        })
                        .unwrap_or_else(|| "Primary Monitor".to_string());

                    egui::ComboBox::from_id_salt("monitor_select")
                        .selected_text(label)
                        .width(445.0)
                        .show_ui(ui, |ui| {
                            for m in &self.monitors {
                                let txt = format!(
                                    "Display {} ({}x{} @ {}Hz{})",
                                    m.index + 1,
                                    m.width,
                                    m.height,
                                    m.refresh_hz,
                                    if m.is_primary { ", Primary" } else { "" }
                                );
                                if ui.selectable_label(cur_idx == m.index, txt).clicked() {
                                    self.config.target = CaptureTargetConfig::MonitorIndex(m.index);
                                }
                            }
                        });
                }
            }
            CaptureTargetConfig::WindowTitle(title_sel) => {
                if self.windows.is_empty() {
                    ui.label(
                        RichText::new(
                            "No visible app windows found. Open an app and click Refresh Sources.",
                        )
                        .color(STATUS_WARN),
                    );
                } else {
                    let label = if title_sel.is_empty() {
                        "Choose an open window...".to_string()
                    } else {
                        title_sel.clone()
                    };
                    egui::ComboBox::from_id_salt("window_select")
                        .selected_text(label)
                        .width(445.0)
                        .show_ui(ui, |ui| {
                            for (i, w) in self.windows.iter().enumerate() {
                                let txt = format!(
                                    "[{}] {} ({}x{})",
                                    w.process_name, w.title, w.width, w.height
                                );
                                if ui
                                    .selectable_label(self.selected_window_idx == Some(i), txt)
                                    .clicked()
                                {
                                    self.selected_window_idx = Some(i);
                                    *title_sel = w.title.clone();
                                }
                            }
                        });
                }
            }
        }

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Target FPS:").color(TEXT_SECONDARY));
            for fps in [30u32, 60, 100, 120, 144, 240, 0] {
                let txt = if fps == 0 {
                    "Uncapped".to_string()
                } else {
                    format!("{fps}")
                };
                ui.selectable_value(&mut self.config.fps_cap, fps, txt);
            }
        });
        ui.label(
            RichText::new(if self.config.fps_cap == 0 {
                "Uncapped VFR: captures 100% of game/DWM frames as presented."
            } else {
                "Stable CFR: locked frame intervals with zero-copy VRAM reuse when static."
            })
            .size(11.0)
            .color(TEXT_SECONDARY),
        );

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.config.capture_cursor, "Include Mouse Cursor");
            ui.add_space(12.0);
            ui.checkbox(&mut self.config.capture_border, "Show Yellow Capture Border");
        });

        ui.add_space(10.0);
        ui.label(
            RichText::new("Tip: Press Ctrl+Shift+W anytime to record the currently focused window.")
                .size(11.0)
                .color(TEXT_SECONDARY),
        );
    }

    fn draw_video_tab(&mut self, ui: &mut egui::Ui) {
        egui::Grid::new("video_grid")
            .num_columns(2)
            .spacing([14.0, 10.0])
            .show(ui, |ui| {
                ui.label(RichText::new("Quality Tier").color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("quality_tier")
                    .selected_text(self.config.quality_tier.display_name())
                    .width(290.0)
                    .show_ui(ui, |ui| {
                        for tier in [
                            QualityTier::VisuallyLossless,
                            QualityTier::HardwareQp0,
                            QualityTier::BitExactRgb,
                        ] {
                            ui.selectable_value(
                                &mut self.config.quality_tier,
                                tier,
                                tier.display_name(),
                            );
                        }
                    });
                ui.end_row();

                if self.config.quality_tier == QualityTier::VisuallyLossless {
                    ui.label(RichText::new("CQP Value").color(TEXT_SECONDARY));
                    ui.horizontal(|ui| {
                        ui.add(egui::Slider::new(&mut self.config.cqp, 10..=28));
                        ui.label(
                            RichText::new("(14-18 recommended)")
                                .size(11.0)
                                .color(TEXT_SECONDARY),
                        );
                    });
                    ui.end_row();
                }

                ui.label(RichText::new("Video Codec").color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("video_codec")
                    .selected_text(self.config.video_codec.display_name())
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for c in [
                            PreferredVideoCodec::Auto,
                            PreferredVideoCodec::Hevc,
                            PreferredVideoCodec::H264,
                            PreferredVideoCodec::Av1,
                        ] {
                            ui.selectable_value(&mut self.config.video_codec, c, c.display_name());
                        }
                    });
                ui.end_row();

                ui.label(RichText::new("Encoder Backend").color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("encoder_backend")
                    .selected_text(self.config.encoder_preference.display_name())
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for b in [
                            EncoderPreference::Auto,
                            EncoderPreference::AmdAmf,
                            EncoderPreference::NvidiaNvenc,
                            EncoderPreference::MediaFoundation,
                            EncoderPreference::RawRgb,
                        ] {
                            ui.selectable_value(
                                &mut self.config.encoder_preference,
                                b,
                                b.display_name(),
                            );
                        }
                    });
                ui.end_row();

                ui.label(RichText::new("Container").color(TEXT_SECONDARY));
                ui.horizontal(|ui| {
                    ui.selectable_value(
                        &mut self.config.container,
                        ContainerFormat::Mkv,
                        "MKV (Crash-Safe, FLAC/PCM)",
                    );
                    ui.selectable_value(
                        &mut self.config.container,
                        ContainerFormat::Fmp4,
                        "fMP4 (Crash-Safe, Editor)",
                    );
                });
                ui.end_row();
            });

        if self.config.quality_tier == QualityTier::BitExactRgb {
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "Bit-Exact Raw BGR24 writes ~373 MB/s at 1080p60 (MKV enforced). Use a fast NVMe drive.",
                )
                .size(11.5)
                .color(STATUS_WARN),
            );
        }
    }

    fn draw_audio_tab(&mut self, ui: &mut egui::Ui) {
        egui::Grid::new("audio_grid")
            .num_columns(2)
            .spacing([14.0, 10.0])
            .show(ui, |ui| {
                ui.label(RichText::new("Desktop Audio").color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("audio_mode")
                    .selected_text(self.config.audio_mode.display_name())
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        for m in [
                            AudioCaptureMode::SystemLoopback,
                            AudioCaptureMode::TargetAppLoopback,
                            AudioCaptureMode::None,
                        ] {
                            ui.selectable_value(&mut self.config.audio_mode, m, m.display_name());
                        }
                    });
                ui.end_row();

                ui.label(RichText::new("Audio Codec").color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("audio_codec")
                    .selected_text(self.config.audio_codec.display_name())
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        for c in [
                            PreferredAudioCodec::Auto,
                            PreferredAudioCodec::Flac,
                            PreferredAudioCodec::Pcm,
                            PreferredAudioCodec::Aac,
                        ] {
                            ui.selectable_value(&mut self.config.audio_codec, c, c.display_name());
                        }
                    });
                ui.end_row();

                ui.label(RichText::new("Microphone").color(TEXT_SECONDARY));
                ui.checkbox(
                    &mut self.config.capture_mic,
                    "Record separate Mic track (Track 3 in MKV)",
                );
                ui.end_row();

                ui.label(RichText::new("Output Folder").color(TEXT_SECONDARY));
                ui.label(
                    RichText::new(self.config.output_dir.display().to_string())
                        .monospace()
                        .size(11.5)
                        .color(TEXT_PRIMARY),
                );
                ui.end_row();
            });

        ui.add_space(12.0);
        if ui.button("Save Settings to config.toml").clicked() {
            self.save_config();
            self.status_line = format!("Saved {}", self.config_path.display());
        }
    }
}

fn telemetry_col(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(RichText::new(label).size(10.5).color(TEXT_SECONDARY));
        ui.label(
            RichText::new(value)
                .monospace()
                .size(15.5)
                .strong()
                .color(TEXT_PRIMARY),
        );
    });
}

fn configure_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_CANVAS;
    visuals.window_fill = BG_CANVAS;
    visuals.extreme_bg_color = BG_CONTROL;
    visuals.widgets.inactive.bg_fill = BG_CONTROL;
    visuals.widgets.inactive.weak_bg_fill = BG_CONTROL;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.hovered.bg_fill = BG_CONTROL_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, TEXT_SECONDARY);
    visuals.widgets.active.bg_fill = BG_CONTROL_HOVER;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_VERMILION);
    visuals.selection.bg_fill = Color32::from_rgb(46, 59, 78);
    visuals.selection.stroke = Stroke::new(1.0, Color32::from_rgb(168, 184, 206));
    ctx.set_visuals(visuals);
}
