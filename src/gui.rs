use crate::config::{
    supported_combo_key, AppPreferences, Config, KEY_SLOT_COUNT, MAX_COMBO_KEYS, MAX_DELAY_MS,
    MIN_DELAY_MS, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH,
};
use crate::hook::GlobalHooks;
use crate::icon::IconStatus;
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
use std::collections::BTreeMap;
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

#[cfg(test)]
mod layout_tests;

/// Keep numeric fields on the normal pointer, including while dragging outside
/// their bounds. Text editing retains its I-beam; window resize cursors are untouched.
pub(crate) fn normal_numeric_cursor(response: egui::Response) -> egui::Response {
    if response.hovered() || response.dragged() {
        response.ctx.output_mut(|output| {
            if matches!(
                output.cursor_icon,
                egui::CursorIcon::ResizeEast
                    | egui::CursorIcon::ResizeHorizontal
                    | egui::CursorIcon::ResizeWest
            ) {
                output.cursor_icon = egui::CursorIcon::Default;
            }
        });
    }
    response
}

const AUTOSAVE_INTERVAL: Duration = Duration::from_millis(750);
const TASKBAR_ICON_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const TRAY_ICON_SYNC_INTERVAL: Duration = Duration::from_secs(2);
const TRAY_NOTIFY_ID_SEARCH_LIMIT: u32 = 16;

const KEY_ROW_GAP: f32 = 2.5;
const CHINESE_FONT_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\NotoSansSC-VF.ttf",
    r"C:\Windows\Fonts\MiSans-Normal.ttf",
    r"C:\Windows\Fonts\msyh.ttf",
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\simhei.ttf",
    r"C:\Windows\Fonts\simsun.ttc",
];

const ACCENT_BLUE: egui::Color32 = egui::Color32::from_rgb(24, 99, 169);
const ACCENT_BLUE_DARK: egui::Color32 = egui::Color32::from_rgb(17, 75, 135);
const ACCENT_BLUE_SOFT: egui::Color32 = egui::Color32::from_rgb(225, 241, 255);
const APP_BG: egui::Color32 = egui::Color32::WHITE;
const PANEL_BG: egui::Color32 = egui::Color32::from_rgb(246, 251, 255);
const CARD_BG: egui::Color32 = egui::Color32::WHITE;
const CONTROL_BG: egui::Color32 = egui::Color32::from_rgb(242, 249, 255);
const HEADER_BG: egui::Color32 = egui::Color32::from_rgb(235, 246, 255);
const BORDER: egui::Color32 = egui::Color32::from_rgb(199, 222, 240);
const CONTROL_EDGE: egui::Color32 = egui::Color32::from_rgb(104, 139, 171);
const TEXT_PRIMARY: egui::Color32 = egui::Color32::from_rgb(24, 52, 79);
const TEXT_SECONDARY: egui::Color32 = egui::Color32::from_rgb(60, 91, 119);
const TEXT_MUTED: egui::Color32 = egui::Color32::from_rgb(84, 111, 134);
const MINT: egui::Color32 = egui::Color32::from_rgb(20, 109, 95);
const MINT_SOFT: egui::Color32 = egui::Color32::from_rgb(222, 246, 238);
const IRIS: egui::Color32 = egui::Color32::from_rgb(103, 82, 160);
const STOP_RED: egui::Color32 = egui::Color32::from_rgb(162, 58, 64);
const WARNING_ORANGE: egui::Color32 = egui::Color32::from_rgb(138, 75, 16);

// Keep one vertical list. Only the surrounding controls and row spacing adapt.
fn key_table_widths(available: f32) -> ([f32; 9], f32) {
    let gap = 6.0;
    let usable = available - gap * 8.0 - 3.0;
    let shares = [0.045, 0.15, 0.18, 0.15, 0.15, 0.085, 0.085, 0.085, 0.07];
    (shares.map(|share| (usable * share).floor()), gap)
}

const NAMED_COMBO_KEYS: &[(&str, u16)] = &[
    ("BACKSPACE", 0x08),
    ("TAB", 0x09),
    ("ENTER", 0x0D),
    ("ESC", 0x1B),
    ("SPACE", 0x20),
    ("PAGEUP", 0x21),
    ("PAGEDOWN", 0x22),
    ("END", 0x23),
    ("HOME", 0x24),
    ("LEFT", 0x25),
    ("UP", 0x26),
    ("RIGHT", 0x27),
    ("DOWN", 0x28),
    ("INSERT", 0x2D),
    ("DELETE", 0x2E),
    ("NUMMUL", 0x6A),
    ("NUMADD", 0x6B),
    ("NUMSUB", 0x6D),
    ("NUMDOT", 0x6E),
    ("NUMDIV", 0x6F),
];

fn combo_key_token(vk: u16) -> String {
    if matches!(vk, 0x30..=0x39 | 0x41..=0x5A) {
        char::from(vk as u8).to_string()
    } else if (0x60..=0x69).contains(&vk) {
        format!("NUM{}", vk - 0x60)
    } else if (0x70..=0x87).contains(&vk) {
        format!("F{}", vk - 0x70 + 1)
    } else if let Some((name, _)) = NAMED_COMBO_KEYS.iter().find(|(_, code)| *code == vk) {
        (*name).to_owned()
    } else {
        format!("VK{vk:02X}")
    }
}

fn combo_sequence(prefix: &[u16], trigger: u16) -> String {
    prefix
        .iter()
        .copied()
        .chain(Some(trigger))
        .map(combo_key_token)
        .collect::<Vec<_>>()
        .join(" → ")
}

struct ComboEdit {
    row: usize,
    trigger: u16,
    keys: Vec<u16>,
    capture_index: Option<usize>,
    error: String,
    min_intervals_ms: BTreeMap<u16, u32>,
}

impl ComboEdit {
    fn capture_tag(&self) -> u64 {
        0x434F_4D42_0000_0000 | self.row as u64
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsPane {
    Run,
    Target,
    Profile,
}

impl SettingsPane {
    fn name(self) -> &'static str {
        match self {
            Self::Run => "运行设置",
            Self::Target => "发送目标",
            Self::Profile => "配置档",
        }
    }
}

fn settings_popup_id() -> egui::Id {
    egui::Id::new("settings_detail")
}

fn settings_trigger(ui: &mut egui::Ui, pane: SettingsPane) {
    let id = settings_popup_id();
    let selected = ui
        .ctx()
        .data(|data| data.get_temp::<(SettingsPane, egui::Rect)>(id))
        .is_some_and(|(open, _)| open == pane);
    let response = ui.add(egui::Button::new(pane.name()).selected(selected));
    if response.clicked() {
        ui.ctx().data_mut(|data| {
            if selected {
                data.remove::<(SettingsPane, egui::Rect)>(id);
            } else {
                data.insert_temp(id, (pane, response.rect));
            }
        });
    }
}

fn create_window_icon(status: IconStatus) -> egui::IconData {
    let rgba = crate::icon::render_icon_rgba_unbadged(status);
    egui::IconData {
        width: crate::icon::ICON_SIZE as u32,
        height: crate::icon::ICON_SIZE as u32,
        rgba,
    }
}

fn install_chinese_font_fallback(ctx: &egui::Context) {
    // egui 0.29 clones owned font bytes for each DPI and again for the parser.
    // One process-lifetime allocation lets all contexts/parsers borrow the same font.
    static FONT: std::sync::OnceLock<Option<Box<[u8]>>> = std::sync::OnceLock::new();
    let Some(bytes) = FONT
        .get_or_init(|| {
            CHINESE_FONT_CANDIDATES
                .iter()
                .find_map(|path| fs::read(path).ok())
                .map(Vec::into_boxed_slice)
        })
        .as_deref()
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
        egui::FontData::from_static(bytes),
    );

    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        if let Some(family_fonts) = fonts.families.get_mut(&family) {
            family_fonts.push("chinese_fallback".to_owned());
        }
    }

    ctx.set_fonts(fonts);
}

