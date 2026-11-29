use crate::config::{
    AppPreferences, Config, KEY_SLOT_COUNT, MAX_DELAY_MS, MIN_DELAY_MS, MIN_WINDOW_HEIGHT,
    MIN_WINDOW_WIDTH,
};
use crate::hook::GlobalHooks;
use crate::key_capture::WindowKeyCapture;
use crate::profiles::ProfileHandle;
use crate::single_instance::SingleInstance;
use crate::taskbar::TaskbarDecoration;
use crate::tray::TrayController;
use crate::window::{enumerate_windows, WindowBinding, WindowInfo};
use crate::AppCommand;
use eframe::egui;
use parking_lot::RwLock;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_TIP, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use winit::platform::windows::EventLoopBuilderExtWindows;

const AUTOSAVE_INTERVAL: Duration = Duration::from_millis(750);
const TASKBAR_ICON_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const TRAY_ICON_SYNC_INTERVAL: Duration = Duration::from_secs(2);
const TRAY_NOTIFY_ID_SEARCH_LIMIT: u32 = 16;

const KEY_ROW_HEIGHT: f32 = 22.0;
const KEY_ROW_GAP: f32 = 2.0;
const CHINESE_FONT_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\NotoSansSC-VF.ttf",
    r"C:\Windows\Fonts\MiSans-Normal.ttf",
    r"C:\Windows\Fonts\msyh.ttf",
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\simhei.ttf",
    r"C:\Windows\Fonts\simsun.ttc",
];

// Palette translated from screen-watch-ocr-tauri's compact workbench UI.
const ACCENT_BLUE: egui::Color32 = egui::Color32::from_rgb(35, 106, 165);
const ACCENT_BLUE_DARK: egui::Color32 = egui::Color32::from_rgb(29, 95, 153);
const ACCENT_BLUE_SOFT: egui::Color32 = egui::Color32::from_rgb(214, 232, 248);
const APP_BG: egui::Color32 = egui::Color32::from_rgb(238, 241, 245);
const PANEL_BG: egui::Color32 = egui::Color32::from_rgb(248, 249, 251);
const CARD_BG: egui::Color32 = egui::Color32::from_rgb(255, 255, 255);
const CONTROL_BG: egui::Color32 = egui::Color32::from_rgb(243, 245, 248);
const HEADER_BG: egui::Color32 = egui::Color32::from_rgb(238, 241, 245);
const BORDER: egui::Color32 = egui::Color32::from_rgb(200, 206, 216);
const BORDER_STRONG: egui::Color32 = egui::Color32::from_rgb(185, 192, 202);
const TEXT_PRIMARY: egui::Color32 = egui::Color32::from_rgb(20, 23, 31);
const TEXT_SECONDARY: egui::Color32 = egui::Color32::from_rgb(91, 101, 116);
const TEXT_MUTED: egui::Color32 = egui::Color32::from_rgb(141, 150, 165);
const START_GREEN: egui::Color32 = egui::Color32::from_rgb(60, 146, 87);
const START_GREEN_DARK: egui::Color32 = egui::Color32::from_rgb(42, 118, 71);
const STOP_RED: egui::Color32 = egui::Color32::from_rgb(173, 73, 56);
const STOP_RED_DARK: egui::Color32 = egui::Color32::from_rgb(138, 58, 45);
const STOP_RED_SOFT: egui::Color32 = egui::Color32::from_rgb(249, 232, 228);
const WARNING_ORANGE: egui::Color32 = egui::Color32::from_rgb(191, 98, 32);

fn key_table_widths(available: f32, compact: bool) -> [f32; 6] {
    let (number, key, enabled, status, gap, min_delay) = if compact {
        (20.0, 68.0, 26.0, 26.0, 5.0, 58.0)
    } else {
        (36.0, 132.0, 54.0, 48.0, 12.0, 76.0)
    };
    let delay = ((available - number - key - enabled - status - 5.0 * gap - 2.0) / 2.0)
        .floor()
        .max(min_delay);
    [number, key, delay, delay, enabled, status]
}

fn create_window_icon(is_running: bool) -> egui::IconData {
    let rgba = crate::icon::render_icon_rgba_unbadged(is_running);
    egui::IconData {
        width: crate::icon::ICON_SIZE as u32,
        height: crate::icon::ICON_SIZE as u32,
        rgba,
    }
}

fn install_chinese_font_fallback(ctx: &egui::Context) {
    let Some(bytes) = CHINESE_FONT_CANDIDATES
        .iter()
        .find_map(|path| fs::read(path).ok())
    else {
        crate::logging::log_error(
            "font",
            &anyhow::anyhow!("未找到可用中文字体，界面中文可能显示异常"),
        );
        return;
    };

    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "chinese_fallback".to_owned(),
        egui::FontData::from_owned(bytes),
    );

    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        if let Some(family_fonts) = fonts.families.get_mut(&family) {
            family_fonts.push("chinese_fallback".to_owned());
        }
    }

    ctx.set_fonts(fonts);
}

/// Configure a clean light visual theme for the desktop tool.
fn setup_visuals(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::light();

    visuals.override_text_color = Some(TEXT_PRIMARY);

    visuals.widgets.noninteractive.bg_fill = PANEL_BG;
    visuals.widgets.noninteractive.weak_bg_fill = PANEL_BG;
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT_SECONDARY);

    visuals.widgets.inactive.bg_fill = CARD_BG;
    visuals.widgets.inactive.weak_bg_fill = CONTROL_BG;
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.rounding = egui::Rounding::same(3.0);

    visuals.widgets.hovered.bg_fill = ACCENT_BLUE_SOFT;
    visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(231, 239, 248);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, ACCENT_BLUE);
    visuals.widgets.hovered.rounding = egui::Rounding::same(3.0);

    visuals.widgets.active.bg_fill = ACCENT_BLUE;
    visuals.widgets.active.weak_bg_fill = ACCENT_BLUE;
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, CARD_BG);
    visuals.widgets.active.rounding = egui::Rounding::same(3.0);

    visuals.selection.bg_fill = ACCENT_BLUE;
    visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT_BLUE);

    visuals.panel_fill = APP_BG;
    visuals.window_fill = CARD_BG;
    visuals.faint_bg_color = CONTROL_BG;
    visuals.extreme_bg_color = CARD_BG;

    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(12.0, 5.0);
    style.spacing.interact_size = egui::vec2(42.0, 28.0);
    ctx.set_style(style);
}

