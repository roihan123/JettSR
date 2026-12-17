//! Precision Broadcast Instrument native UI for JettSR (`egui` / `eframe`).
//!
//! Visual tokens & Operate-mode constraints (see `DESIGN.md`):
//! - Carbon surfaces (#0D1015 / #141921 / #1C232E), titanium text (#EEF2F6 / #98A6B8),
//!   single signal-vermilion accent (#E5392D) strictly for recording state.
//! - Main surface kept free of explanatory filler; keybinds, setting explanations, and AI/CLI
//!   setup live in the dedicated `?` help view (F1 / Escape).
//! - Hiding to tray halts UI rendering completely (0% UI GPU while gaming).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, Key, Margin, RichText, Stroke, TextureHandle, Vec2,
};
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

use crate::cli::{
    StartInfoJson, apply_record_request, build_status_json, build_stop_summary, mcp_config_json,
};
use crate::hotkeys::HotkeyController;
use crate::icons;
use crate::ipc::{IpcCommand, IpcResponse, IpcServerHandle, spawn_ipc_server};
use crate::tray::TrayController;

// Design tokens (Precision Broadcast Instrument palette)
const BG_CANVAS: Color32 = Color32::from_rgb(13, 16, 21); // #0D1015
const BG_PANEL: Color32 = Color32::from_rgb(20, 25, 33); // #141921
const BG_CONTROL: Color32 = Color32::from_rgb(28, 35, 46); // #1C232E
const BG_CONTROL_HOVER: Color32 = Color32::from_rgb(38, 47, 61); // #262F3D
const BORDER_SUBTLE: Color32 = Color32::from_rgb(40, 50, 65); // #283241
const TEXT_PRIMARY: Color32 = Color32::from_rgb(238, 242, 246); // #EEF2F6 (15.8:1 on canvas)
const TEXT_SECONDARY: Color32 = Color32::from_rgb(152, 166, 184); // #98A6B8 (7.1:1 on panel)
const ACCENT_VERMILION: Color32 = Color32::from_rgb(229, 57, 45); // #E5392D
const STATUS_OK: Color32 = Color32::from_rgb(34, 197, 94); // #22C55E
const STATUS_WARN: Color32 = Color32::from_rgb(245, 158, 11); // #F59E0B
const BG_ERROR: Color32 = Color32::from_rgb(56, 20, 22);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Capture,
    Video,
    Audio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelpTab {
    Shortcuts,
    Guide,
    AiCli,
}

