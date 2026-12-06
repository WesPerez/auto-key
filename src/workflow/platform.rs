//! Window Weaver's client-only capture and descendant mouse routing, adapted to AutoKey.
use crate::window::{BindingSnapshot, BoundWindow, WindowBinding};
use anyhow::{bail, ensure, Context, Result};
use image::RgbaImage;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    Storage::Xps::*,
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

const MAX_PIXELS: u64 = 8_500_000;
static CAPTURE_BUSY: AtomicBool = AtomicBool::new(false);
struct Dpi(DPI_AWARENESS_CONTEXT);
impl Dpi {
    fn enter() -> Self {
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
    #[cfg(test)]
    fn for_window(hwnd: HWND) -> Result<Self> {
        let context = unsafe { GetWindowDpiAwarenessContext(hwnd) };
        ensure!(!context.0.is_null(), "无法读取目标 DPI 上下文");
        let previous = unsafe { SetThreadDpiAwarenessContext(context) };
        ensure!(!previous.0.is_null(), "无法切换目标坐标上下文");
        Ok(Self(previous))
    }
}
impl Drop for Dpi {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}
struct Busy<'a>(&'a AtomicBool);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn acquire_capture(busy: &AtomicBool, mut wait: impl FnMut() -> Result<()>) -> Result<Busy<'_>> {
    loop {
        wait()?;
        if busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Ok(Busy(busy));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct CancelCapture(Arc<AtomicBool>);
impl Drop for CancelCapture {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn transient_capture_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let code = cause
            .downcast_ref::<windows::core::Error>()
            .map(|e| e.code().0 as u32)
            .or_else(|| match cause.downcast_ref::<xcap::XCapError>() {
                Some(xcap::XCapError::WindowsCoreError(e)) => Some(e.code().0 as u32),
                _ => None,
            });
        matches!(code, Some(0x800700AA | 0x80070020 | 0x887A000A))
    })
}