fn settings_panel_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(CARD_BG)
        .stroke(egui::Stroke::new(
            1.0,
            egui::Color32::from_rgb(216, 221, 229),
        ))
        .rounding(egui::Rounding::same(3.0))
        .inner_margin(egui::Margin::symmetric(10.0, 9.0))
}

fn subtle_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(text).color(TEXT_PRIMARY))
        .min_size(egui::vec2(0.0, 30.0))
        .rounding(egui::Rounding::same(4.0))
        .fill(CONTROL_BG)
        .stroke(egui::Stroke::new(1.0, BORDER_STRONG))
}

fn primary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text)
            .strong()
            .color(egui::Color32::WHITE),
    )
    .min_size(egui::vec2(0.0, 32.0))
    .rounding(egui::Rounding::same(4.0))
    .fill(ACCENT_BLUE)
    .stroke(egui::Stroke::new(1.0, ACCENT_BLUE_DARK))
}

fn danger_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(text).color(STOP_RED_DARK))
        .min_size(egui::vec2(0.0, 30.0))
        .rounding(egui::Rounding::same(4.0))
        .fill(STOP_RED_SOFT)
        .stroke(egui::Stroke::new(1.0, STOP_RED_DARK))
}

fn section_title(ui: &mut egui::Ui, title: &str) {
    ui.horizontal(|ui| {
        ui.painter().rect_filled(
            egui::Rect::from_min_size(ui.cursor().min, egui::vec2(3.0, 16.0)),
            egui::Rounding::same(2.0),
            ACCENT_BLUE,
        );
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(title)
                .size(14.0)
                .strong()
                .color(TEXT_PRIMARY),
        );
    });
}

fn status_chip(ui: &mut egui::Ui, text: &str, text_color: egui::Color32, fill: egui::Color32) {
    egui::Frame::none()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .rounding(egui::Rounding::same(3.0))
        .inner_margin(egui::Margin::symmetric(8.0, 3.0))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(text)
                    .size(12.0)
                    .strong()
                    .color(text_color),
            );
        });
}

fn soft_section_break(ui: &mut egui::Ui) {
    ui.add_space(8.0);
    ui.separator();
    ui.add_space(7.0);
}

struct ActivationWake {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ActivationWake {
    fn spawn(handle: isize, context: egui::Context) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = thread::Builder::new()
            .name(crate::stealth::random_thread_name())
            .spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    if SingleInstance::wait_for_activation(handle, 100) {
                        crate::logging::log_event(
                            "single_instance",
                            "activation received; showing main viewport",
                        );
                        show_main_window(&context);
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            })
            .map_err(|error| crate::logging::log_error("activation_worker", &error))
            .ok();
        Self { stop, worker }
    }
}

fn show_main_window(context: &egui::Context) {
    crate::window::restore_own_main_window();
    context.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    context.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    context.send_viewport_cmd(egui::ViewportCommand::Focus);
    context.request_repaint();
}

impl Drop for ActivationWake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct TrayIconStateSync {
    hwnd: isize,
    notify_id: Option<u32>,
    hicon: Option<isize>,
    last_state: Option<(bool, String)>,
    last_refresh: Instant,
}

impl TrayIconStateSync {
    fn new(hwnd: isize) -> Self {
        Self {
            hwnd,
            notify_id: None,
            hicon: None,
            last_state: None,
            last_refresh: Instant::now() - TRAY_ICON_SYNC_INTERVAL,
        }
    }

    fn refresh(&mut self, is_running: bool, config_name: &str) {
        let state = (is_running, config_name.to_owned());
        let state_changed = self.last_state.as_ref() != Some(&state);
        if !state_changed && self.last_refresh.elapsed() < TRAY_ICON_SYNC_INTERVAL {
            return;
        }

        if state_changed || self.hicon.is_none() {
            let rgba = crate::icon::render_icon_rgba(is_running, config_name);
            let Some(hicon) =
                crate::taskbar::create_hicon_from_rgba(crate::icon::ICON_SIZE as u32, &rgba)
            else {
                return;
            };
            if let Some(old) = self.hicon.replace(hicon) {
                unsafe {
                    let _ = DestroyIcon(HICON(old as *mut _));
                }
            }
        }

        let Some(hicon) = self.hicon else {
            return;
        };
        let status = if is_running { "运行中" } else { "已停止" };
        let tooltip = format!("{} - {config_name} - {status}", crate::obfstr!("调度器"));
        if let Some(id) = update_shell_tray_icon(self.hwnd, self.notify_id, hicon, &tooltip) {
            self.notify_id = Some(id);
        }
        self.last_state = Some(state);
        self.last_refresh = Instant::now();
    }
}

impl Drop for TrayIconStateSync {
    fn drop(&mut self) {
        if let Some(hicon) = self.hicon.take() {
            unsafe {
                let _ = DestroyIcon(HICON(hicon as *mut _));
            }
        }
    }
}

fn update_shell_tray_icon(
    hwnd: isize,
    cached_id: Option<u32>,
    hicon: isize,
    tooltip: &str,
) -> Option<u32> {
    if let Some(id) = cached_id {
        if update_shell_tray_icon_with_id(hwnd, id, hicon, tooltip) {
            return Some(id);
        }
    }

    (1..=TRAY_NOTIFY_ID_SEARCH_LIMIT)
        .filter(|id| Some(*id) != cached_id)
        .find(|id| update_shell_tray_icon_with_id(hwnd, *id, hicon, tooltip))
}