pub fn run_gui(config: RecordingConfig, config_path: PathBuf) -> anyhow::Result<()> {
    let mut vp = egui::ViewportBuilder::default()
        .with_inner_size([500.0, 518.0])
        .with_min_inner_size([468.0, 496.0])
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
    ipc_server: Option<IpcServerHandle>,
    brand_tex: Option<TextureHandle>,
    active_tab: SettingsTab,
    show_help: bool,
    help_tab: HelpTab,
    mcp_snippet: String,
    copied_mcp_until: Option<Instant>,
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
        let ipc_server = if config.allow_ai_cli_control {
            let wake_ctx = ctx.clone();
            Some(spawn_ipc_server(Some(Box::new(move || {
                wake_ctx.request_repaint();
            }))))
        } else {
            None
        };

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
            ipc_server,
            brand_tex,
            active_tab: SettingsTab::Capture,
            show_help: false,
            help_tab: HelpTab::Shortcuts,
            mcp_snippet: mcp_config_json(),
            copied_mcp_until: None,
            monitors,
            windows,
            selected_window_idx: None,
            status_line: "Ready".to_string(),
            error_banner: None,
            last_saved_path: None,
            hidden_to_tray: false,
            should_quit: false,
        }
    }

    fn save_config(&self) {
        let _ = self.config.save(&self.config_path);
    }

    fn set_ai_cli_control(&mut self, enabled: bool, ctx: &egui::Context) {
        self.config.allow_ai_cli_control = enabled;
        self.save_config();
        if enabled {
            if self.ipc_server.is_none() {
                let wake_ctx = ctx.clone();
                self.ipc_server = Some(spawn_ipc_server(Some(Box::new(move || {
                    wake_ctx.request_repaint();
                }))));
            }
            self.status_line = "AI & CLI control enabled".to_string();
        } else {
            self.ipc_server = None;
            self.status_line = "AI & CLI control disabled".to_string();
        }
    }

    fn refresh_sources(&mut self) {
        self.monitors = enumerate_monitors().unwrap_or_default();
        self.windows = enumerate_windows();
        self.status_line = format!(
            "{} display(s), {} window(s)",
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
                        "Saved {:.1} MiB ({:.1}s, {} frames)",
                        mb, secs, res.summary.video_packets
                    );
                    self.last_saved_path = Some(res.output_path);
                }
                Err(e) => {
                    self.error_banner = Some(format!("Finalize failed: {e:#}"));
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
                    let name = rec
                        .output_path()
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("recording");
                    self.status_line = format!("Recording {name}");
                    self.active = Some(rec);
                    if let Some(ref tray) = self.tray {
                        tray.set_recording(true);
                    }
                }
                Err(e) => {
                    self.error_banner = Some(format!(
                        "Capture failed: {e:#}. Refresh sources or switch Encoder to Auto."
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
                "No focused window found. Click the target app and press Ctrl+Shift+W.".to_string(),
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
        let incoming: Vec<_> = self
            .ipc_server
            .as_ref()
            .map(|srv| srv.rx.try_iter().collect())
            .unwrap_or_default();

        for inc in incoming {
            match inc.command {
                IpcCommand::Start { request } => {
                    let reply = if self.active.is_some() {
                        IpcResponse::Error {
                            message: "already recording".into(),
                        }
                    } else {
                        match apply_record_request(&self.config, &request).and_then(
                            |(cfg, out, ov)| {
                                let fps_cap = cfg.fps_cap;
                                let container = cfg.effective_container().extension().to_string();
                                let rec = start_recording(cfg, out, ov, Arc::clone(&self.stats))?;
                                Ok((rec, fps_cap, container))
                            },
                        ) {
                            Ok((rec, fps_cap, container)) => {
                                let info = StartInfoJson {
                                    recording: true,
                                    output_path: rec.output_path().display().to_string(),
                                    fps_cap,
                                    container,
                                };
                                let name = rec
                                    .output_path()
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("recording");
                                self.error_banner = None;
                                self.status_line = format!("Recording {name}");
                                self.active = Some(rec);
                                if let Some(ref tray) = self.tray {
                                    tray.set_recording(true);
                                }
                                IpcResponse::Started { data: info }
                            }
                            Err(e) => IpcResponse::Error {
                                message: format!("{e:#}"),
                            },
                        }
                    };
                    let _ = inc.reply.send(reply);
                }
                IpcCommand::Stop => {
                    let reply = if let Some(rec) = self.active.take() {
                        if let Some(ref tray) = self.tray {
                            tray.set_recording(false);
                        }
                        match rec.stop() {
                            Ok(res) => {
                                let snap = self.stats.snapshot();
                                let summary = build_stop_summary(&res, &snap);
                                self.status_line = format!(
                                    "Saved {:.1} MiB ({:.1}s, {} frames)",
                                    summary.file_size_mb,
                                    summary.duration_secs,
                                    summary.video_packets
                                );
                                self.last_saved_path = Some(res.output_path);
                                IpcResponse::Stopped { data: summary }
                            }
                            Err(e) => IpcResponse::Error {
                                message: format!("{e:#}"),
                            },
                        }
                    } else {
                        IpcResponse::Error {
                            message: "no active recording to stop".into(),
                        }
                    };
                    let _ = inc.reply.send(reply);
                }
                IpcCommand::Status => {
                    let snap = self.stats.snapshot();
                    let st = build_status_json(
                        self.active.is_some(),
                        &snap,
                        self.active.as_ref().map(|r| r.output_path().as_path()),
                        self.last_saved_path.as_deref(),
                    );
                    let _ = inc.reply.send(IpcResponse::Status { data: st });
                }
                IpcCommand::Quit => {
                    if let Some(rec) = self.active.take() {
                        let _ = rec.stop();
                    }
                    let _ = inc.reply.send(IpcResponse::Quitting);
                    self.should_quit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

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

        // Keyboard shortcuts inside window: F1 toggles Help, Escape closes Help, 1/2/3 switches help tabs.
        if ctx.input(|i| i.key_pressed(Key::F1)) {
            self.show_help = !self.show_help;
        } else if self.show_help {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.show_help = false;
            } else if ctx.input(|i| i.key_pressed(Key::Num1)) {
                self.help_tab = HelpTab::Shortcuts;
            } else if ctx.input(|i| i.key_pressed(Key::Num2)) {
                self.help_tab = HelpTab::Guide;
            } else if ctx.input(|i| i.key_pressed(Key::Num3)) {
                self.help_tab = HelpTab::AiCli;
            }
        }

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
            .frame(egui::Frame::new().fill(BG_CANVAS).inner_margin(Margin::same(16)))
            .show(ui, |ui| {
                // 1. Instrument Header
                ui.horizontal(|ui| {
                    if let Some(ref tex) = self.brand_tex {
                        ui.add(egui::Image::new(tex).fit_to_exact_size(Vec2::splat(28.0)));
                        ui.add_space(8.0);
                    }
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(
                            RichText::new("JettSR")
                                .size(17.5)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            RichText::new(format!("v{}", jettsr_core::version()))
                                .size(11.0)
                                .color(TEXT_SECONDARY),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let help_btn = egui::Button::new(
                            RichText::new("?")
                                .size(13.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        )
                        .fill(if self.show_help {
                            Color32::from_rgb(46, 59, 78)
                        } else {
                            BG_CONTROL
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if self.show_help {
                                TEXT_SECONDARY
                            } else {
                                BORDER_SUBTLE
                            },
                        ))
                        .corner_radius(CornerRadius::same(5))
                        .min_size(Vec2::new(26.0, 26.0));
                        if ui
                            .add(help_btn)
                            .on_hover_text("Help, keybinds & AI setup (F1)")
                            .clicked()
                        {
                            self.show_help = !self.show_help;
                        }

                        if self.config.allow_ai_cli_control {
                            ui.add_space(6.0);
                            let ai_btn = egui::Button::new(
                                RichText::new("AI")
                                    .size(10.5)
                                    .strong()
                                    .color(STATUS_OK),
                            )
                            .fill(Color32::from_rgb(18, 42, 30))
                            .stroke(Stroke::new(1.0, Color32::from_rgb(34, 120, 68)))
                            .corner_radius(CornerRadius::same(4))
                            .min_size(Vec2::new(28.0, 24.0));
                            if ui
                                .add(ai_btn)
                                .on_hover_text("AI & CLI control is ON (click to manage)")
                                .clicked()
                            {
                                self.show_help = true;
                                self.help_tab = HelpTab::AiCli;
                            }
                        }

                        ui.add_space(6.0);
                        let (state_text, state_bg) = if is_recording {
                            (format!("REC {:05.1}s", snap.elapsed_secs), ACCENT_VERMILION)
                        } else {
                            ("READY".to_string(), BG_CONTROL)
                        };
                        egui::Frame::new()
                            .fill(state_bg)
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(state_text)
                                        .size(11.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                            });

                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!("{:.1} MiB", ram_mb))
                                .monospace()
                                .size(11.0)
                                .color(TEXT_SECONDARY),
                        );
                    });
                });

                ui.add_space(12.0);

                if self.show_help {
                    self.draw_help_view(ui, &ctx);
                    return;
                }

                // 2. Primary Action Bar (pixel-flush with telemetry and settings panels)
                ui.horizontal(|ui| {
                    let avail = ui.available_width();
                    let spacing = ui.spacing().item_spacing.x;
                    let hide_w = 112.0;
                    let rec_w = (avail - hide_w - spacing).max(200.0);

                    let rec_label = if is_recording {
                        "Stop Recording"
                    } else {
                        "Start Recording"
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
                    .min_size(Vec2::new(rec_w, 36.0));
                    if ui.add(rec_btn).clicked() {
                        self.toggle_recording(None);
                    }

                    let hide_btn = egui::Button::new(
                        RichText::new("Hide to Tray")
                            .size(12.5)
                            .color(TEXT_PRIMARY),
                    )
                    .fill(BG_CONTROL)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(hide_w, 36.0));
                    if ui.add(hide_btn).clicked() {
                        self.hidden_to_tray = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    }
                });

                ui.add_space(10.0);

                // Error Banner
                if let Some(ref err) = self.error_banner {
                    egui::Frame::new()
                        .fill(BG_ERROR)
                        .stroke(Stroke::new(1.0, ACCENT_VERMILION))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.label(RichText::new(err).size(11.5).color(TEXT_PRIMARY));
                        });
                    ui.add_space(10.0);
                }

                // 3. Telemetry Panel
                egui::Frame::new()
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Encoder:")
                                    .size(11.0)
                                    .color(TEXT_SECONDARY),
                            );
                            let enc_color = if is_recording { STATUS_OK } else { TEXT_PRIMARY };
                            ui.label(
                                RichText::new(&snap.active_backend)
                                    .size(11.0)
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
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(
                                    "GPU saturated: lower game FPS cap or run as Administrator.",
                                )
                                .size(11.0)
                                .color(STATUS_WARN),
                            );
                        }
                    });

                ui.add_space(12.0);

                // 4. Settings Tabs
                ui.horizontal(|ui| {
                    for (tab, label) in [
                        (SettingsTab::Capture, "Capture"),
                        (SettingsTab::Video, "Video"),
                        (SettingsTab::Audio, "Audio"),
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
                        .min_size(Vec2::new(82.0, 28.0));
                        if ui.add(btn).clicked() {
                            self.active_tab = tab;
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if is_recording {
                            ui.label(
                                RichText::new("Locked")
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
                        ui.set_min_height(156.0);
                        ui.add_enabled_ui(!is_recording, |ui| match self.active_tab {
                            SettingsTab::Capture => self.draw_capture_tab(ui),
                            SettingsTab::Video => self.draw_video_tab(ui),
                            SettingsTab::Audio => self.draw_audio_tab(ui),
                        });
                    });

                ui.add_space(10.0);

                // 6. Footer
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&self.status_line)
                            .size(11.5)
                            .color(TEXT_SECONDARY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.last_saved_path.is_some()
                            && ui.small_button("Reveal File").clicked()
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
            if ui.selectable_label(!is_mon, "Window").clicked() {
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
                if ui.button("Refresh").clicked() {
                    self.refresh_sources();
                }
            });
        });

        ui.add_space(10.0);
        let combo_w = ui.available_width().max(260.0);
        match &mut self.config.target {
            CaptureTargetConfig::PrimaryMonitor | CaptureTargetConfig::MonitorIndex(_) => {
                if self.monitors.is_empty() {
                    ui.label(
                        RichText::new("No displays found. Click Refresh.").color(STATUS_WARN),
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
                        .width(combo_w)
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
                        RichText::new("No open windows found. Click Refresh.").color(STATUS_WARN),
                    );
                } else {
                    let label = if title_sel.is_empty() {
                        "Select window...".to_string()
                    } else {
                        title_sel.clone()
                    };
                    egui::ComboBox::from_id_salt("window_select")
                        .selected_text(label)
                        .width(combo_w)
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
            ui.label(RichText::new("FPS").color(TEXT_SECONDARY));
            ui.add_space(4.0);
            for fps in [30u32, 60, 100, 120, 144, 240, 0] {
                let txt = if fps == 0 {
                    "Uncapped".to_string()
                } else {
                    format!("{fps}")
                };
                ui.selectable_value(&mut self.config.fps_cap, fps, txt);
            }
        });

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.config.capture_cursor, "Mouse cursor");
            ui.add_space(14.0);
            ui.checkbox(&mut self.config.capture_border, "Capture border");
        });
    }

    fn draw_video_tab(&mut self, ui: &mut egui::Ui) {
        egui::Grid::new("video_grid")
            .num_columns(2)
            .spacing([14.0, 10.0])
            .show(ui, |ui| {
                ui.label(RichText::new("Quality").color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("quality_tier")
                    .selected_text(short_tier_label(self.config.quality_tier))
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for tier in [
                            QualityTier::VisuallyLossless,
                            QualityTier::HardwareQp0,
                            QualityTier::BitExactRgb,
                        ] {
                            ui.selectable_value(
                                &mut self.config.quality_tier,
                                tier,
                                short_tier_label(tier),
                            );
                        }
                    });
                ui.end_row();

                if self.config.quality_tier == QualityTier::VisuallyLossless {
                    ui.label(RichText::new("QP").color(TEXT_SECONDARY));
                    ui.add(egui::Slider::new(&mut self.config.cqp, 10..=28));
                    ui.end_row();
                }

                ui.label(RichText::new("Codec").color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("video_codec")
                    .selected_text(short_video_codec_label(self.config.video_codec))
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for c in [
                            PreferredVideoCodec::Auto,
                            PreferredVideoCodec::Hevc,
                            PreferredVideoCodec::H264,
                            PreferredVideoCodec::Av1,
                        ] {
                            ui.selectable_value(
                                &mut self.config.video_codec,
                                c,
                                short_video_codec_label(c),
                            );
                        }
                    });
                ui.end_row();

                ui.label(RichText::new("Encoder").color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("encoder_backend")
                    .selected_text(short_encoder_label(self.config.encoder_preference))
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
                                short_encoder_label(b),
                            );
                        }
                    });
                ui.end_row();

                ui.label(RichText::new("Format").color(TEXT_SECONDARY));
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.config.container, ContainerFormat::Mkv, "MKV");
                    ui.add_space(6.0);
                    ui.selectable_value(&mut self.config.container, ContainerFormat::Fmp4, "MP4");
                });
                ui.end_row();
            });

        if self.config.quality_tier == QualityTier::BitExactRgb {
            ui.add_space(8.0);
            ui.label(
                RichText::new("Raw RGB writes ~373 MB/s at 1080p60 (MKV only).")
                    .size(11.0)
                    .color(STATUS_WARN),
            );
        }
    }

    fn draw_audio_tab(&mut self, ui: &mut egui::Ui) {
        egui::Grid::new("audio_grid")
            .num_columns(2)
            .spacing([14.0, 10.0])
            .show(ui, |ui| {
                ui.label(RichText::new("System Audio").color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("audio_mode")
                    .selected_text(short_audio_mode_label(self.config.audio_mode))
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for m in [
                            AudioCaptureMode::SystemLoopback,
                            AudioCaptureMode::TargetAppLoopback,
                            AudioCaptureMode::None,
                        ] {
                            ui.selectable_value(
                                &mut self.config.audio_mode,
                                m,
                                short_audio_mode_label(m),
                            );
                        }
                    });
                ui.end_row();

                ui.label(RichText::new("Audio Codec").color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("audio_codec")
                    .selected_text(short_audio_codec_label(self.config.audio_codec))
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for c in [
                            PreferredAudioCodec::Auto,
                            PreferredAudioCodec::Flac,
                            PreferredAudioCodec::Pcm,
                            PreferredAudioCodec::Aac,
                        ] {
                            ui.selectable_value(
                                &mut self.config.audio_codec,
                                c,
                                short_audio_codec_label(c),
                            );
                        }
                    });
                ui.end_row();

                ui.label(RichText::new("Microphone").color(TEXT_SECONDARY));
                ui.checkbox(&mut self.config.capture_mic, "Separate mic track");
                ui.end_row();

                ui.label(RichText::new("Folder").color(TEXT_SECONDARY));
                ui.label(
                    RichText::new(self.config.output_dir.display().to_string())
                        .monospace()
                        .size(11.0)
                        .color(TEXT_PRIMARY),
                );
                ui.end_row();
            });

        ui.add_space(12.0);
        if ui.button("Save Settings").clicked() {
            self.save_config();
            self.status_line = "Settings saved".to_string();
        }
    }

    fn draw_help_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            for (tab, label) in [
                (HelpTab::Shortcuts, "Shortcuts"),
                (HelpTab::Guide, "Guide"),
                (HelpTab::AiCli, "AI & CLI"),
            ] {
                let selected = self.help_tab == tab;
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
                .min_size(Vec2::new(86.0, 28.0));
                if ui.add(btn).clicked() {
                    self.help_tab = tab;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Back (Esc)").clicked() {
                    self.show_help = false;
                }
            });
        });

        ui.add_space(8.0);

        egui::Frame::new()
            .fill(BG_PANEL)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::same(14))
            .show(ui, |ui| {
                ui.set_min_height(384.0);
                egui::ScrollArea::vertical().show(ui, |ui| match self.help_tab {
                    HelpTab::Shortcuts => draw_help_shortcuts(ui),
                    HelpTab::Guide => draw_help_guide(ui),
                    HelpTab::AiCli => self.draw_help_ai_cli(ui, ctx),
                });
            });
    }

    fn draw_help_ai_cli(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut enabled = self.config.allow_ai_cli_control;
        ui.horizontal(|ui| {
            let changed = ui
                .checkbox(&mut enabled, RichText::new("Allow AI & CLI control").strong().color(TEXT_PRIMARY))
                .changed();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (badge_txt, badge_fg, badge_bg) = if enabled {
                    ("ON", STATUS_OK, Color32::from_rgb(18, 42, 30))
                } else {
                    ("OFF", TEXT_SECONDARY, BG_CONTROL)
                };
                egui::Frame::new()
                    .fill(badge_bg)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(8, 2))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(badge_txt)
                                .size(10.5)
                                .strong()
                                .color(badge_fg),
                        );
                    });
            });
            if changed {
                self.set_ai_cli_control(enabled, ctx);
            }
        });
        ui.label(
            RichText::new(if self.config.allow_ai_cli_control {
                "Active: MCP clients and CLI commands can control recording."
            } else {
                "Off by default. Turn on to allow MCP clients and CLI commands to record."
            })
            .size(11.0)
            .color(TEXT_SECONDARY),
        );

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("MCP Server (Claude, Cursor, Antigravity, Windsurf)")
                    .size(12.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let copied = self
                    .copied_mcp_until
                    .is_some_and(|until| Instant::now() < until);
                let label = if copied { "Copied" } else { "Copy MCP JSON" };
                if ui.button(label).clicked() {
                    ctx.copy_text(self.mcp_snippet.clone());
                    self.copied_mcp_until = Some(Instant::now() + Duration::from_secs(2));
                }
            });
        });

        ui.add_space(6.0);
        egui::Frame::new()
            .fill(BG_CANVAS)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(5))
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        RichText::new(&self.mcp_snippet)
                            .monospace()
                            .size(10.5)
                            .color(TEXT_PRIMARY),
                    )
                    .selectable(true),
                );
            });

        ui.add_space(5.0);
        ui.label(
            RichText::new(
                "MCP tools: list_sources, probe_hardware, start_recording, stop_recording, record_clip, get_status",
            )
            .size(10.5)
            .color(TEXT_SECONDARY),
        );

        ui.add_space(10.0);
        ui.label(
            RichText::new("CLI Commands (scripts or any shell AI)")
                .size(12.0)
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(5.0);

        let cli_lines = [
            "jettsr start --window Chrome --fps 60 --json",
            "jettsr stop --json",
            "jettsr record --seconds 15 --active-window --json",
            "jettsr sources --json   |   jettsr status --json",
        ];
        egui::Frame::new()
            .fill(BG_CANVAS)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(5))
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        RichText::new(cli_lines.join("\n"))
                            .monospace()
                            .size(10.5)
                            .color(TEXT_PRIMARY),
                    )
                    .selectable(true),
                );
            });
    }
}