/// Native widget states are shared by buttons, number fields, text edits and popups.
fn setup_visuals(ctx: &egui::Context) {
    // A system theme change must not swap our controls back to the OS dark palette.
    ctx.set_theme(egui::Theme::Light);
    let mut visuals = egui::Visuals::light();
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT_PRIMARY);
    for (state, fill, edge, ink, weight) in [
        (
            &mut visuals.widgets.inactive,
            CONTROL_BG,
            CONTROL_EDGE,
            TEXT_PRIMARY,
            1.0,
        ),
        (
            &mut visuals.widgets.hovered,
            ACCENT_BLUE_SOFT,
            ACCENT_BLUE,
            ACCENT_BLUE_DARK,
            1.5,
        ),
        (
            &mut visuals.widgets.active,
            egui::Color32::from_rgb(204, 232, 255),
            ACCENT_BLUE,
            ACCENT_BLUE_DARK,
            2.0,
        ),
        (
            &mut visuals.widgets.open,
            ACCENT_BLUE_SOFT,
            ACCENT_BLUE,
            ACCENT_BLUE_DARK,
            1.5,
        ),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = egui::Stroke::new(weight, edge);
        state.fg_stroke = egui::Stroke::new(1.5, ink);
        state.rounding = egui::Rounding::same(6.0);
        state.expansion = 0.0;
    }
    visuals.selection.bg_fill = ACCENT_BLUE_SOFT;
    visuals.selection.stroke = egui::Stroke::new(1.5, ACCENT_BLUE);
    visuals.panel_fill = APP_BG;
    visuals.window_fill = CARD_BG;
    visuals.window_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.window_rounding = egui::Rounding::same(10.0);
    visuals.menu_rounding = egui::Rounding::same(7.0);
    visuals.faint_bg_color = PANEL_BG;
    visuals.extreme_bg_color = CARD_BG;
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(6.0, 4.0);
        style.spacing.button_padding = egui::vec2(9.0, 3.0);
        style.spacing.interact_size = egui::vec2(36.0, 25.0);
    });
}

fn settings_panel_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(PANEL_BG)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .rounding(egui::Rounding::same(10.0))
        .inner_margin(egui::Margin::symmetric(10.0, 4.0))
}

fn subtle_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(text).rounding(egui::Rounding::same(6.0))
}