fn update_shell_tray_icon_with_id(
    hwnd: isize,
    notify_id: u32,
    hicon: isize,
    tooltip: &str,
) -> bool {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(hwnd as *mut _),
        uID: notify_id,
        uFlags: NIF_ICON | NIF_TIP,
        hIcon: HICON(hicon as *mut _),
        ..Default::default()
    };

    let tooltip: Vec<u16> = tooltip.encode_utf16().chain(Some(0)).collect();
    for (target, source) in data.szTip.iter_mut().zip(tooltip) {
        *target = source;
    }

    unsafe { Shell_NotifyIconW(NIM_MODIFY, &data).as_bool() }
}

/// Background thread that polls tray events while the main viewport is hidden.
struct TrayExitWatcher {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl TrayExitWatcher {
    fn is_available(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
    }

    fn spawn(
        egui_ctx: egui::Context,
        exit_requested: Arc<AtomicBool>,
        tray_window: Option<isize>,
        autostart_menu: Option<(isize, u32)>,
        is_running: Arc<AtomicBool>,
        active_profile: Arc<RwLock<Option<String>>>,
        preferences: Arc<RwLock<AppPreferences>>,
        status: Arc<RwLock<String>>,
        command_tx: Sender<AppCommand>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        if tray_window.is_none() {
            return Self { stop, worker: None };
        }
        let worker_stop = stop.clone();
        let worker = thread::Builder::new()
            .name(crate::stealth::random_thread_name())
            .spawn(move || {
                use tray_icon::menu::MenuEvent;
                use tray_icon::TrayIconEvent;

                let mut tray_icon_sync = tray_window.map(TrayIconStateSync::new);
                let mut last_autostart_state = None;
                let mut autostart_job: Option<JoinHandle<()>> = None;
                while !worker_stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(50));
                    if autostart_job.as_ref().is_some_and(|job| job.is_finished()) {
                        let _ = autostart_job.take().unwrap().join();
                        last_autostart_state = None;
                    }

                    // The first asynchronous status lookup may finish after the
                    // window is hidden. Keep the native menu accurate without a frame.
                    if let Some((menu, command)) = autostart_menu {
                        let enabled = crate::autostart::is_enabled();
                        if last_autostart_state != Some(enabled) {
                            let flags =
                                MF_BYCOMMAND | if enabled { MF_CHECKED } else { MF_UNCHECKED };
                            let result =
                                unsafe { CheckMenuItem(HMENU(menu as *mut _), command, flags.0) };
                            if result != u32::MAX {
                                last_autostart_state = Some(enabled);
                            }
                        }
                    }

                    if let Some(sync) = &mut tray_icon_sync {
                        let running = is_running.load(Ordering::Acquire);
                        let name = active_profile
                            .read()
                            .clone()
                            .unwrap_or_else(|| preferences.read().selected_config.clone());
                        sync.refresh(running, &name);
                    }

                    // Poll tray icon events (double-click to show)
                    while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                        if matches!(event, TrayIconEvent::DoubleClick { .. }) {
                            show_main_window(&egui_ctx);
                        }
                    }

                    // Poll menu events — handle all events directly
                    while let Ok(event) = MenuEvent::receiver().try_recv() {
                        let id_str = event.id.as_ref();
                        if id_str == "exit" {
                            crate::logging::log_event("exit_requested", "tray menu");
                            exit_requested.store(true, Ordering::Release);
                            let _ = command_tx.send(AppCommand::Stop);
                            if !crate::window::request_own_main_window_close() {
                                crate::logging::log_error(
                                    "tray_exit",
                                    &"could not post native close request",
                                );
                                egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                egui_ctx.request_repaint();
                            }
                        } else if id_str == "show" {
                            show_main_window(&egui_ctx);
                        } else if id_str == "autostart" && autostart_job.is_none() {
                            last_autostart_state = None;
                            let status = status.clone();
                            let job_context = egui_ctx.clone();
                            *status.write() = "正在设置开机自启…".into();
                            match thread::Builder::new()
                                .name("autostart-toggle".into())
                                .spawn({
                                    let status = status.clone();
                                    move || {
                                        *status.write() = match crate::autostart::toggle_enabled() {
                                            Ok(verified) if verified.enabled => {
                                                crate::logging::log_event(
                                                    "autostart",
                                                    &format!(
                                                        "enabled=true backend={:?} target={}",
                                                        verified.backend,
                                                        verified.target_path.display()
                                                    ),
                                                );
                                                "开机自启已启用并验证".into()
                                            }
                                            Ok(_) => "开机自启已关闭并验证".into(),
                                            Err(error) => {
                                                crate::logging::log_error("set_autostart", &error);
                                                format!("开机自启设置失败: {error}")
                                            }
                                        };
                                        job_context.request_repaint();
                                    }
                                }) {
                                Ok(job) => autostart_job = Some(job),
                                Err(error) => {
                                    *status.write() = format!("无法启动自启设置任务: {error}")
                                }
                            }
                        }
                    }
                }
            })
            .map_err(|error| crate::logging::log_error("tray_worker", &error))
            .ok();
        Self { stop, worker }
    }
}

impl Drop for TrayExitWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub struct AutoKeyApp {
    config: Arc<RwLock<Config>>,
    preferences: Arc<RwLock<AppPreferences>>,
    command_tx: Sender<AppCommand>,
    is_running: Arc<AtomicBool>,
    key_running: Arc<RwLock<Vec<bool>>>,
    active_profile: Arc<RwLock<Option<String>>>,
    bound_window: Arc<WindowBinding>,
    status: Arc<RwLock<String>>,
    _activation_wake: ActivationWake,
    profile_name_edit: String,
    show_window_selector: bool,
    available_windows: Vec<WindowInfo>,
    key_capture: WindowKeyCapture,
    close_save: Option<(bool, Receiver<Result<(), String>>)>,
    close_confirmed: bool,
    placement_checked: bool,
    tray: Option<TrayController>,
    last_icon_state: Option<(bool, String)>,
    last_icon_attempt: Option<((bool, String), Instant)>,
    last_autosave: Instant,
    profiles: ProfileHandle,
    profile_revision: u64,
    taskbar: TaskbarDecoration,
    autostart_hide_at: Option<Instant>,
    exit_requested: Arc<AtomicBool>,
    _tray_exit_watcher: TrayExitWatcher,
}