fn draw_help_shortcuts(ui: &mut egui::Ui) {
    ui.label(
        RichText::new("Global Shortcuts")
            .size(12.5)
            .strong()
            .color(TEXT_PRIMARY),
    );
    ui.add_space(8.0);

    egui::Grid::new("help_shortcuts_grid")
        .num_columns(2)
        .spacing([16.0, 10.0])
        .show(ui, |ui| {
            keybind_row(ui, "Ctrl + Shift + R", "Start or stop recording the selected target");
            keybind_row(ui, "Ctrl + Shift + W", "Record the currently focused app window");
            keybind_row(ui, "F1", "Open or close this help menu");
            keybind_row(ui, "Esc", "Close this help menu");
        });

    ui.add_space(16.0);
    ui.label(
        RichText::new("System Tray")
            .size(12.5)
            .strong()
            .color(TEXT_PRIMARY),
    );
    ui.add_space(6.0);
    ui.label(
        RichText::new(
            "Closing the window or clicking Hide to Tray stops UI rendering (0% GPU) while keeping global hotkeys and CLI/AI control active. Double-click the tray icon to reopen, or right-click to Quit.",
        )
        .size(11.5)
        .color(TEXT_SECONDARY),
    );
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new("Launch with")
                .size(11.5)
                .color(TEXT_SECONDARY),
        );
        ui.label(
            RichText::new("jettsr --tray")
                .monospace()
                .size(11.5)
                .color(TEXT_PRIMARY),
        );
        ui.label(
            RichText::new("to start straight in the tray (~10 MiB RAM).")
                .size(11.5)
                .color(TEXT_SECONDARY),
        );
    });
}