fn retry_capture<T>(
    mut capture: impl FnMut() -> Result<T>,
    mut wait: impl FnMut(u32) -> Result<()>,
) -> Result<T> {
    for attempt in 0..3 {
        wait(0)?;
        match capture() {
            Ok(frame) => return Ok(frame),
            Err(error) if attempt < 2 && transient_capture_error(&error) => {
                crate::logging::log_event(
                    "workflow_capture",
                    &format!(
                        "stage=wgc event=busy_retry attempt={} error={error:#}",
                        attempt + 1
                    ),
                );
                wait(50 * (attempt + 1))?;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

pub fn client_size(target: &BoundWindow) -> Result<(u32, u32)> {
    let _dpi = Dpi::enter();
    ensure!(target.validate(), "绑定窗口已失效");
    let hwnd = HWND(target.hwnd() as *mut _);
    ensure!(
        !unsafe { IsIconic(hwnd).as_bool() },
        "目标窗口已最小化，请先还原"
    );
    let mut r = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut r)?;
    }
    ensure!(
        r.right > 0 && r.bottom > 0 && (r.right as u64) * (r.bottom as u64) <= MAX_PIXELS,
        "客户区为空或超过 850 万像素上限"
    );
    Ok((r.right as u32, r.bottom as u32))
}

/// At most one native capture can be outstanding, even if the target hangs.
pub fn capture(
    binding: &Arc<WindowBinding>,
    snapshot: &BindingSnapshot,
    mut check: impl FnMut() -> Result<()>,
) -> Result<RgbaImage> {
    let started = Instant::now();
    check()?;
    ensure!(binding.is_current(snapshot), "绑定窗口已更改");
    let deadline = Instant::now() + Duration::from_secs(4);
    let busy = acquire_capture(&CAPTURE_BUSY, || {
        check()?;
        ensure!(binding.is_current(snapshot), "等待截图期间绑定窗口已更改");
        ensure!(
            Instant::now() < deadline,
            "截图资源持续占用（4 秒），已停止等待"
        );
        Ok(())
    })?;
    let (tx, rx) = mpsc::sync_channel(1);
    let target = snapshot.target().clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel = CancelCapture(cancelled.clone());
    let log_context = crate::logging::current_task_step();
    let spawn = std::thread::Builder::new()
        .name("workflow-capture".into())
        .spawn(move || {
            let _log_context = log_context.map(|(id, step)| crate::logging::task_step(id, step));
            let mut check_native = || {
                ensure!(!cancelled.load(Ordering::Acquire), "截图已取消");
                ensure!(Instant::now() < deadline, "窗口截图超时（4 秒）");
                Ok(())
            };
            let result = capture_native(&target, &mut check_native);
            if let Err(error) = &result {
                crate::logging::log_error(
                    "workflow_capture",
                    &format!("stage=capture root={:x} error={error:#}", target.hwnd()),
                );
            }
            drop(busy);
            let _ = tx.send(result);
        });
    if let Err(error) = spawn {
        // The rejected closure drops its lease. Do not clear the flag again:
        // another waiting caller may already have acquired the next lease.
        return Err(error.into());
    }
    loop {
        check()?;
        ensure!(binding.is_current(snapshot), "截图期间绑定已更改");
        match rx.recv_timeout(Duration::from_millis(15)) {
            Ok(image) => {
                check()?;
                ensure!(binding.is_current(snapshot), "截图期间绑定已更改");
                match &image {
                    Ok(frame) => crate::logging::log_event(
                        "workflow_capture_result",
                        &format!(
                            "event=frame_ready root={:x} generation={} frame={}x{} elapsed_ms={}",
                            snapshot.target().hwnd(),
                            snapshot.generation(),
                            frame.width(),
                            frame.height(),
                            started.elapsed().as_millis()
                        ),
                    ),
                    Err(error) => crate::logging::log_error(
                        "workflow_capture_result",
                        &format!(
                            "stage=capture root={:x} generation={} elapsed_ms={} error={error:#}",
                            snapshot.target().hwnd(),
                            snapshot.generation(),
                            started.elapsed().as_millis()
                        ),
                    ),
                }
                return image;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("截图线程已停止"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                ensure!(Instant::now() < deadline, "窗口截图超时（4 秒）")
            }
        }
    }
}

fn frame_bounds(hwnd: HWND) -> Result<RECT> {
    use windows::Win32::Graphics::Dwm::*;
    let mut rect = RECT::default();
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )?;
    }
    ensure!(
        rect.right > rect.left
            && rect.bottom > rect.top
            && (rect.right - rect.left) as u64 * (rect.bottom - rect.top) as u64
                <= MAX_PIXELS + 2_000_000,
        "窗口外框过大或为空"
    );
    Ok(rect)
}

fn capture_native(
    target: &BoundWindow,
    check: &mut impl FnMut() -> Result<()>,
) -> Result<RgbaImage> {
    check()?;
    let _dpi = Dpi::enter();
    let size = client_size(target)?;
    let hwnd = HWND(target.hwnd() as *mut _);
    ensure!(
        !unsafe { IsHungAppWindow(hwnd).as_bool() },
        "目标窗口无响应"
    );
    let outer = frame_bounds(hwnd)?;
    let mut origin = POINT::default();
    unsafe {
        ensure!(
            ClientToScreen(hwnd, &mut origin).as_bool(),
            "客户区坐标读取失败"
        );
    }
    let wgc = retry_capture(
        || -> Result<RgbaImage> {
            let window = xcap::Window::all()
                .context("WGC 枚举窗口失败")?
                .into_iter()
                .find(|w| w.id().ok() == Some(target.hwnd() as u32))
                .context("WGC 未找到窗口")?;
            let image = window.capture_image().context("WGC 取帧失败")?;
            ensure!(
                image.width() as u64 * image.height() as u64 <= MAX_PIXELS + 2_000_000,
                "截图过大"
            );
            // Fail closed on scaled/cropped WGC surfaces; native fallback uses exact client pixels.
            ensure!(
                image.dimensions()
                    == (
                        (outer.right - outer.left) as u32,
                        (outer.bottom - outer.top) as u32
                    ),
                "WGC 外框比例变化"
            );
            let (x, y) = (origin.x - outer.left, origin.y - outer.top);
            ensure!(
                x >= 0
                    && y >= 0
                    && x as u32 + size.0 <= image.width()
                    && y as u32 + size.1 <= image.height(),
                "WGC 客户区越界"
            );
            Ok(image::imageops::crop_imm(&image, x as u32, y as u32, size.0, size.1).to_image())
        },
        |ms| {
            let until = Instant::now() + Duration::from_millis(u64::from(ms));
            loop {
                check()?;
                let remaining = until.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(());
                }
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
        },
    );
    let image = match wgc {
        Ok(image) => {
            crate::logging::log_event(
                "workflow_capture",
                &format!("stage=wgc root={:x} event=frame_captured", target.hwnd()),
            );
            image
        }
        Err(wgc) => {
            check()?;
            crate::logging::log_event(
                "workflow_capture",
                &format!(
                    "stage=wgc root={:x} event=fallback_to_printwindow error={wgc:#}",
                    target.hwnd()
                ),
            );
            let image = print_client(hwnd, size)
                .with_context(|| format!("WGC: {wgc:#}; 原生截图也失败"))?;
            crate::logging::log_event(
                "workflow_capture",
                &format!(
                    "stage=printwindow root={:x} event=frame_captured",
                    target.hwnd()
                ),
            );
            image
        }
    };
    check()?;
    let after = frame_bounds(hwnd)?;
    let mut after_origin = POINT::default();
    unsafe {
        ensure!(
            ClientToScreen(hwnd, &mut after_origin).as_bool(),
            "客户区坐标读取失败"
        );
    }
    ensure!(
        target.validate()
            && client_size(target)? == size
            && outer == after
            && origin == after_origin,
        "截图期间窗口位置或尺寸改变，请重试"
    );
    Ok(image)
}

struct Gdi {
    hwnd: HWND,
    source: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}
impl Drop for Gdi {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_invalid() {
                SelectObject(self.memory, self.previous);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap);
            }
            if !self.memory.is_invalid() {
                let _ = DeleteDC(self.memory);
            }
            if !self.source.is_invalid() {
                ReleaseDC(self.hwnd, self.source);
            }
        }
    }
}
fn print_client(hwnd: HWND, (width, height): (u32, u32)) -> Result<RgbaImage> {
    unsafe {
        let mut g = Gdi {
            hwnd,
            source: GetDC(hwnd),
            memory: HDC::default(),
            bitmap: HBITMAP::default(),
            previous: HGDIOBJ::default(),
        };
        ensure!(!g.source.is_invalid(), "GetDC 失败");
        g.memory = CreateCompatibleDC(g.source);
        ensure!(!g.memory.is_invalid(), "CreateCompatibleDC 失败");
        g.bitmap = CreateCompatibleBitmap(g.source, width as i32, height as i32);
        ensure!(!g.bitmap.is_invalid(), "CreateCompatibleBitmap 失败");
        g.previous = SelectObject(g.memory, g.bitmap);
        ensure!(!g.previous.is_invalid(), "SelectObject 失败");
        ensure!(
            PrintWindow(hwnd, g.memory, PRINT_WINDOW_FLAGS(3)).as_bool(),
            "PrintWindow 失败"
        );
        SelectObject(g.memory, g.previous);
        g.previous = HGDIOBJ::default();
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; width as usize * height as usize * 4];
        ensure!(
            GetDIBits(
                g.memory,
                g.bitmap,
                0,
                height,
                Some(pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS
            ) == height as i32,
            "GetDIBits 失败"
        );
        for p in pixels.chunks_exact_mut(4) {
            p.swap(0, 2);
            p[3] = 255;
        }
        RgbaImage::from_raw(width, height, pixels).context("截图格式无效")
    }
}

pub fn cursor_client(target: &BoundWindow) -> Result<(i32, i32)> {
    let _dpi = Dpi::enter();
    let size = client_size(target)?;
    let root = HWND(target.hwnd() as *mut _);
    let mut point = POINT::default();
    unsafe {
        GetCursorPos(&mut point)?;
        ensure!(ScreenToClient(root, &mut point).as_bool(), "坐标转换失败");
    }
    ensure!(
        point.x >= 0 && point.y >= 0 && point.x < size.0 as i32 && point.y < size.1 as i32,
        "鼠标不在绑定窗口客户区内"
    );
    Ok((point.x, point.y))
}

#[path = "accessibility.rs"]
pub(super) mod accessibility;
#[path = "system_mouse.rs"]
mod system_mouse;

pub fn prepare_image_click(
    binding: &Arc<WindowBinding>,
    snapshot: &BindingSnapshot,
    click: &super::ClickOptions,
    wait: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    if click.method == super::ClickMethod::Auto {
        system_mouse::focus(binding, snapshot, wait)
    } else {
        Ok(())
    }
}

pub fn ensure_image_foreground(
    snapshot: &BindingSnapshot,
    click: &super::ClickOptions,
) -> Result<()> {
    if click.method == super::ClickMethod::Auto {
        ensure!(
            unsafe { GetForegroundWindow() }.0 as isize == snapshot.target().hwnd(),
            "识图期间前台已切换，已停止点击"
        );
    }
    Ok(())
}