impl Drop for AutoKeyApp {
    fn drop(&mut self) {
        self.key_capture.cancel();
        // Stop background users of the HWND/menu before their owning tray is dropped.
        self._activation_wake.stop.store(true, Ordering::Release);
        self._tray_exit_watcher.stop.store(true, Ordering::Release);
        if let Some(worker) = self._activation_wake.worker.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self._tray_exit_watcher.worker.take() {
            let _ = worker.join();
        }
    }
}

impl AutoKeyApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Arc<RwLock<Config>>,
        preferences: Arc<RwLock<AppPreferences>>,
        command_tx: Sender<AppCommand>,
        key_capture: WindowKeyCapture,
        is_running: Arc<AtomicBool>,
        key_running: Arc<RwLock<Vec<bool>>>,
        active_profile: Arc<RwLock<Option<String>>>,
        bound_window: Arc<WindowBinding>,
        status: Arc<RwLock<String>>,
        activation_handle: isize,
        started_by_autostart: bool,
        egui_context: egui::Context,
        profiles: ProfileHandle,
    ) -> Self {
        profiles.attach_context(egui_context.clone());
        let edit_gate = profiles.edit_gate.clone();
        let _edit = edit_gate.lock();
        let profile_name_edit = preferences.read().selected_config.clone();
        let mut tray = if std::env::var_os(crate::obfstr!("SYSUTIL_DISABLE_TRAY")).is_some() {
            None
        } else {
            match TrayController::new() {
                Ok(tray) => Some(tray),
                Err(error) => {
                    crate::logging::log_error("tray", &error);
                    *status.write() = format!(
                        "\u{7cfb}\u{7edf}\u{6258}\u{76d8}\u{4e0d}\u{53ef}\u{7528}: {error}"
                    );
                    None
                }
            }
        };

        let exit_requested = Arc::new(AtomicBool::new(false));
        let tray_window = tray.as_ref().map(TrayController::window_handle);
        let tray_exit_watcher = TrayExitWatcher::spawn(
            egui_context.clone(),
            exit_requested.clone(),
            tray_window,
            tray.as_ref().map(TrayController::autostart_menu),
            is_running.clone(),
            active_profile.clone(),
            preferences.clone(),
            status.clone(),
            command_tx.clone(),
        );
        if tray.is_some() && !tray_exit_watcher.is_available() {
            tray = None;
            *status.write() = "托盘监听无法启动，关闭窗口将退出程序".into();
        }
        let autostart_hide_at = (started_by_autostart && tray.is_some())
            .then(|| Instant::now() + Duration::from_millis(750));
        Self {
            config,
            preferences,
            command_tx,
            is_running,
            key_running,
            active_profile,
            bound_window,
            status,
            _activation_wake: ActivationWake::spawn(activation_handle, egui_context),
            profile_name_edit,
            show_window_selector: false,
            available_windows: Vec::new(),
            key_capture,
            close_save: None,
            close_confirmed: false,
            placement_checked: false,
            tray,
            last_icon_state: None,
            last_icon_attempt: None,
            last_autosave: Instant::now(),
            profile_revision: profiles.revision(),
            profiles,
            taskbar: TaskbarDecoration::new(),
            autostart_hide_at,
            exit_requested,
            _tray_exit_watcher: tray_exit_watcher,
        }
    }

    fn cancel_capture(&self) {
        self.key_capture.cancel();
    }

    fn sync_background_profile(&mut self) {
        let revision = self.profiles.revision();
        if revision != self.profile_revision {
            self.profile_revision = revision;
            self.profile_name_edit = self.preferences.read().selected_config.clone();
            self.cancel_capture();
        }
    }

    fn autosave_if_changed(&mut self) {
        if self.last_autosave.elapsed() >= AUTOSAVE_INTERVAL {
            self.last_autosave = Instant::now();
            self.profiles.request_autosave();
        }
    }

    fn displayed_profile(&self) -> String {
        self.active_profile
            .read()
            .clone()
            .unwrap_or_else(|| self.preferences.read().selected_config.clone())
    }

    fn persist_window_state(&self, ctx: &egui::Context) {
        let Some((outer, inner)) = ctx.input(|input| {
            let viewport = input.viewport();
            Some((viewport.outer_rect?, viewport.inner_rect?))
        }) else {
            return;
        };
        if !outer.min.x.is_finite()
            || !outer.min.y.is_finite()
            || !inner.width().is_finite()
            || !inner.height().is_finite()
            || inner.width() <= 0.0
            || inner.height() <= 0.0
        {
            return;
        }
        let mut preferences = self.preferences.write();
        preferences.window_x = outer.min.x;
        preferences.window_y = outer.min.y;
        preferences.window_width = inner.width();
        preferences.window_height = inner.height();
        preferences.sanitize();
    }

    fn process_focused_window_hotkeys(&self, ctx: &egui::Context) {
        if GlobalHooks::profile_shortcut_available() || self.key_capture.active_slot().is_some() {
            return;
        }
        let pressed = ctx.input(|input| {
            input.focused
                && input.events.iter().any(|event| {
                    matches!(event, egui::Event::Key {
                    key: egui::Key::Z,
                    modifiers,
                    pressed: true,
                    repeat: false,
                    ..
                } if modifiers.ctrl && !modifiers.alt && !modifiers.shift)
                })
        });
        if pressed {
            self.profiles.request_next();
        }
    }

    fn render_header(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header")
            .exact_height(58.0)
            .frame(
                egui::Frame::none()
                    .fill(HEADER_BG)
                    .inner_margin(egui::Margin::symmetric(12.0, 10.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(crate::obfstr!("调度器"))
                                .size(18.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            egui::RichText::new(crate::obfstr!("Windows 按键调度器"))
                                .size(11.0)
                                .color(TEXT_SECONDARY),
                        );
                    });

                    let right_size = egui::vec2(ui.available_width(), 36.0);
                    ui.allocate_ui_with_layout(
                        right_size,
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            let running = self.is_running.load(Ordering::Acquire);
                            let button = if running {
                                egui::Button::new(
                                    egui::RichText::new("停止")
                                        .strong()
                                        .color(egui::Color32::WHITE),
                                )
                                .min_size(egui::vec2(82.0, 32.0))
                                .rounding(egui::Rounding::same(4.0))
                                .fill(STOP_RED)
                                .stroke(egui::Stroke::new(1.0, STOP_RED_DARK))
                            } else {
                                primary_button("启动").min_size(egui::vec2(82.0, 32.0))
                            };
                            if ui
                                .add(button)
                                .on_hover_text("也可以单独按下左 Alt 切换运行状态")
                                .clicked()
                            {
                                let command = if running {
                                    AppCommand::Stop
                                } else {
                                    AppCommand::Start
                                };
                                let _ = self.command_tx.send(command);
                            }
                            ui.add_space(8.0);
                            status_chip(
                                ui,
                                if running { "运行中" } else { "已停止" },
                                if running {
                                    START_GREEN_DARK
                                } else {
                                    TEXT_SECONDARY
                                },
                                if running {
                                    egui::Color32::from_rgb(230, 244, 236)
                                } else {
                                    CONTROL_BG
                                },
                            );
                        },
                    );
                });
            });
    }

    fn render_settings(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("settings")
            .resizable(false)
            .show_separator_line(false)
            .exact_width(286.0)
            .frame(
                egui::Frame::none()
                    .fill(APP_BG)
                    .inner_margin(egui::Margin::symmetric(10.0, 0.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| {
                        ui.add_space(10.0);
                        settings_panel_frame().show(ui, |ui| {
                            section_title(ui, "运行设置");
                            ui.add_space(6.0);
                            self.render_run_settings(ui);

                            soft_section_break(ui);
                            section_title(ui, "发送目标");
                            ui.add_space(6.0);
                            self.render_target_settings(ui);

                            soft_section_break(ui);
                            section_title(ui, "配置档");
                            ui.add_space(6.0);
                            self.render_profile_settings(ui);
                        });
                        ui.add_space(10.0);
                    });
            });
    }

    fn render_run_settings(&mut self, ui: &mut egui::Ui) {
        let mut config = self.config.write();

        ui.checkbox(&mut config.independent_loop, "\u{72ec}\u{7acb}\u{5faa}\u{73af}\u{6a21}\u{5f0f}")
            .on_hover_text("\u{5f00}\u{542f}\u{540e}\u{6bcf}\u{4e2a}\u{6309}\u{952e}\u{72ec}\u{7acb}\u{5faa}\u{73af}\u{ff0c}\u{5173}\u{95ed}\u{540e}\u{6309}\u{987a}\u{5e8f}\u{9010}\u{952e}\u{6267}\u{884c}");

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("\u{6700}\u{5927}\u{5faa}\u{73af}\u{6b21}\u{6570}:")
                    .color(TEXT_SECONDARY),
            );
            ui.add(
                egui::DragValue::new(&mut config.max_loops)
                    .range(-1..=1_000_000)
                    .speed(1),
            )
            .on_hover_cursor(egui::CursorIcon::Default);
            ui.label(egui::RichText::new("(-1 \u{4e3a}\u{65e0}\u{9650})").color(TEXT_MUTED));
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("\u{5168}\u{5c40}\u{968f}\u{673a}\u{5ef6}\u{8fdf}:")
                    .color(TEXT_SECONDARY),
            );
            ui.add_sized(
                [50.0, 28.0],
                egui::DragValue::new(&mut config.global_random_delay)
                    .range(0..=5000)
                    .speed(10),
            )
            .on_hover_cursor(egui::CursorIcon::Default);
            ui.label(egui::RichText::new("ms").color(TEXT_MUTED));
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("\u{65f6}\u{5e8f}\u{53d8}\u{5316}\u{7ea7}\u{522b}:")
                    .color(TEXT_SECONDARY),
            );
            egui::ComboBox::from_id_salt("timing_level")
                .selected_text(match config.timing_variation_level {
                    0 => "0 - \u{57fa}\u{7840}",
                    1 => "1 - \u{6807}\u{51c6}",
                    _ => "2 - \u{62df}\u{4eba}",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut config.timing_variation_level,
                        0,
                        "0 - \u{57fa}\u{7840}",
                    );
                    ui.selectable_value(
                        &mut config.timing_variation_level,
                        1,
                        "1 - \u{6807}\u{51c6}",
                    );
                    ui.selectable_value(
                        &mut config.timing_variation_level,
                        2,
                        "2 - \u{62df}\u{4eba}",
                    );
                });
        });
    }

    fn render_target_settings(&mut self, ui: &mut egui::Ui) {
        if !GlobalHooks::mouse_available() {
            ui.label(
                egui::RichText::new("Ctrl+右键拖动不可用，可从列表绑定")
                    .size(11.0)
                    .color(TEXT_MUTED),
            );
        }
        let bound = self.bound_window.snapshot();
        match bound {
            Some(snapshot) => {
                let target = snapshot.target();
                let title = target.title();
                let valid = target.validate();
                egui::Frame::none()
                    .fill(CONTROL_BG)
                    .stroke(egui::Stroke::new(1.0, BORDER))
                    .rounding(egui::Rounding::same(3.0))
                    .inner_margin(egui::Margin::same(7.0))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "\u{5df2}\u{7ed1}\u{5b9a}: {}",
                                if title.is_empty() {
                                    format!("{:#x}", target.hwnd())
                                } else {
                                    title
                                }
                            ))
                            .color(TEXT_PRIMARY),
                        );
                    });
                if !valid {
                    ui.colored_label(STOP_RED, "\u{7a97}\u{53e3}\u{5df2}\u{5931}\u{6548}");
                }
                if ui
                    .add(subtle_button("\u{89e3}\u{9664}\u{7ed1}\u{5b9a}"))
                    .clicked()
                {
                    self.bound_window.clear();
                    let _ = self.command_tx.send(AppCommand::Stop);
                    *self.status.write() =
                        "\u{5df2}\u{89e3}\u{9664}\u{7a97}\u{53e3}\u{7ed1}\u{5b9a}".to_owned();
                }
            }
            None => {
                ui.label(
                    egui::RichText::new(
                        "\u{672a}\u{7ed1}\u{5b9a}\u{7a97}\u{53e3} (\u{4e0d}\u{4f1a}\u{53d1}\u{9001}\u{6309}\u{952e})",
                    )
                    .color(TEXT_SECONDARY),
                );
                if ui
                    .add(subtle_button("\u{9009}\u{62e9}\u{7a97}\u{53e3}..."))
                    .clicked()
                {
                    self.show_window_selector = true;
                    self.available_windows = enumerate_windows();
                }
            }
        }

        if self.show_window_selector {
            ui.add_space(6.0);
            egui::Window::new("\u{9009}\u{62e9}\u{76ee}\u{6807}\u{7a97}\u{53e3}")
                .collapsible(false)
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(300.0)
                        .show(ui, |ui| {
                            for window in &self.available_windows {
                                if ui.add(subtle_button(&window.title)).clicked() {
                                    match self.bound_window.bind_candidate(window.hwnd) {
                                        Ok(snapshot) => {
                                            let _ = self.command_tx.send(AppCommand::Stop);
                                            *self.status.write() = format!(
                                                "\u{5df2}\u{7ed1}\u{5b9a}: {}",
                                                snapshot.target().title()
                                            );
                                            self.show_window_selector = false;
                                        }
                                        Err(error) => {
                                            *self.status.write() = format!(
                                                "\u{7ed1}\u{5b9a}\u{5931}\u{8d25}: {error}"
                                            );
                                        }
                                    }
                                }
                            }
                        });
                    if ui.add(subtle_button("\u{53d6}\u{6d88}")).clicked() {
                        self.show_window_selector = false;
                    }
                });
        }

        ui.add_space(4.0);
    }

    fn render_profile_settings(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("名称:").color(TEXT_SECONDARY));
            ui.text_edit_singleline(&mut self.profile_name_edit);
        });

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui.add(subtle_button("保存")).clicked() {
                self.cancel_capture();
                self.profiles.save_as(self.profile_name_edit.clone());
            }
            if ui.add(subtle_button("加载")).clicked() {
                self.cancel_capture();
                self.profiles.load(self.profile_name_edit.clone());
            }
            if ui.add(danger_button("删除")).clicked() {
                self.cancel_capture();
                self.profiles.delete(self.profile_name_edit.clone());
            }
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("切换配置:").color(TEXT_SECONDARY));
            let current = self.preferences.read().selected_config.clone();
            let mut selected = current.clone();
            egui::ComboBox::from_id_salt("config_selector")
                .width(150.0)
                .selected_text(&current)
                .show_ui(ui, |ui| {
                    for name in self.profiles.names() {
                        ui.selectable_value(&mut selected, name.clone(), name);
                    }
                });
            if selected != current {
                self.cancel_capture();
                self.profiles.load(selected);
            }
        });
        ui.add_space(8.0);
    }

    fn render_key_table(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(APP_BG)
                    .inner_margin(egui::Margin::symmetric(10.0, 0.0)),
            )
            .show(ctx, |ui| {
                ui.add_space(10.0);
                ui.scope(|ui| {
                    let enabled_count = self
                        .config
                        .read()
                        .keys
                        .iter()
                        .filter(|key| key.enabled)
                        .count();

                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new("按键调度")
                                    .size(16.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "{KEY_SLOT_COUNT} 个按键槽 / {enabled_count} 个已启用"
                                ))
                                .size(12.0)
                                .color(TEXT_SECONDARY),
                            );
                        });

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(subtle_button("反选")).clicked() {
                                for key in &mut self.config.write().keys {
                                    key.enabled = key.vk_code != 0 && !key.enabled;
                                }
                            }
                            if ui.add(subtle_button("全选")).clicked() {
                                for key in &mut self.config.write().keys {
                                    key.enabled = key.vk_code != 0;
                                }
                            }
                        });
                    });

                    ui.add_space(4.0);
                    ui.separator();
                    ui.add_space(3.0);

                    ui.label(
                        egui::RichText::new("按键、延迟和启用状态")
                            .size(12.0)
                            .strong()
                            .color(TEXT_SECONDARY),
                    );
                    ui.add_space(3.0);

                    let single_grid_height =
                        (KEY_SLOT_COUNT + 1) as f32 * (KEY_ROW_HEIGHT + KEY_ROW_GAP) + 4.0;
                    let two_columns = ui.available_height() < single_grid_height;
                    ui.spacing_mut().interact_size.y = KEY_ROW_HEIGHT;
                    ui.spacing_mut().button_padding = egui::vec2(3.0, 2.0);

                    let show_run_indicators = self
                        .active_profile
                        .read()
                        .as_ref()
                        .is_some_and(|name| name == &self.preferences.read().selected_config);
                    let config = self.config.read();
                    let key_running = self.key_running.read();
                    let mut edits = Vec::new();
                    let mut render_grid = |ui: &mut egui::Ui, start, end| {
                        let widths = key_table_widths(ui.available_width(), two_columns);
                        let headers = if two_columns {
                            ["#", "按键", "延迟(ms)", "随机(ms)", "启用", "状态"]
                        } else {
                            ["#", "按键", "基础延迟(ms)", "随机范围(ms)", "启用", "状态"]
                        };
                        let column_gap = if two_columns { 5.0 } else { 12.0 };
                        egui::Grid::new(("key_table", start))
                            .min_col_width(0.0)
                            .min_row_height(KEY_ROW_HEIGHT)
                            .spacing(egui::vec2(column_gap, KEY_ROW_GAP))
                            .show(ui, |ui| {
                                for (text, width) in headers.into_iter().zip(widths) {
                                    ui.add_sized(
                                        [width, KEY_ROW_HEIGHT],
                                        egui::Label::new(
                                            egui::RichText::new(text)
                                                .strong()
                                                .size(12.0)
                                                .color(TEXT_SECONDARY),
                                        )
                                        .extend(),
                                    );
                                }
                                ui.end_row();

                                for (index, key) in
                                    config.keys.iter().enumerate().take(end).skip(start)
                                {
                                    let is_capturing =
                                        self.key_capture.active_slot() == Some(index);
                                    let is_active = show_run_indicators
                                        && key_running.get(index).copied().unwrap_or(false);
                                    ui.add_sized(
                                        [widths[0], KEY_ROW_HEIGHT],
                                        egui::Label::new(
                                            egui::RichText::new((index + 1).to_string())
                                                .size(13.0)
                                                .color(TEXT_SECONDARY),
                                        ),
                                    );

                                    let button_text = if is_capturing {
                                        "按键中…"
                                    } else {
                                        &key.key_name
                                    };
                                    let button = egui::Button::new(
                                        egui::RichText::new(button_text).size(13.0),
                                    )
                                    .truncate()
                                    .rounding(egui::Rounding::same(3.0))
                                    .fill(if is_capturing {
                                        ACCENT_BLUE_SOFT
                                    } else {
                                        CARD_BG
                                    })
                                    .stroke(egui::Stroke::new(
                                        1.0,
                                        if is_capturing {
                                            ACCENT_BLUE
                                        } else {
                                            BORDER_STRONG
                                        },
                                    ));
                                    if ui
                                        .add_sized([widths[1], KEY_ROW_HEIGHT], button)
                                        .on_hover_text(button_text)
                                        .clicked()
                                    {
                                        if is_capturing {
                                            self.cancel_capture();
                                        } else if !self.key_capture.arm(index) {
                                            *self.status.write() =
                                                "请先让调度器窗口获得焦点，再点击按键槽录入".into();
                                        }
                                    }

                                    let mut base_delay = key.base_delay;
                                    ui.add_sized(
                                        [widths[2], KEY_ROW_HEIGHT],
                                        egui::DragValue::new(&mut base_delay)
                                            .range(MIN_DELAY_MS..=MAX_DELAY_MS)
                                            .speed(10),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::Default);

                                    let mut random_range = key.random_range;
                                    ui.add_sized(
                                        [widths[3], KEY_ROW_HEIGHT],
                                        egui::DragValue::new(&mut random_range)
                                            .range(0..=MAX_DELAY_MS)
                                            .speed(10),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::Default);

                                    let mut enabled = key.enabled;
                                    ui.add_sized(
                                        [widths[4], KEY_ROW_HEIGHT],
                                        egui::Checkbox::without_text(&mut enabled),
                                    );
                                    if base_delay != key.base_delay
                                        || random_range != key.random_range
                                        || enabled != key.enabled
                                    {
                                        edits.push((index, base_delay, random_range, enabled));
                                    }

                                    let (indicator, color) = if is_active {
                                        ("●", START_GREEN)
                                    } else {
                                        ("○", TEXT_MUTED)
                                    };
                                    ui.add_sized(
                                        [widths[5], KEY_ROW_HEIGHT],
                                        egui::Label::new(
                                            egui::RichText::new(indicator).size(14.0).color(color),
                                        ),
                                    );
                                    ui.end_row();
                                }
                            });
                    };

                    if two_columns {
                        let midpoint = KEY_SLOT_COUNT.div_ceil(2);
                        ui.columns(2, |columns| {
                            render_grid(&mut columns[0], 0, midpoint);
                            render_grid(&mut columns[1], midpoint, KEY_SLOT_COUNT);
                        });
                    } else {
                        render_grid(ui, 0, KEY_SLOT_COUNT);
                    }

                    drop(key_running);
                    drop(config);
                    if !edits.is_empty() {
                        let mut config = self.config.write();
                        for (index, base_delay, random_range, enabled) in edits {
                            if let Some(key) = config.keys.get_mut(index) {
                                key.base_delay = base_delay;
                                key.random_range = random_range;
                                key.enabled = enabled;
                            }
                        }
                    }
                });
            });
    }

    fn render_status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_bar")
            .exact_height(28.0)
            .frame(
                egui::Frame::none()
                    .fill(PANEL_BG)
                    .stroke(egui::Stroke::new(1.0, BORDER))
                    .inner_margin(egui::Margin::symmetric(12.0, 4.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let status = self.status.read().clone();
                    ui.label(egui::RichText::new(status).size(12.0).color(TEXT_SECONDARY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !GlobalHooks::keyboard_available() {
                            status_chip(
                                ui,
                                "全局快捷键不可用",
                                WARNING_ORANGE,
                                egui::Color32::from_rgb(255, 244, 232),
                            );
                        }
                        if let Some(name) = self.active_profile.read().as_ref() {
                            if name != &self.preferences.read().selected_config {
                                status_chip(
                                    ui,
                                    &format!("正在执行: {name}"),
                                    START_GREEN_DARK,
                                    CONTROL_BG,
                                );
                            }
                        }
                    });
                });
            });
    }
}