fn draw_help_guide(ui: &mut egui::Ui) {
    guide_item(
        ui,
        "FPS (CFR vs Uncapped)",
        "Picking a number locks constant frame timing (CFR) and reuses the last GPU frame when the screen is still. Uncapped captures every game or monitor frame as presented.",
    );
    guide_item(
        ui,
        "Quality & QP",
        "Visually Lossless uses hardware Constant QP (14 to 18 is the sweet spot; lower is sharper). Hardware QP=0 turns off quantization. Bit-Exact RGB writes raw BGR24 frames to MKV and needs a fast NVMe drive.",
    );
    guide_item(
        ui,
        "Format (MKV vs MP4)",
        "Both MKV and fragmented MP4 stay playable if power or the app cuts out mid-recording. Use MKV for lossless FLAC/PCM audio and a separate mic track; use MP4 for direct video editor import.",
    );
    guide_item(
        ui,
        "System Audio (Target App)",
        "All System records everything you hear. Target App uses Windows 11 process loopback to record audio only from the selected window.",
    );
    guide_item(
        ui,
        "Encoder",
        "Auto picks Direct AMD AMF, NVIDIA NVENC, or Windows Media Foundation hardware encoding automatically with zero CPU pixel copy.",
    );
}

fn keybind_row(ui: &mut egui::Ui, keys: &str, desc: &str) {
    egui::Frame::new()
        .fill(BG_CONTROL)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(
                RichText::new(keys)
                    .monospace()
                    .size(11.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
        });
    ui.label(RichText::new(desc).size(11.5).color(TEXT_SECONDARY));
    ui.end_row();
}