/// Routes only within the bound window. No system input, activation or cursor movement.
#[cfg(test)]
pub fn mouse_with_options(
    target: &BoundWindow,
    x: i32,
    y: i32,
    kind: super::MouseKind,
    options: &super::ClickOptions,
    wait: impl FnMut(u32) -> Result<()>,
) -> Result<crate::window::KeyboardTarget> {
    mouse_impl(target, None, x, y, kind, options, wait)
}

/// Generation-checked dispatch. No binding lock is held over polling or button hold.
pub fn mouse_bound(
    binding: &Arc<WindowBinding>,
    snapshot: &BindingSnapshot,
    x: i32,
    y: i32,
    kind: super::MouseKind,
    options: &super::ClickOptions,
    wait: impl FnMut(u32) -> Result<()>,
) -> Result<crate::window::KeyboardTarget> {
    ensure!(binding.is_current(snapshot), "点击前绑定窗口已更改");
    if options.method == super::ClickMethod::Auto {
        return system_mouse::run(binding, snapshot, x, y, kind, options, false, wait);
    }
    mouse_impl(
        snapshot.target(),
        Some((binding.clone(), snapshot.clone())),
        x,
        y,
        kind,
        options,
        wait,
    )
}

pub fn mouse_image_bound(
    binding: &Arc<WindowBinding>,
    snapshot: &BindingSnapshot,
    x: i32,
    y: i32,
    kind: super::MouseKind,
    options: &super::ClickOptions,
    wait: impl FnMut(u32) -> Result<()>,
) -> Result<crate::window::KeyboardTarget> {
    ensure!(binding.is_current(snapshot), "点击前绑定窗口已更改");
    if options.method == super::ClickMethod::Auto {
        system_mouse::run(binding, snapshot, x, y, kind, options, true, wait)
    } else {
        mouse_bound(binding, snapshot, x, y, kind, options, wait)
    }
}

#[allow(clippy::too_many_arguments)]
fn mouse_impl(
    target: &BoundWindow,
    bound: Option<(Arc<WindowBinding>, BindingSnapshot)>,
    x: i32,
    y: i32,
    kind: super::MouseKind,
    options: &super::ClickOptions,
    mut wait: impl FnMut(u32) -> Result<()>,
) -> Result<crate::window::KeyboardTarget> {
    use super::{ClickMethod, MouseKind, MouseTarget};
    wait(0)?;
    ensure!(options.hold_ms <= 5_000, "鼠标按住时间不得超过 5 秒");
    ensure!(options.move_wait_ms <= 5_000, "移动后等待不得超过 5 秒");
    let _dpi = Dpi::enter();
    let size = client_size(target)?;
    ensure!(
        x >= 0 && y >= 0 && x < size.0 as i32 && y < size.1 as i32,
        "点击位置不在客户区内"
    );
    let root = HWND(target.hwnd() as *mut _);
    let mut screen = POINT { x, y };
    unsafe {
        ensure!(
            ClientToScreen(root, &mut screen).as_bool(),
            "客户区转屏幕坐标失败"
        );
    }
    let root_point = POINT { x, y };
    let recipient = route_recipient(
        root,
        root_point,
        screen,
        options.target == MouseTarget::Child,
    )?;
    let point = recipient_point(root, recipient, root_point, screen)?;
    ensure!(
        (0..=32767).contains(&point.x) && (0..=32767).contains(&point.y),
        "点击坐标超出消息范围"
    );
    ensure!(target.validate(), "点击前绑定窗口已失效");
    let recipient_target = crate::window::KeyboardTarget {
        hwnd: recipient,
        thread_id: unsafe { GetWindowThreadProcessId(recipient, None) },
    };
    let geometry = ClickGeometry::capture(
        root,
        recipient,
        root_point,
        screen,
        point,
        options.target == MouseTarget::Child,
    )?;
    let mut target_pid = 0;
    unsafe {
        GetWindowThreadProcessId(root, Some(&mut target_pid));
    }
    crate::logging::log_event("workflow_mouse", &format!(
        "event=prepared kind={kind:?} root={:x} target_pid={target_pid} recipient={:x} root_point=({x},{y}) recipient_point=({},{}) client={}x{} move_wait_ms={} hold_ms={} method={:?}",
        target.hwnd(), recipient.0 as usize, point.x, point.y, size.0, size.1, options.move_wait_ms, options.hold_ms, options.method
    ));
    log_mouse_environment(root, recipient, screen, "before_move");
    let lp = LPARAM(((point.y as u32) << 16 | point.x as u32) as isize);
    let mode = if options.method == ClickMethod::Synchronous {
        MessageMode::Synchronous
    } else {
        MessageMode::Queued
    };
    if matches!(mode, MessageMode::Synchronous) {
        ensure!(
            recipient_target.thread_id
                != unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
            "同步点击不能发送给当前执行线程"
        );
    }
    let dispatch = |message: u32, state: usize, release: bool| {
        ensure!(target.validate(), "鼠标消息接收窗口已失效");
        let mut pid = 0;
        let mut root_pid = 0;
        unsafe {
            GetWindowThreadProcessId(root, Some(&mut root_pid));
            GetWindowThreadProcessId(recipient, Some(&mut pid));
        }
        ensure!(
            pid == root_pid && (recipient == root || unsafe { IsChild(root, recipient).as_bool() }),
            "鼠标消息接收控件已变化"
        );
        if !release {
            geometry.validate(target)?;
            if let Some((binding, snapshot)) = &bound {
                return binding.with_current_target(snapshot, |_| {
                    deliver(recipient, message, WPARAM(state), lp, mode, false)
                });
            }
        }
        // Cleanup always targets the original recipient, including after a rebind.
        deliver(recipient, message, WPARAM(state), lp, mode, release)
    };
    let click = kind != MouseKind::Move;
    let prepared = prepare_click(
        click,
        options.move_wait_ms,
        || dispatch(WM_MOUSEMOVE, 0, false),
        &mut wait,
    );
    if let Err(error) = prepared {
        mouse_log(recipient, "movement", "failed_or_cancelled_before_click");
        return Err(error);
    }
    if !click {
        mouse_log(
            recipient,
            "movement",
            match mode {
                MessageMode::Queued => "queued",
                MessageMode::Synchronous => "processed",
            },
        );
        return Ok(recipient_target);
    }
    if let Some((binding, snapshot)) = &bound {
        ensure!(binding.is_current(snapshot), "移动等待期间绑定窗口已更改");
    }
    geometry.validate(target)?;
    // Explicit internal message paths deliver the complete pointer sequence. A provider accepting
    // UIA discovery does not establish that Invoke/Toggle will work, and a failed
    // or timed-out invocation cannot safely be followed by another click.
    if options.method == ClickMethod::Accessibility {
        if kind == MouseKind::LeftClick {
            match accessibility::activate(
                target,
                screen,
                options.target == MouseTarget::Root,
                bound.clone(),
                false,
                geometry,
                || wait(0),
            ) {
                Ok(accessibility::Attempt::Invoked(pattern)) => {
                    mouse_log(recipient, "accessibility", &format!("invoked_{pattern}"));
                    return Ok(recipient_target);
                }
                Ok(accessibility::Attempt::Unsupported) => {
                    bail!("该位置没有支持无障碍点击的控件")
                }
                Err(error) => {
                    mouse_log(recipient, "accessibility", "failed_or_uncertain_no_retry");
                    return Err(error).context("控件操作失败，结果未确认");
                }
            }
        } else {
            bail!("无障碍方式仅支持左键控件操作，右键和移动请使用窗口消息方式");
        }
    }
    wait(0)?;
    ensure!(target.validate(), "点击前绑定窗口已失效");
    let method = match mode {
        MessageMode::Queued => "message",
        MessageMode::Synchronous => "synchronous",
    };
    let (down, up, flag) = if kind == MouseKind::RightClick {
        (WM_RBUTTONDOWN, WM_RBUTTONUP, 2)
    } else {
        (WM_LBUTTONDOWN, WM_LBUTTONUP, 1)
    };
    // Movement and its delay already happened. Deliver one down/up pair only.
    let result = button_sequence(down, up, flag, options.hold_ms, dispatch, &mut wait);
    mouse_log(
        recipient,
        method,
        if result.is_ok() {
            match mode {
                MessageMode::Queued => "queued",
                MessageMode::Synchronous => "processed",
            }
        } else {
            "failed_or_uncertain"
        },
    );
    result?;
    log_mouse_environment(root, recipient, screen, "after_release");
    Ok(recipient_target)
}

