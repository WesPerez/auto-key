//! Small non-activating status window. It has its own message loop so the main
//! editor can sleep in the tray. No timer runs while the overlay is hidden.
use crate::{config::AppPreferences, profiles::ProfileHandle};
use parking_lot::RwLock;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicIsize, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use windows::{
    core::w,
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
};

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static VISIBLE: AtomicBool = AtomicBool::new(false);
const SHOW: u32 = WM_APP + 90;
const TOGGLE: u32 = WM_APP + 91;
const WIDTH: i32 = 240;
const HEADER_HEIGHT: i32 = 62;
const VISIBLE_CARDS: usize = 3;
const CARD_HEIGHT: i32 = 44;
pub fn visible() -> bool {
    VISIBLE.load(Ordering::Acquire)
}
pub fn toggle() {
    let hwnd = WINDOW.load(Ordering::Acquire);
    if hwnd != 0 {
        let _ = unsafe { PostMessageW(HWND(hwnd as *mut _), TOGGLE, WPARAM(0), LPARAM(0)) };
    }
}
pub fn set_visible(show: bool) {
    let hwnd = WINDOW.load(Ordering::Acquire);
    if hwnd != 0 {
        let _ = unsafe {
            PostMessageW(
                HWND(hwnd as *mut _),
                SHOW,
                WPARAM(usize::from(show)),
                LPARAM(0),
            )
        };
    }
}
#[derive(Clone)]
pub struct Source {
    pub binding: Arc<crate::window::WindowBinding>,
    pub running: Arc<AtomicBool>,
    pub active_profile: Arc<RwLock<Option<String>>>,
    pub preferences: Arc<RwLock<AppPreferences>>,
    pub profiles: ProfileHandle,
    #[cfg(test)]
    pub test_cards: Option<Vec<Card>>,
}
#[derive(Clone, PartialEq, Eq)]
pub struct Card {
    pub title: String,
    pub detail: String,
    pub progress: String,
    pub active: bool,
}
impl Source {
    fn cards(&self) -> Vec<Card> {
        #[cfg(test)]
        if let Some(cards) = &self.test_cards {
            return cards.clone();
        }
        let views = crate::workflow::scheduler::RUNTIME.read();
        let mut ordered: Vec<_> = views.values().collect();
        ordered.sort_by_key(|v| !v.active);
        ordered
            .into_iter()
            .map(|v| Card {
                title: v.name.clone(),
                detail: if v.active && v.next_due.is_none() && v.step > 0 {
                    format!("{}/{}步 · {}", v.step, v.steps, v.activity(Instant::now()))
                } else if v.active && v.next_due.is_some_and(|due| due <= Instant::now()) {
                    "等待执行".into()
                } else {
                    v.activity(Instant::now())
                },
                progress: {
                    let label = if v.skipped > 0 { "执行" } else { "完成" };
                    v.total_runs.map_or_else(
                        || format!("{label}{}轮 · ∞", v.finished_rounds()),
                        |total| format!("{label}{}/{total}轮", v.finished_rounds()),
                    )
                },
                active: v.active,
            })
            .collect()
    }
    fn bound_title(&self) -> String {
        self.binding
            .snapshot()
            .map_or_else(|| "未绑定应用".into(), |s| s.target().title())
    }
    fn header(&self) -> (String, String) {
        let selected = self
            .active_profile
            .read()
            .clone()
            .unwrap_or_else(|| self.preferences.read().selected_config.clone());
        let names = self.profiles.names();
        let index = names
            .iter()
            .position(|n| n == &selected)
            .map_or(1, |i| i + 1);
        (
            format!(
                "按键 {}",
                if self.running.load(Ordering::Acquire) {
                    "运行中"
                } else {
                    "已停止"
                }
            ),
            format!("配置 {index}/{} · {selected}", names.len().max(1)),
        )
    }
}
pub struct Overlay {
    thread: Option<JoinHandle<()>>,
}
#[derive(Clone)]
struct WindowState {
    source: Source,
    cards: Vec<Card>,
    header: (String, String),
    master: bool,
    bound_title: String,
    scroll: usize,
    dpi: u32,
    moving: bool,
}
impl Overlay {
    pub fn start(source: Source) -> anyhow::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let thread =
            thread::Builder::new()
                .name("status-overlay".into())
                .spawn(move || unsafe {
                    // Keep HWND geometry, clipping and backing bitmap in physical
                    // pixels. Scale the 96-DPI drawing once, explicitly, on its DC.
                    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                    let class = w!("AutoKeyStatusOverlay");
                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(wndproc),
                        lpszClassName: class,
                        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                        ..Default::default()
                    };
                    RegisterClassW(&wc);
                    let position = source
                        .preferences
                        .read()
                        .overlay_position
                        .unwrap_or([40, 80]);
                    let state = Box::new(WindowState {
                        cards: source.cards(),
                        header: source.header(),
                        master: crate::resident::master_enabled(),
                        bound_title: source.bound_title(),
                        scroll: 0,
                        source,
                        dpi: 96,
                        moving: false,
                    });
                    let ptr = Box::into_raw(state);
                    let hwnd = CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                        class,
                        w!("AutoKey 状态"),
                        WS_POPUP,
                        position[0],
                        position[1],
                        WIDTH,
                        logical_height(0),
                        None,
                        None,
                        None,
                        Some(ptr as *const _),
                    );
                    let Ok(hwnd) = hwnd else {
                        drop(Box::from_raw(ptr));
                        let _ = tx.send(false);
                        return;
                    };
                    (*ptr).dpi = GetDpiForWindow(hwnd).max(96);
                    layout(hwnd, ptr, Some(position));
                    WINDOW.store(hwnd.0 as isize, Ordering::Release);
                    let restore_visible = (*ptr).source.preferences.read().overlay_visible;
                    if restore_visible && !crate::background_smoke() && !cfg!(test) {
                        // Restoring the HWND must never rewrite the stored preference.
                        apply_visibility(hwnd, ptr, true, false);
                    }
                    let _ = tx.send(true);
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    WINDOW.store(0, Ordering::Release);
                    VISIBLE.store(false, Ordering::Release);
                    drop(Box::from_raw(ptr));
                })?;
        anyhow::ensure!(rx.recv().unwrap_or(false), "无法创建状态悬浮窗");
        Ok(Self {
            thread: Some(thread),
        })
    }
}
impl Drop for Overlay {
    fn drop(&mut self) {
        let hwnd = WINDOW.load(Ordering::Acquire);
        if hwnd != 0 {
            let _ = unsafe { PostMessageW(HWND(hwnd as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lp.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    match msg {
        SHOW | TOGGLE => {
            let show = if msg == TOGGLE { !visible() } else { wp.0 != 0 };
            apply_visibility(hwnd, ptr, show, true);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            (*ptr).dpi = (wp.0 as u32 & 0xffff).max(96);
            let proposed = (lp.0 != 0).then(|| {
                let rect = &*(lp.0 as *const RECT);
                [rect.left, rect.top]
            });
            layout(hwnd, ptr, proposed);
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_ENTERSIZEMOVE => {
            (*ptr).moving = true;
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            (*ptr).moving = false;
            layout(hwnd, ptr, None);
            remember_position(hwnd, ptr);
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
            layout(hwnd, ptr, None);
            LRESULT(0)
        }
        WM_TIMER => {
            refresh(hwnd, ptr);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => {
            let mut point = POINT {
                x: (lp.0 as u16 as i16) as i32,
                y: ((lp.0 >> 16) as u16 as i16) as i32,
            };
            let _ = ScreenToClient(hwnd, &mut point);
            LRESULT(if point.y < scaled(HEADER_HEIGHT, (*ptr).dpi) {
                HTCAPTION
            } else {
                HTCLIENT
            } as isize)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) as u16 as i16) as i32;
            let state = &mut *ptr;
            let maximum = state.cards.len().saturating_sub(VISIBLE_CARDS);
            state.scroll = if delta > 0 {
                state.scroll.saturating_sub(1)
            } else {
                (state.scroll + 1).min(maximum)
            };
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_NCRBUTTONUP | WM_RBUTTONUP => {
            if let Ok(menu) = CreatePopupMenu() {
                let _ = AppendMenuW(menu, MF_STRING, 1, w!("隐藏悬浮窗"));
                let mut p = POINT::default();
                let _ = GetCursorPos(&mut p);
                if TrackPopupMenu(
                    menu,
                    TPM_RETURNCMD | TPM_RIGHTBUTTON,
                    p.x,
                    p.y,
                    0,
                    hwnd,
                    None,
                )
                .0 == 1
                {
                    set_visible(false);
                }
                let _ = DestroyMenu(menu);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let snapshot = (*ptr).clone();
            paint(dc, &snapshot);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_CLOSE => {
            remember_position(hwnd, ptr);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(hwnd, 1);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
unsafe fn apply_visibility(hwnd: HWND, ptr: *mut WindowState, show: bool, persist: bool) {
    if show && (crate::background_smoke() || cfg!(test)) {
        return;
    }
    if persist {
        let source = (*ptr).source.clone();
        let changed = {
            let mut preferences = source.preferences.write();
            let changed = preferences.overlay_visible != show;
            preferences.overlay_visible = show;
            changed
        };
        if changed {
            source.profiles.request_autosave();
        }
    }
    if show {
        refresh(hwnd, ptr);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(hwnd, 1, 250, None);
    } else {
        remember_position(hwnd, ptr);
        let _ = KillTimer(hwnd, 1);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    VISIBLE.store(IsWindowVisible(hwnd).as_bool(), Ordering::Release);
}

fn scaled(value: i32, dpi: u32) -> i32 {
    ((i64::from(value) * i64::from(dpi) + 48) / 96) as i32
}
fn logical_height(cards: usize) -> i32 {
    if cards == 0 {
        HEADER_HEIGHT + 24
    } else {
        HEADER_HEIGHT + cards.min(VISIBLE_CARDS) as i32 * CARD_HEIGHT + 4
    }
}

fn clamp_position(position: [i32; 2], width: i32, height: i32, work: RECT) -> [i32; 2] {
    [
        position[0].clamp(work.left, (work.right - width).max(work.left)),
        position[1].clamp(work.top, (work.bottom - height).max(work.top)),
    ]
}

unsafe fn layout(hwnd: HWND, ptr: *mut WindowState, position: Option<[i32; 2]>) {
    let dpi = (*ptr).dpi;
    let width = scaled(WIDTH, dpi);
    let height = scaled(logical_height((*ptr).cards.len()), dpi);
    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect).is_err() {
        return;
    }
    let mut point = position.unwrap_or([rect.left, rect.top]);
    if !(*ptr).moving {
        let monitor = MonitorFromPoint(
            POINT {
                x: point[0],
                y: point[1],
            },
            MONITOR_DEFAULTTONEAREST,
        );
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            point = clamp_position(point, width, height, info.rcWork);
        }
    }
    if rect.right - rect.left != width
        || rect.bottom - rect.top != height
        || rect.left != point[0]
        || rect.top != point[1]
    {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            point[0],
            point[1],
            width,
            height,
            SWP_NOACTIVATE,
        );
    }
    // A DPI change can reenter layout during SetWindowPos; never overwrite its
    // final physical clipping region with the outer call's stale dimensions.
    let mut client = RECT::default();
    let _ = GetClientRect(hwnd, &mut client);
    let radius = scaled(18, (*ptr).dpi);
    let region = CreateRoundRectRgn(0, 0, client.right + 1, client.bottom + 1, radius, radius);
    if SetWindowRgn(hwnd, region, true) == 0 {
        let _ = DeleteObject(region);
    }
}

unsafe fn remember_position(hwnd: HWND, ptr: *mut WindowState) {
    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect).is_ok() {
        let source = (*ptr).source.clone();
        let changed = {
            let mut preferences = source.preferences.write();
            let point = Some([rect.left, rect.top]);
            let changed = preferences.overlay_position != point;
            preferences.overlay_position = point;
            changed
        };
        if changed {
            source.profiles.request_autosave();
        }
    }
}
unsafe fn refresh(hwnd: HWND, ptr: *mut WindowState) {
    let (changed, resized) = {
        let state = &mut *ptr;
        let cards = state.source.cards();
        let header = state.source.header();
        let master = crate::resident::master_enabled();
        let bound_title = state.source.bound_title();
        let changed = cards != state.cards
            || header != state.header
            || master != state.master
            || bound_title != state.bound_title;
        let resized = logical_height(cards.len()) != logical_height(state.cards.len());
        state.cards = cards;
        state.header = header;
        state.master = master;
        state.bound_title = bound_title;
        state.scroll = state
            .scroll
            .min(state.cards.len().saturating_sub(VISIBLE_CARDS));
        (changed, resized)
    };
    if resized {
        layout(hwnd, ptr, None);
    }
    if changed {
        let _ = InvalidateRect(hwnd, None, false);
    }
}

fn color(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16))
}
#[allow(clippy::too_many_arguments)]
unsafe fn text(
    dc: HDC,
    x: i32,
    y: i32,
    width: i32,
    value: &str,
    size: i32,
    bold: bool,
    ink: COLORREF,
) {
    let font = CreateFontW(
        -size,
        0,
        0,
        0,
        if bold { 600 } else { 400 },
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_DEFAULT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        CLEARTYPE_QUALITY.0 as u32,
        0,
        w!("Microsoft YaHei UI"),
    );
    let old = SelectObject(dc, font);
    SetTextColor(dc, ink);
    SetBkMode(dc, TRANSPARENT);
    let mut chars: Vec<u16> = value.encode_utf16().collect();
    let mut rect = RECT {
        left: x,
        top: y,
        right: x + width,
        bottom: y + size + 9,
    };
    DrawTextW(
        dc,
        &mut chars,
        &mut rect,
        DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    SelectObject(dc, old);
    let _ = DeleteObject(font);
}
unsafe fn fill(dc: HDC, rect: RECT, ink: COLORREF) {
    let brush = CreateSolidBrush(ink);
    FillRect(dc, &rect, brush);
    let _ = DeleteObject(brush);
}
unsafe fn paint(dc: HDC, state: &WindowState) {
    let height = logical_height(state.cards.len());
    let pixel_width = scaled(WIDTH, state.dpi);
    let pixel_height = scaled(height, state.dpi);
    let mem = CreateCompatibleDC(dc);
    let bitmap = CreateCompatibleBitmap(dc, pixel_width, pixel_height);
    let old = SelectObject(mem, bitmap);
    let saved = SaveDC(mem);
    SetMapMode(mem, MM_ANISOTROPIC);
    let _ = SetWindowExtEx(mem, 96, 96, None);
    let _ = SetViewportExtEx(mem, state.dpi as i32, state.dpi as i32, None);
    fill(
        mem,
        RECT {
            left: 0,
            top: 0,
            right: WIDTH,
            bottom: height,
        },
        color(245, 248, 253),
    );
    fill(
        mem,
        RECT {
            left: 0,
            top: 0,
            right: 3,
            bottom: height,
        },
        color(62, 111, 210),
    );
    text(
        mem,
        12,
        5,
        216,
        &state.bound_title,
        12,
        true,
        color(48, 62, 83),
    );
    text(
        mem,
        12,
        23,
        90,
        &state.header.0,
        11,
        true,
        if state.source.running.load(Ordering::Acquire) {
            color(41, 109, 198)
        } else {
            color(89, 99, 117)
        },
    );
    text(
        mem,
        108,
        23,
        120,
        if state.master {
            "组合/连发 开"
        } else {
            "组合/连发 关"
        },
        11,
        true,
        if state.master {
            color(31, 144, 115)
        } else {
            color(180, 85, 85)
        },
    );
    text(
        mem,
        12,
        41,
        216,
        &state.header.1,
        11,
        false,
        color(105, 117, 137),
    );
    if state.cards.is_empty() {
        text(
            mem,
            12,
            HEADER_HEIGHT + 3,
            216,
            "暂无任务运行",
            12,
            false,
            color(130, 142, 160),
        );
    }
    for (i, card) in state
        .cards
        .iter()
        .skip(state.scroll)
        .take(VISIBLE_CARDS)
        .enumerate()
    {
        let y = HEADER_HEIGHT + i as i32 * CARD_HEIGHT;
        fill(
            mem,
            RECT {
                left: 8,
                top: y,
                right: WIDTH - 8,
                bottom: y + CARD_HEIGHT - 3,
            },
            color(255, 255, 255),
        );
        text(
            mem,
            12,
            y + 2,
            104,
            &card.title,
            12,
            true,
            if card.active {
                color(40, 91, 170)
            } else {
                color(100, 110, 127)
            },
        );
        text(
            mem,
            120,
            y + 3,
            108,
            &card.progress,
            11,
            false,
            color(120, 131, 148),
        );
        text(
            mem,
            12,
            y + 21,
            216,
            &card.detail,
            12,
            false,
            color(67, 79, 99),
        );
    }
    if state.cards.len() > VISIBLE_CARDS {
        let track = VISIBLE_CARDS as i32 * CARD_HEIGHT - 8;
        let thumb = (track * VISIBLE_CARDS as i32 / state.cards.len() as i32).max(10);
        let y = HEADER_HEIGHT
            + state.scroll as i32 * (track - thumb) / (state.cards.len() - VISIBLE_CARDS) as i32;
        fill(
            mem,
            RECT {
                left: WIDTH - 5,
                top: y,
                right: WIDTH - 2,
                bottom: y + thumb,
            },
            color(144, 164, 196),
        );
    }
    let _ = RestoreDC(mem, saved);
    let _ = BitBlt(dc, 0, 0, pixel_width, pixel_height, mem, 0, 0, SRCCOPY);
    SelectObject(mem, old);
    let _ = DeleteObject(bitmap);
    let _ = DeleteDC(mem);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn status_card_renders_offscreen_without_creating_a_window() {
        unsafe {
            for dpi in [96, 120, 144, 168, 192] {
                let width = scaled(WIDTH, dpi);
                let height = scaled(logical_height(2), dpi);
                let dc = CreateCompatibleDC(None);
                let mut bits = std::ptr::null_mut();
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width,
                        biHeight: -height,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let bitmap =
                    CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
                let old = SelectObject(dc, bitmap);
                let source = Source {
                    binding: Arc::new(crate::window::WindowBinding::default()),
                    test_cards: None,
                    running: Arc::new(AtomicBool::new(true)),
                    active_profile: Arc::new(RwLock::new(None)),
                    preferences: Arc::new(RwLock::new(AppPreferences::default())),
                    profiles: ProfileHandle::for_layout_test("日常"),
                };
                let state = WindowState {
                    dpi,
                    moving: false,
                    source,
                    master: true,
                    bound_title: "示例应用 · 多个任务".into(),
                    scroll: 0,
                    header: ("按键 运行中".into(), "配置 2/4  ·  日常".into()),
                    cards: vec![
                        Card {
                            title: "领取奖励".into(),
                            detail: "2/4步 · 寻找图像 · 2.4s".into(),
                            progress: "完成3/10轮".into(),
                            active: true,
                        },
                        Card {
                            title: "定时补充".into(),
                            detail: "轮次间隔 · 18.2s".into(),
                            progress: "完成6轮 · ∞".into(),
                            active: true,
                        },
                    ],
                };
                paint(dc, &state);
                let _ = GdiFlush();
                let pixels =
                    std::slice::from_raw_parts(bits as *const u8, (width * height * 4) as usize);
                let image = image::RgbaImage::from_fn(width as u32, height as u32, |x, y| {
                    let i = ((y * width as u32 + x) * 4) as usize;
                    image::Rgba([pixels[i + 2], pixels[i + 1], pixels[i], 255])
                });
                let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("target/workflow-preview");
                std::fs::create_dir_all(&path).unwrap();
                image
                    .save(path.join(format!("status-overlay-{dpi}.png")))
                    .unwrap();
                if dpi == 96 {
                    image.save(path.join("status-overlay.png")).unwrap();
                }
                // Check the far edge and the lower card: the canvas must extend
                // across the full physical canvas on high-DPI screens.
                assert_eq!(
                    image.get_pixel((width - 2) as u32, (height - 2) as u32).0,
                    [245, 248, 253, 255]
                );
                assert_eq!(
                    image
                        .get_pixel(
                            scaled(WIDTH - 10, dpi) as u32,
                            scaled(HEADER_HEIGHT + CARD_HEIGHT + 36, dpi) as u32
                        )
                        .0,
                    [255, 255, 255, 255]
                );
                assert!(image
                    .pixels()
                    .any(|p| p.0[2] > p.0[0] + 30u8.saturating_sub(p.0[0])));
                SelectObject(dc, old);
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(dc);
            }
        }
    }
    #[test]
    fn position_recovers_to_nearest_work_area_including_negative_monitors() {
        let work = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1040,
        };
        assert_eq!(clamp_position([-1800, 80], 540, 324, work), [-1800, 80]);
        assert_eq!(clamp_position([-20, 1000], 540, 324, work), [-540, 716]);
        assert_eq!(clamp_position([-6000, -500], 540, 324, work), [-1920, 0]);
    }
    #[test]
    fn hidden_overlay_has_no_activation_and_stops_its_thread() {
        let source = Source {
            binding: Arc::new(crate::window::WindowBinding::default()),
            test_cards: Some(
                (0..6)
                    .map(|i| Card {
                        title: format!("任务{i}"),
                        detail: "等待执行".into(),
                        progress: "完成0/3轮".into(),
                        active: true,
                    })
                    .collect(),
            ),
            running: Arc::new(AtomicBool::new(false)),
            active_profile: Arc::new(RwLock::new(None)),
            preferences: Arc::new(RwLock::new(AppPreferences::default())),
            profiles: ProfileHandle::for_layout_test("默认"),
        };
        let preferences = source.preferences.clone();
        let overlay = Overlay::start(source.clone()).unwrap();
        let raw = WINDOW.load(Ordering::Acquire);
        assert_ne!(raw, 0);
        unsafe {
            let old_dpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hwnd = HWND(raw as *mut _);
            assert!(!IsWindowVisible(hwnd).as_bool());
            assert_ne!(
                GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0,
                0
            );
            // Exercise state refresh and layout with the native HWND kept hidden.
            SendMessageW(hwnd, WM_TIMER, WPARAM(1), LPARAM(0));
            for dpi in [144, 96, 192, 120] {
                let rect = RECT {
                    left: 80,
                    top: 100,
                    right: 0,
                    bottom: 0,
                };
                SendMessageW(
                    hwnd,
                    WM_DPICHANGED,
                    WPARAM(dpi as usize | ((dpi as usize) << 16)),
                    LPARAM(&rect as *const _ as isize),
                );
                let mut before = RECT::default();
                GetClientRect(hwnd, &mut before).unwrap();
                assert_eq!(before.right, scaled(WIDTH, dpi));
                assert_eq!(before.bottom, scaled(logical_height(6), dpi));
                SendMessageW(hwnd, WM_ENTERSIZEMOVE, WPARAM(0), LPARAM(0));
                SendMessageW(hwnd, WM_EXITSIZEMOVE, WPARAM(0), LPARAM(0));
                SendMessageW(hwnd, WM_TIMER, WPARAM(1), LPARAM(0));
                let mut after = RECT::default();
                GetClientRect(hwnd, &mut after).unwrap();
                assert_eq!(before, after, "drag must not shrink client geometry");
                let region = CreateRectRgn(0, 0, 0, 0);
                assert_ne!(GetWindowRgn(hwnd, region).0, 0);
                let mut bounds = RECT::default();
                GetRgnBox(region, &mut bounds);
                assert_eq!(bounds.right, before.right);
                assert_eq!(bounds.bottom, before.bottom);
                let _ = DeleteObject(region);
            }
            assert!(!IsWindowVisible(hwnd).as_bool());
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowState;
            assert_eq!((*state).cards.len(), 6);
            for _ in 0..8 {
                SendMessageW(
                    hwnd,
                    WM_MOUSEWHEEL,
                    WPARAM(((-120i16) as u16 as usize) << 16),
                    LPARAM(0),
                );
            }
            assert_eq!((*state).scroll, 3);
            SendMessageW(hwnd, WM_MOUSEWHEEL, WPARAM(120usize << 16), LPARAM(0));
            assert_eq!((*state).scroll, 2);
            assert_eq!(preferences.read().overlay_position, Some([80, 100]));
            SetThreadDpiAwarenessContext(old_dpi);
        }
        preferences.write().overlay_visible = true;
        drop(overlay);
        assert_eq!(WINDOW.load(Ordering::Acquire), 0);
        assert!(!visible());
        assert!(
            preferences.read().overlay_visible,
            "closing process must not save hidden"
        );
        let overlay = Overlay::start(source).unwrap();
        unsafe {
            let old = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hwnd = HWND(WINDOW.load(Ordering::Acquire) as *mut _);
            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect).unwrap();
            assert_eq!([rect.left, rect.top], [80, 100]);
            SendMessageW(hwnd, SHOW, WPARAM(0), LPARAM(0));
            SetThreadDpiAwarenessContext(old);
        }
        assert!(!preferences.read().overlay_visible);
        drop(overlay);
    }
}