fn guide_item(ui: &mut egui::Ui, title: &str, body: &str) {
    ui.label(RichText::new(title).size(12.0).strong().color(TEXT_PRIMARY));
    ui.add_space(2.0);
    ui.label(RichText::new(body).size(11.5).color(TEXT_SECONDARY));
    ui.add_space(10.0);
}

fn short_tier_label(tier: QualityTier) -> &'static str {
    match tier {
        QualityTier::VisuallyLossless => "Visually Lossless",
        QualityTier::HardwareQp0 => "Hardware QP=0",
        QualityTier::BitExactRgb => "Bit-Exact RGB",
    }
}

fn short_video_codec_label(codec: PreferredVideoCodec) -> &'static str {
    match codec {
        PreferredVideoCodec::Auto => "Auto",
        PreferredVideoCodec::Hevc => "HEVC",
        PreferredVideoCodec::H264 => "H.264",
        PreferredVideoCodec::Av1 => "AV1",
    }
}

fn short_encoder_label(enc: EncoderPreference) -> &'static str {
    match enc {
        EncoderPreference::Auto => "Auto",
        EncoderPreference::AmdAmf => "AMD AMF",
        EncoderPreference::NvidiaNvenc => "NVIDIA NVENC",
        EncoderPreference::MediaFoundation => "Media Foundation",
        EncoderPreference::RawRgb => "Raw RGB",
    }
}

fn short_audio_mode_label(mode: AudioCaptureMode) -> &'static str {
    match mode {
        AudioCaptureMode::SystemLoopback => "All System",
        AudioCaptureMode::TargetAppLoopback => "Target App",
        AudioCaptureMode::None => "Off",
    }
}

fn short_audio_codec_label(codec: PreferredAudioCodec) -> &'static str {
    match codec {
        PreferredAudioCodec::Auto => "Auto",
        PreferredAudioCodec::Flac => "FLAC",
        PreferredAudioCodec::Pcm => "PCM",
        PreferredAudioCodec::Aac => "AAC",
    }
}

fn telemetry_col(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(RichText::new(label).size(10.5).color(TEXT_SECONDARY));
        ui.label(
            RichText::new(value)
                .monospace()
                .size(15.0)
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