fn recipient_point(root: HWND, recipient: HWND, root_point: POINT, screen: POINT) -> Result<POINT> {
    // Both points are already in the same client space. A screen round trip
    // can lose a pixel through DPI virtualization; never alter a root hit.
    if recipient == root {
        return Ok(root_point);
    }
    let mut point = screen;
    ensure!(
        unsafe { ScreenToClient(recipient, &mut point).as_bool() },
        "点击坐标转换失败"
    );
    Ok(point)
}

fn log_mouse_environment(root: HWND, recipient: HWND, screen: POINT, stage: &str) {
    let mut cursor = POINT::default();
    let cursor = unsafe { GetCursorPos(&mut cursor) }
        .ok()
        .map(|()| (cursor.x, cursor.y));
    let mut foreground_pid = 0;
    let foreground = unsafe { GetForegroundWindow() };
    unsafe {
        GetWindowThreadProcessId(foreground, Some(&mut foreground_pid));
    }
    let awareness =
        unsafe { GetAwarenessFromDpiAwarenessContext(GetWindowDpiAwarenessContext(recipient)) }.0;
    crate::logging::log_event("workflow_mouse_environment", &format!(
        "stage={stage} root={:x} foreground={:x} foreground_pid={foreground_pid} target_foreground={} target_dpi={} target_awareness={awareness} target_screen=({},{}) system_cursor={cursor:?} cursor_write=false action_acknowledged=false",
        root.0 as usize, foreground.0 as usize, foreground == root, unsafe { GetDpiForWindow(recipient) }, screen.x, screen.y
    ));
}