impl eframe::App for AutoKeyApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        APP_BG.to_normalized_gamma_f32()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let edit_gate = self.profiles.edit_gate.clone();
        let _edit = edit_gate.lock();
        self.sync_background_profile();
        setup_visuals(ctx);
        if !self.placement_checked {
            self.placement_checked = crate::window::check_own_window_placement();
        }

        if self
            .autostart_hide_at
            .is_some_and(|hide_at| Instant::now() >= hide_at)
        {
            self.cancel_capture();
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            crate::window::hide_own_main_window();
            self.autostart_hide_at = None;
            crate::logging::log_event("autostart", "main viewport hidden after first render");
        }

        let lost_focus = ctx.input(|input| {
            !input.focused
                || input
                    .events
                    .iter()
                    .any(|event| matches!(event, egui::Event::WindowFocused(false)))
        });
        if lost_focus {
            self.cancel_capture();
        }
        self.key_capture.apply_result(&self.config);
        self.process_focused_window_hotkeys(ctx);

        // Poll tray events for autostart toggle only.
        // Exit and Show events are handled by the TrayExitWatcher background thread,
        // which works even when the window is hidden and update() stops being called.
        if let Some(tray) = &self.tray {
            tray.poll(); // handles autostart toggle
        }

        let icon_profile = self.displayed_profile();
        if let Some(tray) = &mut self.tray {
            let running = self.is_running.load(Ordering::Acquire);
            tray.update(running, &icon_profile);
        }

        // Update window and taskbar icons when either running state or config changes.
        if self.taskbar.enabled() {
            let running = self.is_running.load(Ordering::Acquire);
            let name = icon_profile;
            let state = (running, name.clone());
            let needs_refresh = self.last_icon_state.as_ref() != Some(&state);
            let retry_ready = self
                .last_icon_attempt
                .as_ref()
                .map(|(attempted_state, attempted_at)| {
                    attempted_state != &state
                        || attempted_at.elapsed() >= TASKBAR_ICON_RETRY_INTERVAL
                })
                .unwrap_or(true);

            if needs_refresh && retry_ready {
                self.last_icon_attempt = Some((state.clone(), Instant::now()));
                let icon = create_window_icon(running);
                ctx.send_viewport_cmd(egui::ViewportCommand::Icon(Some(Arc::new(icon))));
                if self.taskbar.update(running, &name) {
                    self.last_icon_state = Some(state);
                }
            }
        }

        if self.close_save.is_none() {
            self.autosave_if_changed();
        }

        let tray_ready = self._tray_exit_watcher.is_available();
        if let Some((hide, reply)) = &self.close_save {
            let hide = *hide && tray_ready && !self.exit_requested.load(Ordering::Acquire);
            let result = match reply.try_recv() {
                Ok(value) => Some(value),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err("配置保存线程已停止".into()))
                }
            };
            if let Some(result) = result {
                self.close_save = None;
                match result {
                    Ok(()) if hide => {
                        crate::logging::log_event(
                            "window_close",
                            "hidden to tray; process remains running",
                        );
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                        crate::window::hide_own_main_window();
                    }
                    Ok(()) => {
                        self.close_confirmed = true;
                        if !ctx.input(|input| input.viewport().close_requested())
                            && !crate::window::request_own_main_window_close()
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        return;
                    }
                    Err(error) => {
                        self.exit_requested.store(false, Ordering::Release);
                        *self.status.write() = format!("关闭前保存失败：{error}");
                        show_main_window(ctx);
                        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                        return;
                    }
                }
            }
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            if self.close_confirmed {
                return;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.close_save.is_none() {
                self.cancel_capture();
                self.persist_window_state(ctx);
                let hide = tray_ready && !self.exit_requested.load(Ordering::Acquire);
                if !hide {
                    let _ = self.command_tx.send(AppCommand::Stop);
                }
                self.close_save = Some((hide, self.profiles.flush()));
            }
        }

        self.render_header(ctx);
        self.render_status_bar(ctx);
        if self.close_save.is_none() {
            self.render_settings(ctx);
            self.render_key_table(ctx);
        }

        let repaint_after = if self.close_save.is_some() {
            Duration::from_millis(25)
        } else if self.is_running.load(Ordering::Acquire)
            || self.key_capture.active_slot().is_some()
        {
            Duration::from_millis(200)
        } else {
            Duration::from_millis(750)
        };
        ctx.request_repaint_after(repaint_after);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_gui(
    config: Arc<RwLock<Config>>,
    preferences: Arc<RwLock<AppPreferences>>,
    command_tx: Sender<AppCommand>,
    is_running: Arc<AtomicBool>,
    key_running: Arc<RwLock<Vec<bool>>>,
    active_profile: Arc<RwLock<Option<String>>>,
    bound_window: Arc<WindowBinding>,
    status: Arc<RwLock<String>>,
    activation_handle: isize,
    started_by_autostart: bool,
    profiles: ProfileHandle,
) -> Result<(), eframe::Error> {
    let title = format!(
        "{} - {}",
        crate::obfstr!("调度器"),
        preferences.read().selected_config
    );
    let (width, height, pos_x, pos_y) = {
        let prefs = preferences.read();
        (
            prefs.window_width,
            prefs.window_height,
            prefs.window_x,
            prefs.window_y,
        )
    };

    let icon = Arc::new(create_window_icon(false));

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([width, height.min(700.0)])
        .with_min_inner_size([MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT])
        .with_title(title)
        .with_app_id(crate::APP_USER_MODEL_ID)
        .with_icon(icon);

    // Restore window position if previously saved
    if pos_x.is_finite() && pos_y.is_finite() {
        viewport = viewport.with_position([pos_x, pos_y]);
    }
    let key_capture = WindowKeyCapture::default();
    let window_messages = key_capture.clone();
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        event_loop_builder: Some(Box::new(move |builder| {
            builder.with_msg_hook(move |message| {
                // Winit supplies a live Win32 MSG before translating or dispatching it.
                let message = unsafe { &*message.cast::<MSG>() };
                window_messages.handle_message(message)
            });
        })),
        ..Default::default()
    };

    eframe::run_native(
        &crate::obfstr!("调度器"),
        options,
        Box::new(move |cc| {
            let window_handle = cc.window_handle()?;
            let RawWindowHandle::Win32(native) = window_handle.as_raw() else {
                return Err(std::io::Error::other("未获得调度器的 Windows 窗口句柄").into());
            };
            key_capture.attach(native.hwnd.get(), cc.egui_ctx.clone());
            crate::logging::log_event("renderer", "active=glow");
            install_chinese_font_fallback(&cc.egui_ctx);
            let app = AutoKeyApp::new(
                config,
                preferences,
                command_tx,
                key_capture,
                is_running,
                key_running,
                active_profile,
                bound_window,
                status,
                activation_handle,
                started_by_autostart,
                cc.egui_ctx.clone(),
                profiles,
            );
            Ok(Box::new(app))
        }),
    )
}