fn keycap(
    ui: &mut egui::Ui,
    width: f32,
    key: &crate::config::KeyConfig,
    capturing: bool,
) -> egui::Response {
    let text = if capturing {
        "请按键…"
    } else {
        &key.key_name
    };
    ui.add_sized(
        [width, ui.spacing().interact_size.y],
        |ui: &mut egui::Ui| {
            let widgets = &mut ui.visuals_mut().widgets;
            let ink = if capturing {
                for state in [
                    &mut widgets.inactive,
                    &mut widgets.hovered,
                    &mut widgets.active,
                ] {
                    state.weak_bg_fill = ACCENT_BLUE;
                    state.bg_stroke = egui::Stroke::new(2.0, ACCENT_BLUE_DARK);
                }
                CARD_BG
            } else if key.vk_code != 0 {
                widgets.inactive.weak_bg_fill = ACCENT_BLUE_SOFT;
                widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(207, 232, 253);
                ACCENT_BLUE_DARK
            } else {
                TEXT_SECONDARY
            };
            ui.add(egui::Button::new(egui::RichText::new(text).size(13.0).color(ink)).truncate())
        },
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .on_hover_text(if capturing {
        "按下新键录入，Esc 清空；再点一次取消"
    } else if key.vk_code == 0 {
        "点此设置按键"
    } else {
        text
    })
}

fn mode_check(
    ui: &mut egui::Ui,
    width: f32,
    checked: &mut bool,
    ink: egui::Color32,
    tint: egui::Color32,
) -> egui::Response {
    ui.add_sized(
        [width, ui.spacing().interact_size.y],
        |ui: &mut egui::Ui| {
            let states = &mut ui.visuals_mut().widgets;
            for (state, emphasized) in [
                (&mut states.inactive, false),
                (&mut states.hovered, true),
                (&mut states.active, true),
            ] {
                state.rounding = egui::Rounding::same(4.0);
                if *checked {
                    state.bg_fill = if emphasized { ink } else { tint };
                    state.bg_stroke.color = ink;
                    state.fg_stroke =
                        egui::Stroke::new(2.0, if emphasized { CARD_BG } else { ink });
                }
            }
            ui.checkbox(checked, "")
        },
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn action_button(ui: &mut egui::Ui, running: bool) -> egui::Response {
    let (label, base, hover) = if running {
        ("停止", STOP_RED, egui::Color32::from_rgb(136, 40, 51))
    } else {
        ("启动", ACCENT_BLUE, ACCENT_BLUE_DARK)
    };
    ui.scope(|ui| {
        let widgets = &mut ui.visuals_mut().widgets;
        for (state, fill) in [
            (&mut widgets.inactive, base),
            (&mut widgets.hovered, hover),
            (&mut widgets.active, hover),
        ] {
            state.weak_bg_fill = fill;
            state.bg_stroke = egui::Stroke::new(1.0, fill);
        }
        ui.add(
            egui::Button::new(egui::RichText::new(label).strong().color(CARD_BG))
                .min_size(egui::vec2(76.0, ui.spacing().interact_size.y))
                .rounding(egui::Rounding::same(8.0)),
        )
    })
    .inner
}

fn section_title(ui: &mut egui::Ui, title: &str, accent: egui::Color32, hint: Option<&str>) {
    ui.horizontal(|ui| {
        let (marker, _) = ui.allocate_exact_size(egui::vec2(3.0, 12.0), egui::Sense::hover());
        ui.painter().rect_filled(marker, 2.0, accent);
        ui.label(
            egui::RichText::new(title)
                .size(14.0)
                .strong()
                .color(TEXT_PRIMARY),
        );
        if let Some(hint) = hint {
            ui.label(egui::RichText::new(hint).size(11.0).color(TEXT_SECONDARY));
        }
    });
}

fn status_chip(ui: &mut egui::Ui, text: &str, ink: egui::Color32, fill: egui::Color32) {
    egui::Frame::none()
        .fill(fill)
        .rounding(egui::Rounding::same(12.0))
        .inner_margin(egui::Margin::symmetric(8.0, 2.0))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(12.0).strong().color(ink));
        });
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
    context.data_mut(|data| {
        data.insert_temp(egui::Id::new("main_window_explicitly_shown"), true);
    });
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
    last_state: Option<(IconStatus, String)>,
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

    fn state_changed(&self, status: IconStatus, config_name: &str) -> bool {
        self.last_state
            .as_ref()
            .is_none_or(|(last_status, last_name)| {
                *last_status != status || last_name != config_name
            })
    }

    fn refresh(&mut self, status: IconStatus, config_name: &str) {
        self.refresh_with(status, config_name, update_shell_tray_icon);
    }

    fn refresh_with(
        &mut self,
        status: IconStatus,
        config_name: &str,
        publish: impl FnOnce(isize, Option<u32>, isize, &str) -> Option<u32>,
    ) {
        let state_changed = self.state_changed(status, config_name);
        if !state_changed && self.last_refresh.elapsed() < TRAY_ICON_SYNC_INTERVAL {
            return;
        }

        if state_changed || self.hicon.is_none() {
            let rgba = crate::icon::render_icon_rgba(status, config_name);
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
        let automatic = if status.running {
            "自动运行中"
        } else {
            "自动已停止"
        };
        let tooltip = format!("{} - {config_name} - {automatic}", crate::obfstr!("调度器"));
        if let Some(id) = publish(self.hwnd, self.notify_id, hicon, &tooltip) {
            self.notify_id = Some(id);
        }
        self.last_state = Some((status, config_name.to_owned()));
        self.last_refresh = Instant::now();
    }
}

#[cfg(test)]
#[test]
fn background_tray_refresh_notices_repeat_palette_changes_without_a_frame() {
    let mut sync = TrayIconStateSync::new(42);
    let enabled = IconStatus {
        running: true,
        repeat_enabled: true,
    };
    let disabled = IconStatus {
        repeat_enabled: false,
        ..enabled
    };
    let publish = |hwnd, cached_id, hicon, tooltip: &str| {
        assert_eq!(hwnd, 42);
        assert_eq!(cached_id, None);
        assert_ne!(hicon, 0);
        assert!(tooltip.contains("config12"));
        assert!(tooltip.contains("自动运行中"));
        Some(7)
    };
    sync.refresh_with(enabled, "config12", publish);
    let enabled_icon = sync.hicon.unwrap();
    sync.refresh_with(enabled, "config12", |_, _, _, _| {
        panic!("unchanged status should use the refresh interval")
    });
    sync.refresh_with(disabled, "config12", |hwnd, cached_id, hicon, tooltip| {
        assert_eq!(hwnd, 42);
        assert_eq!(cached_id, Some(7));
        assert_ne!(hicon, enabled_icon);
        assert!(tooltip.contains("config12"));
        assert!(tooltip.contains("自动运行中"));
        Some(7)
    });
    assert_eq!(sync.last_state, Some((disabled, "config12".into())));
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

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        egui_ctx: egui::Context,
        exit_requested: Arc<AtomicBool>,
        tray_window: Option<isize>,
        autostart_menu: Option<(isize, u32)>,
        overlay_menu: Option<(isize, u32)>,
        is_running: Arc<AtomicBool>,
        workflow_running: Arc<AtomicBool>,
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
                let mut last_repeat_enabled = crate::resident::master_enabled();
                let mut last_autostart_state = None;
                let mut last_overlay_state = None;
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
                        let repeat_enabled = crate::resident::master_enabled();
                        if last_repeat_enabled != repeat_enabled {
                            last_repeat_enabled = repeat_enabled;
                            egui_ctx.request_repaint();
                        }
                        let icon_status = IconStatus {
                            running: is_running.load(Ordering::Acquire)
                                || workflow_running.load(Ordering::Acquire),
                            repeat_enabled,
                        };
                        let name = active_profile
                            .read()
                            .clone()
                            .unwrap_or_else(|| preferences.read().selected_config.clone());
                        sync.refresh(icon_status, &name);
                    }

                    if let Some((menu, command)) = overlay_menu {
                        let shown = crate::overlay::visible();
                        if last_overlay_state != Some(shown)
                            && crate::tray::sync_overlay_check((menu, command), shown)
                        {
                            last_overlay_state = Some(shown);
                        }
                    }

                    // Poll tray icon events (double-click to show)
                    while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                        if matches!(
                            event,
                            TrayIconEvent::Click { .. } | TrayIconEvent::DoubleClick { .. }
                        ) {
                            crate::autostart::refresh_status();
                        }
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
                        } else if id_str == "overlay" {
                            last_overlay_state = None;
                            crate::overlay::toggle();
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
    tasks: Arc<RwLock<crate::workflow::TaskBook>>,
    workflow_tab: bool,
    workflow_editor: crate::workflow::ui::Editor,
    monitor_editor: crate::monitor::ui::Editor,
    config: Arc<RwLock<Config>>,
    preferences: Arc<RwLock<AppPreferences>>,
    command_tx: Sender<AppCommand>,
    is_running: Arc<AtomicBool>,
    key_running: Arc<RwLock<Vec<bool>>>,
    active_profile: Arc<RwLock<Option<String>>>,
    workflow_running: Arc<AtomicBool>,
    workflow_status: Arc<RwLock<String>>,
    workflow_profile: Arc<RwLock<Option<String>>>,
    bound_window: Arc<WindowBinding>,
    status: Arc<RwLock<String>>,
    _activation_wake: ActivationWake,
    profile_name_edit: String,
    show_window_selector: bool,
    available_windows: Vec<WindowInfo>,
    key_capture: WindowKeyCapture,
    combo_edit: Option<ComboEdit>,
    close_save: Option<(bool, Receiver<Result<(), String>>)>,
    close_confirmed: bool,
    placement_checked: bool,
    tray: Option<TrayController>,
    last_icon_state: Option<(IconStatus, String)>,
    last_icon_attempt: Option<((IconStatus, String), Instant)>,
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
        tasks: Arc<RwLock<crate::workflow::TaskBook>>,
        config: Arc<RwLock<Config>>,
        preferences: Arc<RwLock<AppPreferences>>,
        command_tx: Sender<AppCommand>,
        key_capture: WindowKeyCapture,
        is_running: Arc<AtomicBool>,
        key_running: Arc<RwLock<Vec<bool>>>,
        active_profile: Arc<RwLock<Option<String>>>,
        workflow_running: Arc<AtomicBool>,
        workflow_status: Arc<RwLock<String>>,
        workflow_profile: Arc<RwLock<Option<String>>>,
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
            tray.as_ref().map(TrayController::overlay_menu),
            is_running.clone(),
            workflow_running.clone(),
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
            tasks,
            workflow_tab: false,
            workflow_editor: Default::default(),
            monitor_editor: Default::default(),
            preferences,
            command_tx,
            is_running,
            key_running,
            active_profile,
            workflow_running,
            workflow_status,
            workflow_profile,
            bound_window,
            status,
            _activation_wake: ActivationWake::spawn(activation_handle, egui_context),
            profile_name_edit,
            show_window_selector: false,
            available_windows: Vec::new(),
            key_capture,
            combo_edit: None,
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
            self.combo_edit = None;
            // Task drafts are independent of the automatic-key profile.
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

    fn render_header(&mut self, ctx: &egui::Context) {
        let short = ctx.screen_rect().height() < 590.0;
        egui::TopBottomPanel::top("header")
            .exact_height(if short { 33.0 } else { 43.0 })
            .frame(
                egui::Frame::none()
                    .fill(HEADER_BG)
                    .inner_margin(egui::Margin::symmetric(12.0, 3.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let (mark, _) = ui.allocate_exact_size(
                        egui::Vec2::splat(if short { 23.0 } else { 29.0 }),
                        egui::Sense::hover(),
                    );
                    let p = ui.painter();
                    p.rect_filled(mark, 7.0, ACCENT_BLUE);
                    let face = egui::Rect::from_center_size(mark.center(), egui::vec2(17.0, 12.0));
                    p.rect_stroke(face, 2.5, egui::Stroke::new(1.4, CARD_BG));
                    for dx in [-4.5, 0.0, 4.5] {
                        p.circle_filled(mark.center() + egui::vec2(dx, -2.0), 1.0, CARD_BG);
                    }
                    p.line_segment(
                        [
                            mark.center() + egui::vec2(-4.0, 2.4),
                            mark.center() + egui::vec2(4.0, 2.4),
                        ],
                        egui::Stroke::new(1.3, CARD_BG),
                    );
                    for (tab, label, running, shortcut) in [
                        (false, "自动按键", self.is_running.load(Ordering::Acquire), "左 Alt"),
                        (true, "任务编排", self.workflow_running.load(Ordering::Acquire), "独立任务快捷键"),
                    ] {
                        let selected = self.workflow_tab == tab;
                        let button = egui::Button::new(egui::RichText::new(label).color(TEXT_PRIMARY))
                            .fill(if running { ACCENT_BLUE_SOFT } else { egui::Color32::WHITE })
                            .stroke(egui::Stroke::new(if selected { 1.5 } else { 1.0 },
                                if selected { ACCENT_BLUE } else { BORDER }));
                        if ui.add(button).on_hover_text(format!("{shortcut} 启停；{}", if running { "正在运行" } else { "未运行" })).clicked() {
                            if !tab { self.workflow_editor.suspend(); }
                            self.cancel_capture();
                            self.workflow_tab = tab;
                        }
                    }
                    if short {
                        ui.add_space(6.0);
                        self.settings_strip(ui, true);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let running = if self.workflow_tab { self.workflow_running.load(Ordering::Acquire) }
                            else { self.is_running.load(Ordering::Acquire) };
                        if ui
                            .add_enabled_ui(running || !self.workflow_tab || !self.workflow_editor.busy(), |ui| {
                                action_button(ui, running)
                            })
                            .inner
                            .on_hover_text(
                                "仅启停当前模块。自动按键：左 Alt；任务编排：各任务独立快捷键。两个模块可同时运行。",
                            )
                            .clicked()
                        {
                            let _ = self.command_tx.send(if running {
                                if self.workflow_tab { AppCommand::StopWorkflow } else { AppCommand::StopAutomatic }
                            } else if self.workflow_tab {
                                AppCommand::StartWorkflow
                            } else {
                                AppCommand::Start
                            });
                        }
                    });
                });
            });
    }

    fn settings_strip(&mut self, ui: &mut egui::Ui, short: bool) {
        if self.workflow_tab {
            settings_trigger(ui, SettingsPane::Target);
            ui.label(
                egui::RichText::new("独立任务库")
                    .size(12.0)
                    .color(TEXT_SECONDARY),
            );
            if ui.button("悬浮状态").clicked() {
                crate::overlay::toggle();
            }
            return;
        }
        settings_trigger(ui, SettingsPane::Run);
        if !short {
            ui.label(
                egui::RichText::new(if self.config.read().independent_loop {
                    "独立循环"
                } else {
                    "顺序循环"
                })
                .size(12.0)
                .color(TEXT_SECONDARY),
            );
        }
        ui.separator();
        settings_trigger(ui, SettingsPane::Target);
        if !short {
            let bound = self.bound_window.snapshot();
            let title = bound
                .as_ref()
                .map(|s| s.target().title())
                .filter(|s| !s.is_empty());
            let name = title.as_deref().unwrap_or(if bound.is_some() {
                "已绑定"
            } else {
                "未绑定"
            });
            ui.add_sized(
                [100.0, 22.0],
                egui::Label::new(egui::RichText::new(name).color(if bound.is_some() {
                    MINT
                } else {
                    TEXT_MUTED
                }))
                .truncate(),
            )
            .on_hover_text(name);
        }
        ui.separator();
        settings_trigger(ui, SettingsPane::Profile);
        self.profile_selector(ui, if short { 114.0 } else { 134.0 });
        ui.label(
            egui::RichText::new("Ctrl+Z 切换，左 Alt 启停")
                .size(11.0)
                .color(TEXT_SECONDARY),
        );
    }

    fn render_settings(&mut self, ctx: &egui::Context) {
        let height = ctx.screen_rect().height();
        if height >= 840.0 && !self.workflow_tab {
            egui::TopBottomPanel::top("full_settings")
                .frame(
                    egui::Frame::none()
                        .fill(APP_BG)
                        .inner_margin(egui::Margin::symmetric(10.0, 4.0)),
                )
                .show(ctx, |ui| {
                    ui.columns(3, |cols| {
                        for (column, pane, accent) in [
                            (0, SettingsPane::Run, ACCENT_BLUE),
                            (1, SettingsPane::Target, MINT),
                            (2, SettingsPane::Profile, IRIS),
                        ] {
                            settings_panel_frame().show(&mut cols[column], |ui| {
                                ui.set_width(ui.available_width());
                                section_title(
                                    ui,
                                    pane.name(),
                                    accent,
                                    (pane == SettingsPane::Profile)
                                        .then_some("Ctrl+Z 切换，左 Alt 启停"),
                                );
                                match pane {
                                    SettingsPane::Run => self.render_run_settings(ui),
                                    SettingsPane::Target => self.render_target_settings(ui),
                                    SettingsPane::Profile => {
                                        self.render_profile_settings(ui);
                                        ui.horizontal(|ui| {
                                            ui.label("切换配置:");
                                            self.profile_selector(ui, ui.available_width() - 2.0);
                                        });
                                    }
                                }
                            });
                        }
                    });
                });
            ctx.data_mut(|data| data.remove::<(SettingsPane, egui::Rect)>(settings_popup_id()));
        } else {
            if height >= 590.0 {
                egui::TopBottomPanel::top("settings_strip")
                    .frame(
                        egui::Frame::none()
                            .fill(PANEL_BG)
                            .inner_margin(egui::Margin::symmetric(12.0, 4.0)),
                    )
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| self.settings_strip(ui, false));
                    });
            }
            self.render_settings_popup(ctx);
        }
        self.render_window_selector(ctx);
    }

    fn render_settings_popup(&mut self, ctx: &egui::Context) {
        let id = settings_popup_id();
        let Some((pane, anchor)) = ctx.data(|data| data.get_temp::<(SettingsPane, egui::Rect)>(id))
        else {
            return;
        };
        let nested = ctx.memory(|m| m.any_popup_open());
        let mut open = true;
        let response = egui::Window::new(pane.name())
            .id(id.with("window"))
            .open(&mut open)
            .fixed_pos(anchor.left_bottom() + egui::vec2(0.0, 3.0))
            .default_width(248.0)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| match pane {
                SettingsPane::Run => self.render_run_settings(ui),
                SettingsPane::Target => self.render_target_settings(ui),
                SettingsPane::Profile => self.render_profile_settings(ui),
            });
        let outside = ctx.input(|i| {
            i.pointer.any_click()
                && i.pointer.interact_pos().is_some_and(|p| {
                    !anchor.contains(p)
                        && response
                            .as_ref()
                            .is_some_and(|r| !r.response.rect.contains(p))
                })
        });
        if !open
            || self.show_window_selector
            || (!nested
                && !ctx.memory(|m| m.any_popup_open())
                && (outside || ctx.input(|i| i.key_pressed(egui::Key::Escape))))
        {
            ctx.data_mut(|data| data.remove::<(SettingsPane, egui::Rect)>(id));
        }
    }

    fn render_run_settings(&mut self, ui: &mut egui::Ui) {
        let mut config = self.config.write();
        ui.checkbox(&mut config.independent_loop, "独立循环模式")
            .on_hover_text("开启后每个自动按键独立循环，关闭后按顺序逐键执行");
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("最大循环次数:").color(TEXT_SECONDARY));
            crate::gui::normal_numeric_cursor(
                ui.add(
                    egui::DragValue::new(&mut config.max_loops)
                        .range(-1..=1_000_000)
                        .speed(1),
                ),
            );
            ui.label(
                egui::RichText::new("−1 为无限")
                    .size(11.0)
                    .color(TEXT_MUTED),
            );
        });
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("全局随机延迟:").color(TEXT_SECONDARY));
            crate::gui::normal_numeric_cursor(
                ui.add(
                    egui::DragValue::new(&mut config.global_random_delay)
                        .range(0..=5000)
                        .speed(10),
                ),
            );
            ui.label(egui::RichText::new("ms").size(11.0).color(TEXT_MUTED));
        });
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("连发间隔:").color(TEXT_SECONDARY));
            if crate::gui::normal_numeric_cursor(
                ui.add(
                    egui::DragValue::new(&mut config.rapid_interval_ms)
                        .range(MIN_DELAY_MS..=MAX_DELAY_MS)
                        .speed(1),
                ),
            )
            .on_hover_text("手动长按和自动长按时，重复发送按键或组合的间隔")
            .changed()
            {
                crate::resident::settings_changed();
            }
            ui.label(egui::RichText::new("ms").size(11.0).color(TEXT_MUTED));
        });
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("时序变化级别:").color(TEXT_SECONDARY));
            egui::ComboBox::from_id_salt("timing_level")
                .selected_text(match config.timing_variation_level {
                    0 => "0 - 基础",
                    1 => "1 - 标准",
                    _ => "2 - 拟人",
                })
                .show_ui(ui, |ui| {
                    for (value, label) in [(0, "0 - 基础"), (1, "1 - 标准"), (2, "2 - 拟人")]
                    {
                        ui.selectable_value(&mut config.timing_variation_level, value, label);
                    }
                });
        });
    }

    fn render_target_settings(&mut self, ui: &mut egui::Ui) {
        let bound = self.bound_window.snapshot();
        if let Some(snapshot) = bound {
            let target = snapshot.target();
            let title = target.title();
            let title = if title.is_empty() {
                format!("{:#x}", target.hwnd())
            } else {
                title
            };
            let valid = target.validate();
            ui.label(
                egui::RichText::new(if valid {
                    "已绑定窗口"
                } else {
                    "绑定窗口已失效"
                })
                .strong()
                .size(12.0)
                .color(if valid { MINT } else { STOP_RED }),
            );
            ui.add(egui::Label::new(&title).truncate())
                .on_hover_text(&title);
            if ui.add(subtle_button("解除绑定")).clicked() {
                self.bound_window.clear();
                let _ = self.command_tx.send(AppCommand::BindingChanged);
                *self.status.write() = "已解除窗口绑定".to_owned();
            }
        } else {
            let hint = if GlobalHooks::mouse_available() {
                "按住右键，移到目标窗口后松开"
            } else {
                "右键拖动不可用，可从列表绑定"
            };
            ui.label(egui::RichText::new(hint).size(12.0).color(TEXT_SECONDARY));
            if ui
                .add(subtle_button("选择窗口…"))
                .on_hover_text("从当前窗口列表中选择发送目标")
                .clicked()
            {
                self.show_window_selector = true;
                self.available_windows = enumerate_windows();
            }
        }
    }

    fn render_window_selector(&mut self, ctx: &egui::Context) {
        if self.show_window_selector {
            egui::Window::new("选择目标窗口")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(300.0)
                        .show(ui, |ui| {
                            for window in &self.available_windows {
                                if ui.add(subtle_button(&window.title)).clicked() {
                                    match self.bound_window.bind_candidate(window.hwnd) {
                                        Ok(snapshot) => {
                                            let _ =
                                                self.command_tx.send(AppCommand::BindingChanged);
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
    }

    fn render_profile_settings(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("名称:").color(TEXT_SECONDARY));
            ui.add(
                egui::TextEdit::singleline(&mut self.profile_name_edit)
                    .desired_width(ui.available_width()),
            );
        });
        ui.horizontal(|ui| {
            if ui.add(subtle_button("保存")).clicked() {
                self.cancel_capture();
                self.profiles.save_as(self.profile_name_edit.clone());
            }
            if ui.add(subtle_button("加载")).clicked() {
                self.cancel_capture();
                self.profiles.load(self.profile_name_edit.clone());
            }
            if ui
                .add(egui::Button::new(
                    egui::RichText::new("删除").color(STOP_RED),
                ))
                .clicked()
            {
                self.cancel_capture();
                self.profiles.delete(self.profile_name_edit.clone());
            }
        });
    }

    fn profile_selector(&mut self, ui: &mut egui::Ui, width: f32) {
        let current = self.preferences.read().selected_config.clone();
        let mut selected = current.clone();
        egui::ComboBox::from_id_salt("config_selector")
            .width(width)
            .truncate()
            .selected_text(&current)
            .show_ui(ui, |ui| {
                for name in self.profiles.names() {
                    ui.selectable_value(&mut selected, name.clone(), name);
                }
            })
            .response
            .on_hover_text(&current);
        if selected != current {
            self.cancel_capture();
            self.combo_edit = None;
            self.profiles.load(selected);
        }
    }

    fn render_combo_editor(&mut self, ctx: &egui::Context) {
        let Some(mut edit) = self.combo_edit.take() else {
            return;
        };
        let tag = edit.capture_tag();
        if let Some(key) = self.key_capture.take_external(tag) {
            if let Some(index) = edit.capture_index.take() {
                edit.error = if !supported_combo_key(key) {
                    "此按键不能用于组合".into()
                } else if key == edit.trigger {
                    "前置键不能与主键相同".into()
                } else if edit
                    .keys
                    .iter()
                    .enumerate()
                    .any(|(i, vk)| i != index && *vk == key)
                {
                    "前置键不能重复".into()
                } else {
                    if let Some(existing) = edit.keys.get_mut(index) {
                        *existing = key;
                    } else if edit.keys.len() < MAX_COMBO_KEYS {
                        edit.keys.push(key);
                    }
                    String::new()
                };
            }
        }
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        egui::Window::new(format!("{} 键的组合", combo_key_token(edit.trigger)))
            .id(egui::Id::new("combo_editor"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 86.0))
            .show(ctx, |ui| {
                ui.set_min_width(300.0);
                ui.label("前置键（按下顺序）");
                ui.small("点击添加或某个按键，再按一次要录入的键。上下箭头调整顺序。");
                let mut remove = None;
                let mut move_key = None;
                for (index, key) in edit.keys.iter().copied().enumerate() {
                    ui.push_id(index, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(format!("{}.", index + 1));
                            let recording = self.key_capture.external_active(tag) && edit.capture_index == Some(index);
                            if ui.button(if recording { "请按一个键…".into() } else { crate::hotkey::key_display_name(key) }).clicked()
                                && self.key_capture.arm_external(tag) {
                                    edit.capture_index = Some(index);
                                    edit.error.clear();
                            }
                            if ui.add_enabled(index > 0, subtle_button("↑")).clicked() {
                                move_key = Some((index, index - 1));
                            }
                            if ui.add_enabled(index + 1 < edit.keys.len(), subtle_button("↓")).clicked() {
                                move_key = Some((index, index + 1));
                            }
                            if ui.add(subtle_button("删除")).clicked() {
                                remove = Some(index);
                            }
                        });
                    });
                }
                if let Some(index) = remove {
                    self.key_capture.cancel_external(tag);
                    edit.capture_index = None;
                    edit.keys.remove(index);
                }
                if let Some((from, to)) = move_key {
                    self.key_capture.cancel_external(tag);
                    edit.capture_index = None;
                    edit.keys.swap(from, to);
                }
                ui.horizontal(|ui| {
                    let recording = self.key_capture.external_active(tag) && edit.capture_index == Some(edit.keys.len());
                    if ui.add_enabled(edit.keys.len() < MAX_COMBO_KEYS, subtle_button(if recording { "请按一个键…" } else { "＋ 添加按键" })).clicked()
                        && self.key_capture.arm_external(tag) {
                            edit.capture_index = Some(edit.keys.len());
                            edit.error.clear();
                    }
                    if self.key_capture.external_active(tag) && ui.add(subtle_button("取消录制")).clicked() {
                        self.key_capture.cancel_external(tag);
                        edit.capture_index = None;
                    }
                });
                if !edit.error.is_empty() {
                    ui.colored_label(STOP_RED, &edit.error);
                }
                if !edit.keys.is_empty() {
                        ui.label(combo_sequence(&edit.keys, edit.trigger));
                        egui::Grid::new("combo_min_intervals")
                            .num_columns(2)
                            .min_col_width(100.0)
                            .show(ui, |ui| {
                                ui.label("按键");
                                ui.label("最短间隔（秒）").on_hover_text(
                                    "距离上次按下不足此间隔时，本轮组合跳过该键。其他成员和独立行照常发送。0 表示不限。",
                                );
                                ui.end_row();
                                for vk in edit.keys.iter().copied().chain(Some(edit.trigger)) {
                                    ui.label(combo_key_token(vk));
                                    ui.push_id(vk, |ui| {
                                        let interval = edit.min_intervals_ms.entry(vk).or_default();
                                        crate::gui::normal_numeric_cursor(ui.add(
                                            egui::DragValue::from_get_set(|seconds| {
                                                if let Some(seconds) = seconds {
                                                    *interval = (seconds * 1000.0).round() as u32;
                                                }
                                                f64::from(*interval) / 1000.0
                                            })
                                            .range(0.0..=f64::from(MAX_DELAY_MS) / 1000.0)
                                            .speed(0.1)
                                            .custom_formatter(|seconds, _| {
                                                format!("{seconds:.3}")
                                                    .trim_end_matches('0')
                                                    .trim_end_matches('.')
                                                    .to_owned()
                                            }),
                                        ));
                                    });
                                    ui.end_row();
                                }
                            });
                } else {
                        ui.label(format!("仅 {}", combo_key_token(edit.trigger)));
                }
                ui.horizontal(|ui| {
                    save = ui.add_enabled(!self.key_capture.external_active(tag), subtle_button("保存组合")).clicked();
                    if ui.add(subtle_button("清空")).clicked() {
                        self.key_capture.cancel_external(tag);
                        edit.capture_index = None;
                        edit.keys.clear();
                        edit.min_intervals_ms.clear();
                    }
                    cancel = ui.add(subtle_button("取消")).clicked();
                });
            });
        if save {
            self.key_capture.cancel_external(tag);
            let keys = edit.keys;
            let mut config = self.config.write();
            if let Some(row) = config
                .keys
                .get_mut(edit.row)
                .filter(|row| row.vk_code == edit.trigger)
            {
                if row.combo_prefix.is_empty() && !keys.is_empty() {
                    row.combo_enabled = true;
                    row.rapid_fire = true;
                }
                row.combo_prefix = keys;
                row.combo_min_interval_ms = edit.min_intervals_ms;
                row.sanitize_combo();
                crate::resident::settings_changed();
            }
        } else if open && !cancel && !ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.combo_edit = Some(edit);
        } else {
            self.key_capture.cancel_external(tag);
        }
    }

    fn render_key_table(&mut self, ctx: &egui::Context) {
        self.monitor_editor.show(
            ctx,
            &self.config,
            &self.preferences.read().selected_config,
            self.key_capture.active_slot().is_some() || self.combo_edit.is_some(),
        );
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(APP_BG)
                    .inner_margin(egui::Margin::symmetric(10.0, 0.0)),
            )
            .show(ctx, |ui| {
                ui.add_space(if ctx.screen_rect().height() < 590.0 {
                    1.0
                } else {
                    4.0
                });
                egui::ScrollArea::horizontal().id_salt("automatic_table_horizontal").auto_shrink([false, false]).show(ui, |ui| {
                    ui.set_min_width(850.0);
                    let (enabled_count, rapid_count) = {
                        let config = self.config.read();
                        (
                            config
                                .keys
                                .iter()
                                .filter(|k| k.enabled && k.vk_code != 0)
                                .count(),
                            config
                                .keys
                                .iter()
                                .filter(|k| {
                                    (k.rapid_fire || !k.active_combo_prefix().is_empty()) && k.vk_code != 0
                                })
                                .count(),
                        )
                    };
                    let short = ctx.screen_rect().height() < 590.0;
                    if short {
                        ui.spacing_mut().interact_size.y = 19.0;
                        ui.spacing_mut().button_padding.y = 1.0;
                    }
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("按键调度")
                                .size(16.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            egui::RichText::new(format!("{KEY_SLOT_COUNT} 个槽位"))
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                        let master = crate::resident::master_enabled();
                        let label = if master {
                            "连发与组合：开"
                        } else {
                            "连发与组合：关"
                        };
                        if ui
                            .add(subtle_button(label).selected(master))
                            .on_hover_text("Ctrl+Shift+Z 切换连发和组合，自动调度独立启停")
                            .clicked()
                        {
                            crate::resident::toggle_master();
                        }
                        ui.label(
                            egui::RichText::new("Ctrl+Shift+Z")
                                .size(11.0)
                                .color(TEXT_SECONDARY),
                        );
                        ui.label(
                            egui::RichText::new(format!("{rapid_count} 个手动键"))
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                        status_chip(
                            ui,
                            &format!("自动 {enabled_count}"),
                            ACCENT_BLUE_DARK,
                            ACCENT_BLUE_SOFT,
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(subtle_button("反选"))
                                .on_hover_text("反选已设置按键的「启用」，不改变连发")
                                .clicked()
                            {
                                for key in &mut self.config.write().keys {
                                    key.enabled = key.vk_code != 0 && !key.enabled;
                                }
                            }
                            if ui
                                .add(subtle_button("全选"))
                                .on_hover_text("启用所有已设置的按键，不改变连发")
                                .clicked()
                            {
                                for key in &mut self.config.write().keys {
                                    key.enabled = key.vk_code != 0;
                                }
                            }
                        });
                    });
                    let budget = (ui.available_height() - 3.0) / (KEY_SLOT_COUNT + 1) as f32;
                    let gap = if budget < 22.0 { 1.0 } else { KEY_ROW_GAP };
                    let row_height = (budget - gap).clamp(15.0, 32.0).floor();
                    ui.spacing_mut().interact_size.y = row_height;
                    ui.spacing_mut().icon_width = row_height.min(16.0) - 1.0;
                    ui.spacing_mut().icon_width_inner = 9.0;
                    ui.spacing_mut().button_padding =
                        egui::vec2(3.0, if row_height < 21.0 { 0.0 } else { 1.0 });

                    let show_run_indicators = self
                        .active_profile
                        .read()
                        .as_ref()
                        .is_some_and(|name| name == &self.preferences.read().selected_config);
                    let config = self.config.read();
                    let key_running = self.key_running.read();
                    let mut edits = Vec::new();
                    let mut combo_edit = None;
                    let (widths, column_gap) = key_table_widths(ui.available_width());
                    let headers = [
                        "#",
                        "按键",
                        "组合设置",
                        "基础延迟(ms)",
                        "随机范围(ms)",
                        "组合",
                        "连发",
                        "启用",
                        "状态",
                    ];
                    let capturing = self.key_capture.active_slot();
                    egui::Grid::new("key_table")
                        .with_row_color(move |row, _| {
                            if row == 0 {
                                Some(HEADER_BG)
                            } else if capturing == Some(row - 1) {
                                Some(ACCENT_BLUE_SOFT)
                            } else if row % 2 == 0 {
                                Some(PANEL_BG)
                            } else {
                                None
                            }
                        })
                        .min_col_width(0.0)
                        .min_row_height(row_height)
                        .spacing(egui::vec2(column_gap, gap))
                        .show(ui, |ui| {
                            for (text, width) in headers.into_iter().zip(widths) {
                                ui.add_sized(
                                    [width, row_height],
                                    egui::Label::new(
                                        egui::RichText::new(text).strong().size(12.0).color(
                                            match text {
                                                "组合" => IRIS,
                                                "连发" => MINT,
                                                "启用" => ACCENT_BLUE_DARK,
                                                _ => TEXT_SECONDARY,
                                            },
                                        ),
                                    )
                                    .extend(),
                                );
                            }
                            ui.end_row();

                            for (index, key) in config.keys.iter().enumerate().take(KEY_SLOT_COUNT)
                            {
                                let is_capturing = capturing == Some(index);
                                let is_manual = (key.rapid_fire || !key.active_combo_prefix().is_empty())
                                    && crate::resident::active(index);
                                let is_auto = show_run_indicators
                                    && key_running.get(index).copied().unwrap_or(false);
                                ui.add_sized(
                                    [widths[0], row_height],
                                    egui::Label::new(
                                        egui::RichText::new((index + 1).to_string())
                                            .size(13.0)
                                            .color(TEXT_SECONDARY),
                                    ),
                                );

                                if keycap(ui, widths[1], key, is_capturing).clicked() {
                                    if is_capturing {
                                        self.cancel_capture();
                                    } else if !self.key_capture.arm(index) {
                                        *self.status.write() =
                                            "请先让调度器窗口获得焦点，再点击按键槽录入".into();
                                    }
                                }

                                let combo_text = if key.combo_prefix.is_empty() {
                                    "设置…".to_owned()
                                } else {
                                    combo_sequence(&key.combo_prefix, key.vk_code)
                                };
                                let combo_button = subtle_button(&combo_text).truncate();
                                if ui
                                    .add_sized([widths[2], row_height], |ui: &mut egui::Ui| {
                                        ui.add_enabled(key.vk_code != 0, combo_button)
                                    })
                                    .on_hover_text(if key.combo_prefix.is_empty() {
                                        if key.vk_code == 0 {
                                            "请先设置主键"
                                        } else {
                                            "设置在主键前依次按下的键"
                                        }
                                    } else {
                                        &combo_text
                                    })
                                    .clicked()
                                {
                                    self.cancel_capture();
                                    combo_edit = Some(ComboEdit {
                                        row: index,
                                        trigger: key.vk_code,
                                        min_intervals_ms: key.combo_min_interval_ms.clone(),
                                        keys: key.combo_prefix.clone(),
                                        capture_index: None,
                                        error: String::new(),
                                    });
                                }

                                let mut base_delay = key.base_delay;
                                crate::gui::normal_numeric_cursor(ui.add_sized(
                                    [widths[3], row_height],
                                    egui::DragValue::new(&mut base_delay)
                                        .range(MIN_DELAY_MS..=MAX_DELAY_MS)
                                        .speed(10),
                                ))
                                .on_hover_text("本行自动调度的基础周期，组合按整轮计算。拖动调整，点击可输入毫秒数。");

                                let mut random_range = key.random_range;
                                crate::gui::normal_numeric_cursor(ui.add_sized(
                                    [widths[4], row_height],
                                    egui::DragValue::new(&mut random_range)
                                        .range(0..=MAX_DELAY_MS)
                                        .speed(10),
                                ))
                                .on_hover_text("本行自动周期的随机范围，会与全局随机延迟相加。拖动调整，点击可输入毫秒数。");

                                let has_combo = !key.combo_prefix.is_empty();
                                let mut combo = has_combo && key.combo_enabled;
                                ui.add_enabled_ui(has_combo, |ui| {
                                    mode_check(ui, widths[5], &mut combo, IRIS, PANEL_BG)
                                })
                                .inner
                                .on_hover_text("勾选后使用已设组合，取消后只发送主键。自动调度下次启动时生效。")
                                .on_disabled_hover_text("先在「组合设置」中添加前置键");
                                let mut rapid_fire = key.rapid_fire;
                                mode_check(ui, widths[6], &mut rapid_fire, MINT, MINT_SOFT)
                                    .on_hover_text(
                                    "自动每次触发主键至少按住1秒，再次触发会续期；组合前置键每轮短按释放。手动按住时按连发间隔补发，松开即停。",
                                );
                                let mut enabled = key.enabled;
                                mode_check(
                                    ui,
                                    widths[7],
                                    &mut enabled,
                                    ACCENT_BLUE,
                                    ACCENT_BLUE_SOFT,
                                )
                                .on_hover_text("让这一行参与自动调度，由启动按钮或左 Alt 控制。");
                                if base_delay != key.base_delay
                                    || random_range != key.random_range
                                    || enabled != key.enabled
                                    || rapid_fire != key.rapid_fire
                                    || (has_combo && combo != key.combo_enabled)
                                {
                                    edits.push((
                                        index,
                                        base_delay,
                                        random_range,
                                        if has_combo { combo } else { key.combo_enabled },
                                        rapid_fire,
                                        enabled,
                                    ));
                                }

                                let (indicator, color, hint) = if is_manual {
                                    ("●", MINT, "正在手动连发")
                                } else if is_auto {
                                    ("●", ACCENT_BLUE, "正在自动调度")
                                } else {
                                    ("○", TEXT_MUTED, "当前未发送")
                                };
                                ui.add_sized(
                                    [widths[8], row_height],
                                    egui::Label::new(
                                        egui::RichText::new(indicator).size(14.0).color(color),
                                    ),
                                )
                                .on_hover_text(hint);
                                ui.end_row();
                            }
                        });
                    drop(key_running);
                    drop(config);
                    if combo_edit.is_some() {
                        self.combo_edit = combo_edit;
                    }
                    if !edits.is_empty() {
                        let mut config = self.config.write();
                        for (index, base_delay, random_range, combo_enabled, rapid_fire, enabled) in edits {
                            if let Some(key) = config.keys.get_mut(index) {
                                key.base_delay = base_delay;
                                key.random_range = random_range;
                                key.enabled = enabled;
                                key.combo_enabled = combo_enabled;
                                key.rapid_fire = rapid_fire;
                            }
                        }
                        crate::resident::settings_changed();
                    }
                });
            });
        self.render_combo_editor(ctx);
    }

    fn render_status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_bar")
            .exact_height(if ctx.screen_rect().height() < 590.0 {
                22.0
            } else {
                26.0
            })
            .frame(
                egui::Frame::none()
                    .fill(PANEL_BG)
                    .stroke(egui::Stroke::new(1.0, BORDER))
                    .inner_margin(egui::Margin::symmetric(12.0, 1.0)),
            )
            .show(ctx, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !GlobalHooks::keyboard_available() {
                        status_chip(
                            ui,
                            "左 Alt、连发不可用",
                            WARNING_ORANGE,
                            egui::Color32::from_rgb(255, 244, 232),
                        );
                    }
                    let active_profile = if self.workflow_tab {
                        self.workflow_profile.read()
                    } else {
                        self.active_profile.read()
                    };
                    if let Some(name) = active_profile.as_ref() {
                        if name != &self.preferences.read().selected_config {
                            status_chip(ui, &format!("正在执行: {name}"), MINT, MINT_SOFT);
                        }
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let status = if self.workflow_tab {
                            self.workflow_status.read()
                        } else {
                            self.status.read()
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&*status)
                                    .size(12.0)
                                    .color(TEXT_SECONDARY),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&*status);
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
        if !self.placement_checked {
            self.placement_checked = crate::window::check_own_window_placement();
        }

        let requested_show = || {
            ctx.data(|data| {
                data.get_temp::<bool>(egui::Id::new("main_window_explicitly_shown"))
                    .unwrap_or(false)
            })
        };
        if self.autostart_hide_at.is_some() && requested_show() {
            self.autostart_hide_at = None;
        } else if self
            .autostart_hide_at
            .is_some_and(|hide_at| Instant::now() >= hide_at)
        {
            self.key_capture.cancel_unfinished();
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            crate::window::hide_own_main_window();
            self.autostart_hide_at = None;
            crate::logging::log_event("autostart", "main viewport hidden after first render");
            // An explicit restore may have raced with the startup hide.
            if requested_show() {
                show_main_window(ctx);
            }
        }

        self.key_capture.update(&self.config);

        // Poll tray events for autostart toggle only.
        // Exit and Show events are handled by the TrayExitWatcher background thread,
        // which works even when the window is hidden and update() stops being called.
        if let Some(tray) = &self.tray {
            tray.poll(); // handles autostart toggle
        }

        let icon_status = IconStatus {
            running: self.is_running.load(Ordering::Acquire)
                || self.workflow_running.load(Ordering::Acquire),
            repeat_enabled: crate::resident::master_enabled(),
        };
        let state = (icon_status, self.displayed_profile());
        let needs_refresh = self.last_icon_state.as_ref() != Some(&state);
        let retry_ready =
            self.last_icon_attempt
                .as_ref()
                .is_none_or(|(attempted_state, attempted_at)| {
                    attempted_state != &state
                        || attempted_at.elapsed() >= TASKBAR_ICON_RETRY_INTERVAL
                });

        if needs_refresh && retry_ready {
            self.last_icon_state = None;
            self.last_icon_attempt = Some((state.clone(), Instant::now()));
            if self.taskbar.update(icon_status, &state.1) {
                self.last_icon_state = Some(state);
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
            if self.workflow_tab {
                crate::monitor::ui::suspend_paste();
                self.workflow_editor.show(
                    ctx,
                    &mut self.tasks.write(),
                    &self.bound_window,
                    self.workflow_running.load(Ordering::Acquire),
                    "",
                    &self.command_tx,
                    &self.key_capture,
                );
                crate::workflow::shortcut::publish(&self.tasks.read());
            } else {
                self.render_key_table(ctx);
            }
        }
        let repaint_after = if self.close_save.is_some() {
            Duration::from_millis(25)
        } else if self.is_running.load(Ordering::Acquire)
            || self.workflow_running.load(Ordering::Acquire)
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
    tasks: Arc<RwLock<crate::workflow::TaskBook>>,
    config: Arc<RwLock<Config>>,
    preferences: Arc<RwLock<AppPreferences>>,
    command_tx: Sender<AppCommand>,
    is_running: Arc<AtomicBool>,
    key_running: Arc<RwLock<Vec<bool>>>,
    active_profile: Arc<RwLock<Option<String>>>,
    workflow_running: Arc<AtomicBool>,
    workflow_status: Arc<RwLock<String>>,
    workflow_profile: Arc<RwLock<Option<String>>>,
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

    let icon = Arc::new(create_window_icon(IconStatus {
        running: false,
        repeat_enabled: crate::resident::master_enabled(),
    }));

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([width, height.min(700.0)])
        .with_min_inner_size([MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT])
        .with_title(title)
        .with_app_id(crate::APP_USER_MODEL_ID)
        .with_icon(icon);
    // Explicit isolated smoke runs must never activate or expose a desktop window.
    if crate::background_smoke() {
        viewport = viewport.with_active(false).with_visible(false);
    }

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
            let mut releases = crate::raw_release::RawReleases::default();
            builder.with_msg_hook(move |message| {
                // Winit supplies a live Win32 MSG before translating or dispatching it.
                let message = unsafe { &*message.cast::<MSG>() };
                crate::workflow::ui::native_message(message);
                crate::monitor::ui::native_message(message);
                releases.message(message);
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
            if let Err(error) = crate::raw_release::enable_background_keyboard() {
                crate::logging::log_error("raw_release", &error);
            }
            crate::logging::log_event("renderer", "active=glow");
            setup_visuals(&cc.egui_ctx);
            install_chinese_font_fallback(&cc.egui_ctx);
            let app = AutoKeyApp::new(
                tasks,
                config,
                preferences,
                command_tx,
                key_capture,
                is_running,
                key_running,
                active_profile,
                workflow_running,
                workflow_status,
                workflow_profile,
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