#[derive(Clone, Copy)]
pub(super) struct ClickGeometry {
    recipient: isize,
    root_point: POINT,
    screen: POINT,
    point: POINT,
    root_origin: POINT,
    root_rect: RECT,
    recipient_rect: RECT,
    child: bool,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct MessageGeometry {
    point: POINT,
    rect: RECT,
}

/// Test oracle only. Native queued WM_MOUSE already scales to the receiver:
/// preconverting a posted lParam under PMv2 would incorrectly scale it twice.
#[cfg(test)]
fn message_geometry(recipient: HWND, screen: POINT) -> Result<MessageGeometry> {
    let mut point = screen;
    ensure!(
        unsafe { PhysicalToLogicalPointForPerMonitorDPI(recipient, &mut point) }.as_bool(),
        "物理坐标转换到目标 DPI 失败"
    );
    let _dpi = Dpi::for_window(recipient)?;
    ensure!(
        unsafe { ScreenToClient(recipient, &mut point) }.as_bool(),
        "目标逻辑客户区坐标转换失败"
    );
    let mut rect = RECT::default();
    unsafe { GetClientRect(recipient, &mut rect) }?;
    Ok(MessageGeometry { point, rect })
}
impl ClickGeometry {
    fn capture(
        root: HWND,
        recipient: HWND,
        root_point: POINT,
        screen: POINT,
        point: POINT,
        child: bool,
    ) -> Result<Self> {
        let mut root_origin = POINT::default();
        let mut root_rect = RECT::default();
        let mut recipient_rect = RECT::default();
        unsafe {
            ensure!(
                ClientToScreen(root, &mut root_origin).as_bool(),
                "读取窗口位置失败"
            );
            GetClientRect(root, &mut root_rect)?;
            GetClientRect(recipient, &mut recipient_rect)?;
        }
        Ok(Self {
            recipient: recipient.0 as isize,
            root_point,
            screen,
            point,
            root_origin,
            root_rect,
            recipient_rect,
            child,
        })
    }
    pub(super) fn validate(&self, target: &BoundWindow) -> Result<()> {
        ensure!(target.validate(), "点击前窗口身份已变化");
        let root = HWND(target.hwnd() as *mut _);
        let recipient = HWND(self.recipient as *mut _);
        let mut root_origin = POINT::default();
        let point = recipient_point(root, recipient, self.root_point, self.screen)?;
        let mut root_rect = RECT::default();
        let mut recipient_rect = RECT::default();
        unsafe {
            ensure!(
                ClientToScreen(root, &mut root_origin).as_bool(),
                "点击前坐标读取失败"
            );
            GetClientRect(root, &mut root_rect)?;
            GetClientRect(recipient, &mut recipient_rect)?;
        }
        ensure!(
            root_origin == self.root_origin
                && point == self.point
                && root_rect == self.root_rect
                && recipient_rect == self.recipient_rect
                && route_recipient(root, self.root_point, self.screen, self.child)? == recipient,
            "移动等待期间窗口或控件位置发生变化，已停止点击，请重新识图或运行"
        );
        Ok(())
    }
}

fn route_recipient(root: HWND, root_point: POINT, screen: POINT, child: bool) -> Result<HWND> {
    let mut root_pid = 0;
    unsafe {
        GetWindowThreadProcessId(root, Some(&mut root_pid));
    }
    let mut recipient = root;
    if child {
        for _ in 0..64 {
            let point = recipient_point(root, recipient, root_point, screen)?;
            let next = unsafe {
                ChildWindowFromPointEx(
                    recipient,
                    point,
                    CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT,
                )
            };
            if next.is_invalid() || next == recipient {
                break;
            }
            let mut pid = 0;
            unsafe {
                GetWindowThreadProcessId(next, Some(&mut pid));
            }
            ensure!(
                pid == root_pid && unsafe { IsChild(root, next).as_bool() },
                "点击子控件不属于绑定应用"
            );
            recipient = next;
        }
    }
    Ok(recipient)
}

#[derive(Clone, Copy)]
enum MessageMode {
    Queued,
    Synchronous,
}
fn deliver(
    hwnd: HWND,
    message: u32,
    state: WPARAM,
    point: LPARAM,
    mode: MessageMode,
    release: bool,
) -> Result<()> {
    let stage = match message {
        WM_MOUSEMOVE => "move",
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => "down",
        WM_LBUTTONUP | WM_RBUTTONUP => "up",
        _ => "other",
    };
    let result = deliver_native(hwnd, message, state, point, mode, release);
    match &result {
        Ok(()) => crate::logging::log_event(
            "workflow_mouse_delivery",
            &format!(
                "stage={stage} recipient={:x} message=0x{message:04X} result={}",
                hwnd.0 as usize,
                if matches!(mode, MessageMode::Queued) {
                    "queued"
                } else {
                    "processed"
                }
            ),
        ),
        Err(error) => crate::logging::log_error(
            "workflow_mouse_delivery",
            &format!(
                "stage={stage} recipient={:x} message=0x{message:04X} error={error:#}",
                hwnd.0 as usize
            ),
        ),
    }
    result.with_context(|| format!("鼠标 {stage} 阶段失败"))
}

fn deliver_native(
    hwnd: HWND,
    message: u32,
    state: WPARAM,
    point: LPARAM,
    mode: MessageMode,
    release: bool,
) -> Result<()> {
    match mode {
        MessageMode::Queued => unsafe {
            PostMessageW(hwnd, message, state, point)
                .context("后台鼠标消息入队失败（可能为目标权限较高）")
        },
        MessageMode::Synchronous => {
            unsafe {
                SetLastError(WIN32_ERROR(0));
            }
            let result = unsafe {
                SendMessageTimeoutW(
                    hwnd,
                    message,
                    state,
                    point,
                    SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT | SMTO_BLOCK,
                    200,
                    None,
                )
            };
            if result.0 != 0 {
                return Ok(());
            }
            let error = unsafe { GetLastError() };
            if release {
                // A timed-out down may still run. Queue the matching release behind it;
                // never retry the action itself or switch click methods.
                unsafe { PostMessageW(hwnd, message, state, point) }
                    .context("同步鼠标释放超时且清理消息无法入队")?;
            }
            bail!(
                "同步鼠标消息未确认完成（错误 {}），结果可能未确定，未重试点击",
                error.0
            )
        }
    }
}

/// Shared prelude for message and semantic clicks; pure Move never incurs click delay.
fn prepare_click(
    click: bool,
    move_wait_ms: u32,
    move_to: impl FnOnce() -> Result<()>,
    mut wait: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    wait(0)?;
    move_to()?;
    if click {
        wait(move_wait_ms)?;
    }
    Ok(())
}

/// Once a down was attempted, every exit path attempts the matching up.
fn button_sequence(
    down: u32,
    up: u32,
    flag: usize,
    hold_ms: u32,
    mut send: impl FnMut(u32, usize, bool) -> Result<()>,
    mut wait: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    wait(0)?;
    let pressed = send(down, flag, false);
    let held = match pressed {
        Ok(()) => wait(hold_ms),
        Err(error) => Err(error),
    };
    let released = send(up, 0, true);
    match (held, released) {
        (Err(error), Err(release)) => Err(error.context(format!("鼠标释放也失败：{release}"))),
        (Err(error), _) => Err(error),
        (_, Err(error)) => Err(error),
        _ => Ok(()),
    }
}

fn mouse_log(recipient: HWND, method: &str, outcome: &str) {
    let mut name = [0u16; 128];
    let len = unsafe { GetClassNameW(recipient, &mut name) }.max(0) as usize;
    let class = String::from_utf16_lossy(&name[..len]);
    crate::logging::log_event(
        "workflow_mouse",
        &format!(
            "method={method} recipient={:x} class={class} outcome={outcome}",
            recipient.0 as usize
        ),
    );
}

#[cfg(test)]
mod mouse_tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn posted_root_coordinates_are_in_receiver_dpi_space() {
        use crate::input::tests::HiddenWindow;
        let _unaware = Dpi(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE) });
        let root = HiddenWindow::create(HWND::default());
        unsafe {
            SetWindowPos(
                root.0,
                None,
                100,
                100,
                1366,
                768,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }
        .unwrap();
        let mut screen = POINT { x: 267, y: 739 };
        assert!(unsafe { ClientToScreen(root.0, &mut screen) }.as_bool());
        assert!(unsafe { LogicalToPhysicalPointForPerMonitorDPI(root.0, &mut screen) }.as_bool());
        {
            let _physical = Dpi::enter();
            let mut origin = POINT::default();
            assert!(unsafe { ClientToScreen(root.0, &mut origin) }.as_bool());
            let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
            mouse_bound(
                &binding,
                &binding.snapshot().unwrap(),
                screen.x - origin.x,
                screen.y - origin.y,
                super::super::MouseKind::LeftClick,
                &super::super::ClickOptions::background_test(),
                |_| Ok(()),
            )
            .unwrap();
        }
        // Inspect the actual posted lParam from the receiver's own DPI context.
        for expected in [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP] {
            let mut message = MSG::default();
            assert!(unsafe {
                PeekMessageW(&mut message, root.0, WM_MOUSEFIRST, WM_MOUSELAST, PM_REMOVE)
            }
            .as_bool());
            assert_eq!(message.message, expected);
            assert_eq!(message.lParam.0, ((739 << 16) | 267) as isize);
        }
    }

    #[test]
    fn dpi_unaware_window_receives_logical_coordinates_and_checkbox_action() {
        use windows::core::w;
        let _physical = Dpi::enter();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel();
        let fixture = std::thread::spawn(move || unsafe {
            let _unaware = Dpi(SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE));
            let root = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                100,
                100,
                1366,
                768,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // Near the bottom edge: physical Y exceeds logical client height at150%.
            let child = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!(""),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(3),
                250,
                720,
                100,
                40,
                root,
                None,
                None,
                None,
            )
            .unwrap();
            let mut expected = POINT { x: 267, y: 739 };
            assert!(ClientToScreen(root, &mut expected).as_bool());
            assert!(LogicalToPhysicalPointForPerMonitorDPI(root, &mut expected).as_bool());
            ready_tx
                .send((root.0 as isize, child.0 as isize, expected))
                .unwrap();
            let mut msg = MSG::default();
            while stop_rx.try_recv().is_err() {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(!IsWindowVisible(root).as_bool());
            DestroyWindow(root).unwrap();
        });
        let (root, child, screen) = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let result = std::panic::catch_unwind(|| {
            let root = HWND(root as *mut _);
            let child = HWND(child as *mut _);
            let binding = Arc::new(WindowBinding::for_hidden_window(root, child));
            let snapshot = binding.snapshot().unwrap();
            let mut origin = POINT::default();
            assert!(unsafe { ClientToScreen(root, &mut origin) }.as_bool());
            let physical = POINT {
                x: screen.x - origin.x,
                y: screen.y - origin.y,
            };
            let logical = message_geometry(root, screen).unwrap();
            assert_eq!(logical.point, POINT { x: 267, y: 739 });
            assert_eq!((logical.rect.right, logical.rect.bottom), (1366, 768));
            let size = client_size(snapshot.target()).unwrap();
            eprintln!(
                "DPI regression physical={size:?} point={physical:?} logical={:?} point={:?}",
                (logical.rect.right, logical.rect.bottom),
                logical.point
            );
            if size.1 > 768 {
                assert!(
                    physical.y > 768,
                    "fixture must exercise formerly out-of-bounds message coordinates"
                );
            }
            assert_eq!(
                route_recipient(root, physical, screen, true).unwrap(),
                child
            );
            let options = super::super::ClickOptions::background_test();
            let receiver = mouse_bound(
                &binding,
                &snapshot,
                physical.x,
                physical.y,
                super::super::MouseKind::LeftClick,
                &options,
                |ms| {
                    std::thread::sleep(Duration::from_millis(ms as u64));
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(receiver.hwnd, child);
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                let mut checked = 0;
                assert_ne!(
                    unsafe {
                        SendMessageTimeoutW(
                            child,
                            0x00F0,
                            WPARAM(0),
                            LPARAM(0),
                            SMTO_ABORTIFHUNG | SMTO_BLOCK,
                            200,
                            Some(&mut checked),
                        )
                    }
                    .0,
                    0
                );
                if checked == 1 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "DPI-unaware checkbox must actually toggle"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(unsafe {
                AreDpiAwarenessContextsEqual(
                    GetThreadDpiAwarenessContext(),
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                )
            }
            .as_bool());
        });
        let _ = stop_tx.send(());
        fixture.join().unwrap();
        result.unwrap();
    }

    #[test]
    fn root_click_keeps_original_client_pixel_without_round_trip() {
        use crate::input::tests::HiddenWindow;
        let _dpi = Dpi::enter();
        let root = HiddenWindow::create(HWND::default());
        unsafe {
            SetWindowPos(
                root.0,
                None,
                0,
                0,
                2049,
                1152,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }
        .unwrap();
        let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
        let snapshot = binding.snapshot().unwrap();
        let original = POINT { x: 399, y: 1109 };
        let mut screen = original;
        assert!(unsafe { ClientToScreen(root.0, &mut screen) }.as_bool());
        // Emulate the screen round trip losing one pixel, as in the user log.
        // The same-client path and geometry validation must not use that value.
        screen.y -= 1;
        assert_eq!(
            recipient_point(root.0, root.0, original, screen).unwrap(),
            original
        );
        let geometry =
            ClickGeometry::capture(root.0, root.0, original, screen, original, true).unwrap();
        geometry.validate(snapshot.target()).unwrap();
        mouse_bound(
            &binding,
            &snapshot,
            original.x,
            original.y,
            super::super::MouseKind::LeftClick,
            &super::super::ClickOptions::background_test(),
            |_| Ok(()),
        )
        .unwrap();
        for expected in [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP] {
            let mut message = MSG::default();
            assert!(unsafe {
                PeekMessageW(&mut message, root.0, WM_MOUSEFIRST, WM_MOUSELAST, PM_REMOVE)
            }
            .as_bool());
            assert_eq!(message.message, expected);
            assert_eq!(message.lParam.0, ((1109 << 16) | 399) as isize);
        }
        let mut extra = MSG::default();
        assert!(
            !unsafe { PeekMessageW(&mut extra, root.0, WM_MOUSEFIRST, WM_MOUSELAST, PM_REMOVE) }
                .as_bool(),
            "click must not queue a return movement"
        );
        assert!(!unsafe { IsWindowVisible(root.0) }.as_bool());
    }

    #[test]
    fn moving_window_or_child_during_preclick_wait_blocks_stale_click() {
        use windows::core::w;
        for move_child in [false, true] {
            let root = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!(""),
                    WS_POPUP,
                    -12000,
                    -12000,
                    200,
                    160,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .unwrap();
            let child = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("BUTTON"),
                    w!(""),
                    WS_CHILD | WS_VISIBLE,
                    20,
                    20,
                    100,
                    60,
                    root,
                    None,
                    None,
                    None,
                )
            }
            .unwrap();
            let result = std::panic::catch_unwind(|| {
                let binding = Arc::new(WindowBinding::for_hidden_window(root, child));
                let snapshot = binding.snapshot().unwrap();
                let outcome = mouse_bound(
                    &binding,
                    &snapshot,
                    40,
                    40,
                    super::super::MouseKind::LeftClick,
                    &super::super::ClickOptions::background_test(),
                    |ms| {
                        if ms == 100 {
                            let (window, x, y) = if move_child {
                                (child, 50, 50)
                            } else {
                                (root, -11900, -11900)
                            };
                            unsafe {
                                SetWindowPos(
                                    window,
                                    None,
                                    x,
                                    y,
                                    0,
                                    0,
                                    SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
                                )
                            }?;
                        }
                        Ok(())
                    },
                );
                assert!(outcome.is_err());
                let mut msg = MSG::default();
                assert!(!unsafe {
                    PeekMessageW(&mut msg, child, WM_LBUTTONDOWN, WM_LBUTTONUP, PM_REMOVE)
                }
                .as_bool());
            });
            unsafe {
                DestroyWindow(root).unwrap();
            }
            result.unwrap();
        }
    }

    #[test]
    fn capture_resource_retries_are_bounded_and_cancel_before_new_native_call() {
        let busy_error = || {
            anyhow::Error::from(windows::core::Error::from_hresult(windows::core::HRESULT(
                0x800700AAu32 as i32,
            )))
        };
        let mut calls = 0;
        let mut waits = Vec::new();
        let result = retry_capture(
            || {
                calls += 1;
                if calls < 3 {
                    Err(busy_error())
                } else {
                    Ok(42)
                }
            },
            |ms| {
                waits.push(ms);
                Ok(())
            },
        );
        assert_eq!(result.unwrap(), 42);
        assert_eq!(calls, 3);
        assert_eq!(waits, [0, 50, 0, 100, 0]);
        calls = 0;
        assert!(retry_capture::<()>(
            || {
                calls += 1;
                Err(busy_error())
            },
            |_| Ok(())
        )
        .is_err());
        assert_eq!(calls, 3);
        calls = 0;
        assert!(retry_capture::<()>(
            || {
                calls += 1;
                Err(busy_error())
            },
            |ms| {
                ensure!(ms == 0, "cancelled");
                Ok(())
            }
        )
        .is_err());
        assert_eq!(calls, 1);
        calls = 0;
        assert!(retry_capture::<()>(
            || {
                calls += 1;
                bail!("permission denied")
            },
            |_| Ok(())
        )
        .is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn capture_single_flight_waits_for_release_and_cancels_without_stealing() {
        let busy = AtomicBool::new(true);
        let mut polls = 0;
        let lease = acquire_capture(&busy, || {
            polls += 1;
            if polls == 2 {
                busy.store(false, Ordering::Release);
            }
            Ok(())
        })
        .unwrap();
        assert!(busy.load(Ordering::Acquire));
        assert!(acquire_capture(&busy, || bail!("cancelled")).is_err());
        assert!(busy.load(Ordering::Acquire));
        drop(lease);
        assert!(!busy.load(Ordering::Acquire));
    }
    #[test]
    fn movement_wait_precedes_down_hold_and_release() {
        let events = RefCell::new(Vec::new());
        prepare_click(
            true,
            100,
            || {
                events.borrow_mut().push((WM_MOUSEMOVE, 0));
                Ok(())
            },
            |ms| {
                if ms > 0 {
                    events.borrow_mut().push((0, ms as usize));
                }
                Ok(())
            },
        )
        .unwrap();
        button_sequence(
            WM_LBUTTONDOWN,
            WM_LBUTTONUP,
            1,
            40,
            |m, s, _| {
                events.borrow_mut().push((m, s));
                Ok(())
            },
            |ms| {
                if ms > 0 {
                    events.borrow_mut().push((0, ms as usize));
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            *events.borrow(),
            vec![
                (WM_MOUSEMOVE, 0),
                (0, 100),
                (WM_LBUTTONDOWN, 1),
                (0, 40),
                (WM_LBUTTONUP, 0)
            ]
        );
        events.borrow_mut().clear();
        prepare_click(
            false,
            100,
            || {
                events.borrow_mut().push((WM_MOUSEMOVE, 0));
                Ok(())
            },
            |ms| {
                assert_eq!(ms, 0);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*events.borrow(), vec![(WM_MOUSEMOVE, 0)]);
    }
    #[test]
    fn cancelled_preclick_wait_never_reaches_any_button_or_semantic_action() {
        let events = RefCell::new(Vec::new());
        let result = (|| -> Result<()> {
            prepare_click(
                true,
                100,
                || {
                    events.borrow_mut().push("move");
                    Ok(())
                },
                |ms| {
                    if ms > 0 {
                        bail!("cancelled");
                    }
                    Ok(())
                },
            )?;
            events.borrow_mut().push("invoke_or_down");
            Ok(())
        })();
        assert!(result.is_err());
        assert_eq!(*events.borrow(), vec!["move"]);
    }
    #[test]
    fn cancelled_hold_and_uncertain_down_both_release_once() {
        for fail_down in [false, true] {
            let events = RefCell::new(Vec::new());
            let result = button_sequence(
                WM_RBUTTONDOWN,
                WM_RBUTTONUP,
                2,
                40,
                |m, _, release| {
                    events.borrow_mut().push((m, release));
                    if fail_down && m == WM_RBUTTONDOWN {
                        bail!("uncertain down");
                    }
                    Ok(())
                },
                |ms| {
                    if ms > 0 {
                        bail!("cancelled");
                    }
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(
                *events.borrow(),
                vec![(WM_RBUTTONDOWN, false), (WM_RBUTTONUP, true)]
            );
        }
    }

    #[test]
    fn hidden_native_window_routes_child_and_root_and_acknowledges_sync() {
        use windows::core::w;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || unsafe {
            // Root is never shown; only its child has WS_VISIBLE for hit-testing.
            let root = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -12000,
                -12000,
                200,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let child = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!(""),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(3),
                20,
                20,
                100,
                60,
                root,
                None,
                None,
                None,
            )
            .unwrap();
            ready_tx.send((root.0 as isize, child.0 as isize)).unwrap();
            let mut msg = MSG::default();
            while stop_rx.try_recv().is_err() {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(!IsWindowVisible(root).as_bool());
            DestroyWindow(root).unwrap();
        });
        let (root, child) = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let result = std::panic::catch_unwind(|| {
            let root = HWND(root as *mut _);
            let child = HWND(child as *mut _);
            let binding = WindowBinding::for_hidden_window(root, child);
            let target = binding.snapshot().unwrap();
            let options = super::super::ClickOptions {
                method: super::super::ClickMethod::Synchronous,
                target: super::super::MouseTarget::Child,
                hold_ms: 3,
                ..Default::default()
            };
            let receiver = mouse_with_options(
                target.target(),
                40,
                40,
                super::super::MouseKind::LeftClick,
                &options,
                |ms| {
                    std::thread::sleep(Duration::from_millis(u64::from(ms)));
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(receiver.hwnd, child);
            let mut checked = 0;
            let confirmed = unsafe {
                SendMessageTimeoutW(
                    child,
                    0x00F0,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG | SMTO_BLOCK,
                    200,
                    Some(&mut checked),
                )
            };
            assert_ne!(confirmed.0, 0);
            assert_eq!(
                checked, 1,
                "the hidden checkbox must process down/up before success"
            );
            let root_options = super::super::ClickOptions {
                target: super::super::MouseTarget::Root,
                ..options
            };
            let receiver = mouse_with_options(
                target.target(),
                40,
                40,
                super::super::MouseKind::Move,
                &root_options,
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(receiver.hwnd, root);
        });
        let _ = stop_tx.send(());
        worker.join().unwrap();
        result.unwrap();
    }

    #[test]
    fn generation_change_blocks_new_dispatch_but_releases_prior_down() {
        use windows::core::w;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let fixture = std::thread::spawn(move || unsafe {
            let root = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                -12000,
                -12000,
                200,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let child = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!(""),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(3),
                20,
                20,
                100,
                60,
                root,
                None,
                None,
                None,
            )
            .unwrap();
            ready_tx.send((root.0 as isize, child.0 as isize)).unwrap();
            let mut msg = MSG::default();
            while stop_rx.try_recv().is_err() {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            DestroyWindow(root).unwrap();
        });
        let (root, child) = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let result = std::panic::catch_unwind(|| {
            use super::super::{ClickMethod, ClickOptions, MouseKind, MouseTarget};
            let root = HWND(root as *mut _);
            let child = HWND(child as *mut _);
            let checked = || {
                let mut state = 0;
                assert_ne!(
                    unsafe {
                        SendMessageTimeoutW(
                            child,
                            0x00F0,
                            WPARAM(0),
                            LPARAM(0),
                            SMTO_ABORTIFHUNG | SMTO_BLOCK,
                            200,
                            Some(&mut state),
                        )
                    }
                    .0,
                    0
                );
                state
            };
            let binding = Arc::new(WindowBinding::for_hidden_window(root, child));
            let snapshot = binding.snapshot().unwrap();
            let options = ClickOptions {
                method: ClickMethod::Synchronous,
                target: MouseTarget::Child,
                hold_ms: 20,
                ..Default::default()
            };
            let result = mouse_bound(
                &binding,
                &snapshot,
                40,
                40,
                MouseKind::LeftClick,
                &options,
                |ms| {
                    if ms == options.move_wait_ms {
                        binding.clear();
                    }
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(
                checked(),
                0,
                "generation change before down must prevent click"
            );
            let gate = std::sync::atomic::AtomicU8::new(1); // COMMITTED
            assert!(
                accessibility::commit_start(&gate, Some(&(binding.clone(), snapshot))).is_err()
            );
            assert_eq!(
                gate.load(Ordering::Acquire),
                1,
                "stale generation must never START UIA invocation"
            );

            let binding = Arc::new(WindowBinding::for_hidden_window(root, child));
            let snapshot = binding.snapshot().unwrap();
            let result = mouse_bound(
                &binding,
                &snapshot,
                40,
                40,
                MouseKind::LeftClick,
                &options,
                |ms| {
                    if ms == options.hold_ms {
                        binding.clear();
                        bail!("cancel during hold");
                    }
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(
                checked(),
                1,
                "cleanup up must release original down after unbind"
            );
        });
        let _ = stop_tx.send(());
        fixture.join().unwrap();
        result.unwrap();
    }

    // Synthetic application fixture: accepts a click only after its own queued
    // WM_MOUSEMOVE has aged 70ms. This validates timing, not an unknown real app.
    struct HoverFixture {
        hover: parking_lot::Mutex<(Option<Instant>, bool)>,
        actions: std::sync::atomic::AtomicU32,
        releases: std::sync::atomic::AtomicU32,
    }
    unsafe extern "system" fn hover_proc(
        hwnd: HWND,
        message: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> LRESULT {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut HoverFixture;
        if !ptr.is_null() {
            let state = &*ptr;
            let mut hover = state.hover.lock();
            match message {
                WM_MOUSEMOVE => {
                    *hover = (Some(Instant::now()), false);
                    return LRESULT(0);
                }
                WM_LBUTTONDOWN => {
                    hover.1 = hover
                        .0
                        .is_some_and(|at| at.elapsed() >= Duration::from_millis(70));
                    return LRESULT(0);
                }
                WM_LBUTTONUP => {
                    if hover.1 {
                        state.actions.fetch_add(1, Ordering::Release);
                    }
                    hover.1 = false;
                    state.releases.fetch_add(1, Ordering::Release);
                    return LRESULT(0);
                }
                _ => {}
            }
            drop(hover);
        }
        DefWindowProcW(hwnd, message, wp, lp)
    }
    #[test]
    fn hidden_native_message_click_honors_move_delay() {
        use windows::core::{w, PCWSTR};
        let state = Arc::new(HoverFixture {
            hover: parking_lot::Mutex::new((None, false)),
            actions: std::sync::atomic::AtomicU32::new(0),
            releases: std::sync::atomic::AtomicU32::new(0),
        });
        let worker_state = state.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel();
        let fixture = std::thread::spawn(move || unsafe {
            let name: Vec<u16> = format!("AutoKeyHoverFixture{}", fastrand::u64(..))
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let class = WNDCLASSW {
                lpfnWndProc: Some(hover_proc),
                lpszClassName: PCWSTR(name.as_ptr()),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let root = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(name.as_ptr()),
                w!(""),
                WS_POPUP,
                -12000,
                -12000,
                200,
                160,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            SetWindowLongPtrW(root, GWLP_USERDATA, Arc::as_ptr(&worker_state) as isize);
            ready_tx.send(root.0 as isize).unwrap();
            let mut msg = MSG::default();
            while stop_rx.try_recv().is_err() {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            DestroyWindow(root).unwrap();
            UnregisterClassW(PCWSTR(name.as_ptr()), None).unwrap();
        });
        let root = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let binding = Arc::new(WindowBinding::for_hidden_window(
                HWND(root as *mut _),
                HWND(root as *mut _),
            ));
            let snapshot = binding.snapshot().unwrap();
            let no_delay = super::super::ClickOptions {
                method: super::super::ClickMethod::Message,
                move_wait_ms: 0,
                hold_ms: 0,
                ..Default::default()
            };
            let invoke = |options: &super::super::ClickOptions| {
                mouse_bound(
                    &binding,
                    &snapshot,
                    40,
                    40,
                    super::super::MouseKind::LeftClick,
                    options,
                    |ms| {
                        std::thread::sleep(Duration::from_millis(u64::from(ms)));
                        Ok(())
                    },
                )
                .unwrap()
            };
            invoke(&no_delay);
            // Wait for this fixture's actual queued up; WM_NULL is not a queue barrier.
            let deadline = Instant::now() + Duration::from_secs(1);
            while state.releases.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(state.releases.load(Ordering::Acquire), 1);
            assert_eq!(state.actions.load(Ordering::Acquire), 0);
            let delayed = super::super::ClickOptions {
                method: super::super::ClickMethod::Message,
                move_wait_ms: 100,
                hold_ms: 0,
                ..Default::default()
            };
            accessibility::with_busy_provider(|| {
                let semantic = super::super::ClickOptions {
                    method: super::super::ClickMethod::Accessibility,
                    move_wait_ms: 0,
                    ..delayed
                };
                let error = mouse_bound(
                    &binding,
                    &snapshot,
                    40,
                    40,
                    super::super::MouseKind::LeftClick,
                    &semantic,
                    |_| Ok(()),
                )
                .unwrap_err();
                assert!(transient_capture_error(&error), "fault must be ERROR_BUSY");
                // The default path must produce a real fixture action even when
                // the semantic provider would fail. Exactly one new release.
                invoke(&delayed);
            });
            let deadline = Instant::now() + Duration::from_secs(1);
            while state.actions.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(state.actions.load(Ordering::Acquire), 1);
            assert_eq!(state.releases.load(Ordering::Acquire), 2);
        }));
        let _ = stop_tx.send(());
        fixture.join().unwrap();
        result.unwrap();
    }
}
