//! User-authorized task input. Tests cannot call native activation or SendInput.
use super::*;
use crate::workflow::{ClickOptions, MouseKind};

trait MouseBackend {
    fn validate(&self, moved: bool) -> Result<()>;
    fn move_to(&self) -> Result<()>;
    fn button(&self, right: bool, down: bool) -> Result<()>;
    fn settle(&self, _wait: &mut dyn FnMut(u32) -> Result<()>) -> Result<()> {
        Ok(())
    }
    fn hold_check(&self) -> Result<()> {
        Ok(())
    }
}

struct Release<'a, B: MouseBackend> {
    backend: &'a B,
    right: bool,
    armed: bool,
}
impl<B: MouseBackend> Release<'_, B> {
    fn finish(&mut self) -> Result<()> {
        // Release-only retries; never repeat a down or change cursor position.
        let mut last = None;
        for _ in 0..3 {
            match self.backend.button(self.right, false) {
                Ok(()) => {
                    self.armed = false;
                    return Ok(());
                }
                Err(error) => last = Some(error),
            }
        }
        self.armed = false;
        Err(last.expect("release attempted"))
    }
}
impl<B: MouseBackend> Drop for Release<'_, B> {
    fn drop(&mut self) {
        if self.armed {
            if let Err(e) = self.finish() {
                crate::logging::log_error(
                    "workflow_system_mouse_release",
                    &format!("cleanup_failed error={e:#}"),
                );
            }
        }
    }
}

fn sequence(
    backend: &impl MouseBackend,
    kind: MouseKind,
    options: &ClickOptions,
    mut wait: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    wait(0)?;
    backend.validate(false)?;
    backend.move_to()?;
    backend.settle(&mut wait)?;
    if kind == MouseKind::Move {
        return Ok(());
    }
    wait(options.move_wait_ms)?;
    backend.validate(true)?;
    wait(0)?;
    let right = kind == MouseKind::RightClick;
    backend.button(right, true)?;
    let mut release_guard = Release {
        backend,
        right,
        armed: true,
    };
    let held = (|| {
        let mut remaining = options.hold_ms;
        while remaining > 0 {
            let slice = remaining.min(10);
            wait(slice)?;
            backend.hold_check()?;
            remaining -= slice;
        }
        Ok(())
    })();
    // Release even after cancellation, rebind or lost focus. Never move back or
    // attempt another down. A global down must not leave the system button held.
    let release = release_guard.finish();
    match (held, release) {
        (Err(error), Err(up)) => Err(error.context(format!("鼠标释放也失败：{up:#}"))),
        (Err(error), _) | (_, Err(error)) => Err(error),
        _ => Ok(()),
    }
}

fn absolute_axis(position: i32, origin: i32, extent: i32) -> Result<i32> {
    ensure!(extent > 0, "虚拟桌面尺寸无效");
    let relative = i64::from(position) - i64::from(origin);
    ensure!(
        (0..i64::from(extent)).contains(&relative),
        "鼠标目标不在虚拟桌面内"
    );
    // Aim at the pixel centre, including negative-origin multi-monitor desktops.
    Ok(((relative * 65536 + 32768) / i64::from(extent)).min(65535) as i32)
}

#[cfg(not(test))]
mod native {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::*;

    fn free_input() -> bool {
        [
            VK_LBUTTON,
            VK_RBUTTON,
            VK_MBUTTON,
            VK_XBUTTON1,
            VK_XBUTTON2,
            VK_CONTROL,
            VK_SHIFT,
            VK_MENU,
            VK_LWIN,
            VK_RWIN,
        ]
        .into_iter()
        .all(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } >= 0)
    }
    fn wait_release(wait: &mut impl FnMut(u32) -> Result<()>) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            wait(0)?;
            if free_input() {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "请松开启动快捷键及鼠标按键后运行"
            );
            wait(10)?;
        }
    }

    pub(super) fn focus(
        binding: &Arc<WindowBinding>,
        snapshot: &BindingSnapshot,
        mut wait: impl FnMut(u32) -> Result<()>,
    ) -> Result<()> {
        wait(0)?;
        wait_release(&mut wait)?;
        ensure!(binding.is_current(snapshot), "切换前绑定已改变");
        let root = HWND(snapshot.target().hwnd() as *mut _);
        ensure!(
            !unsafe { IsIconic(root) }.as_bool(),
            "目标已最小化，请先还原"
        );
        ensure!(unsafe { IsWindowVisible(root) }.as_bool(), "目标窗口不可见");
        ensure!(
            unsafe { IsWindowEnabled(root) }.as_bool(),
            "目标窗口已禁用，请先关闭其弹窗"
        );
        if unsafe { GetForegroundWindow() } == root {
            return Ok(());
        }
        binding.with_current_target(snapshot, |_| {
            ensure!(
                unsafe { SetForegroundWindow(root) }.as_bool(),
                "Windows 未允许切换到目标窗口，请手动切到目标后运行任务"
            );
            Ok(())
        })?;
        let deadline = Instant::now() + Duration::from_millis(750);
        loop {
            wait(0)?;
            ensure!(binding.is_current(snapshot), "切换期间绑定已改变");
            if unsafe { GetForegroundWindow() } == root {
                wait(50)?;
                ensure!(unsafe { GetForegroundWindow() } == root, "切换后前台已改变");
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "目标窗口未进入前台，已停止真实点击"
            );
            wait(10)?;
        }
    }

    struct Native<'a> {
        binding: &'a Arc<WindowBinding>,
        snapshot: &'a BindingSnapshot,
        root: HWND,
        origin: POINT,
        size: (u32, u32),
        screen: POINT,
    }
    impl Native<'_> {
        fn guard(&self, moved: bool, holding: bool) -> Result<()> {
            ensure!(self.binding.is_current(self.snapshot), "点击前绑定已改变");
            let mut origin = POINT::default();
            ensure!(
                unsafe { ClientToScreen(self.root, &mut origin) }.as_bool(),
                "读取目标位置失败"
            );
            ensure!(
                origin == self.origin && client_size(self.snapshot.target())? == self.size,
                "窗口位置或尺寸改变，已停止真实点击"
            );
            ensure!(
                unsafe { GetForegroundWindow() } == self.root,
                "前台已切换，已停止真实点击"
            );
            let hit = unsafe { WindowFromPoint(self.screen) };
            let mut root_pid = 0;
            let mut hit_pid = 0;
            unsafe {
                GetWindowThreadProcessId(self.root, Some(&mut root_pid));
                GetWindowThreadProcessId(hit, Some(&mut hit_pid));
            }
            ensure!(
                hit_pid == root_pid
                    && (hit == self.root || unsafe { IsChild(self.root, hit) }.as_bool()),
                "点击位置被其他窗口遮挡，已停止"
            );
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            unsafe { GetGUIThreadInfo(0, &mut info) }?;
            ensure!(
                info.hwndCapture.is_invalid()
                    || (holding
                        && (info.hwndCapture == self.root
                            || unsafe { IsChild(self.root, info.hwndCapture) }.as_bool())),
                "鼠标捕获已被占用，停止点击"
            );
            ensure!(info.flags.0 & 0x1c == 0, "目标处于菜单操作中，停止点击");
            if moved {
                let mut cursor = POINT::default();
                unsafe { GetCursorPos(&mut cursor) }?;
                ensure!(
                    (cursor.x - self.screen.x).abs() <= 1 && (cursor.y - self.screen.y).abs() <= 1,
                    "鼠标被移动或目标限制光标，已停止点击"
                );
            }
            if !holding {
                ensure!(free_input(), "鼠标或修饰键正被按住，已停止自动点击");
            }
            Ok(())
        }
        fn send(&self, flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, stage: &str) -> Result<()> {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            };
            unsafe {
                SetLastError(WIN32_ERROR(0));
            }
            let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
            let code = unsafe { GetLastError() }.0;
            crate::logging::log_event("workflow_system_mouse",&format!("stage={stage} root={:x} screen=({},{}) inserted={sent} error={code} cursor_restore=false",self.root.0 as usize,self.screen.x,self.screen.y));
            ensure!(
                sent == 1,
                "系统鼠标 {stage} 输入失败（插入 {sent}/1，错误 {code}）；可能受目标权限限制"
            );
            Ok(())
        }
    }
    impl MouseBackend for Native<'_> {
        fn validate(&self, moved: bool) -> Result<()> {
            self.guard(moved, false)
        }
        fn move_to(&self) -> Result<()> {
            let (left, top, width, height) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                )
            };
            let x = absolute_axis(self.screen.x, left, width)?;
            let y = absolute_axis(self.screen.y, top, height)?;
            // Validate before the generation gate: guard() reads the binding too.
            // A recursive read could deadlock if a rebind writer is waiting.
            self.guard(false, false)?;
            self.binding.with_current_target(self.snapshot, |_| {
                self.send(
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    x,
                    y,
                    "move",
                )
            })
        }
        fn button(&self, right: bool, down: bool) -> Result<()> {
            let flags = match (right, down) {
                (false, true) => MOUSEEVENTF_LEFTDOWN,
                (false, false) => MOUSEEVENTF_LEFTUP,
                (true, true) => MOUSEEVENTF_RIGHTDOWN,
                (true, false) => MOUSEEVENTF_RIGHTUP,
            };
            if down {
                self.guard(true, false)?;
                self.binding
                    .with_current_target(self.snapshot, |_| self.send(flags, 0, 0, "down"))
            } else {
                self.send(flags, 0, 0, "up")
            }
        }
        fn settle(&self, wait: &mut dyn FnMut(u32) -> Result<()>) -> Result<()> {
            let deadline = Instant::now() + Duration::from_millis(150);
            loop {
                wait(0)?;
                let mut p = POINT::default();
                unsafe { GetCursorPos(&mut p) }?;
                if (p.x - self.screen.x).abs() <= 1 && (p.y - self.screen.y).abs() <= 1 {
                    return Ok(());
                }
                ensure!(Instant::now() < deadline, "系统光标未到达目标，已停止点击");
                wait(5)?;
            }
        }
        fn hold_check(&self) -> Result<()> {
            self.guard(true, true)
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run(
        binding: &Arc<WindowBinding>,
        snapshot: &BindingSnapshot,
        x: i32,
        y: i32,
        kind: MouseKind,
        options: &ClickOptions,
        prepared: bool,
        mut wait: impl FnMut(u32) -> Result<()>,
    ) -> Result<crate::window::KeyboardTarget> {
        ensure!(
            options.move_wait_ms <= 5000 && options.hold_ms <= 5000,
            "鼠标等待超过上限"
        );
        if !prepared {
            focus(binding, snapshot, &mut wait)?;
        } else {
            wait(0)?;
            ensure!(
                unsafe { GetForegroundWindow() }.0 as isize == snapshot.target().hwnd(),
                "识图后前台已切换，已停止点击"
            );
        }
        let _dpi = Dpi::enter();
        let root = HWND(snapshot.target().hwnd() as *mut _);
        let size = client_size(snapshot.target())?;
        ensure!(
            x >= 0 && y >= 0 && x < size.0 as i32 && y < size.1 as i32,
            "点击位置不在客户区内"
        );
        let mut origin = POINT::default();
        ensure!(
            unsafe { ClientToScreen(root, &mut origin) }.as_bool(),
            "客户区原点读取失败"
        );
        let screen = POINT {
            x: origin.x + x,
            y: origin.y + y,
        };
        let input = Native {
            binding,
            snapshot,
            root,
            origin,
            size,
            screen,
        };
        sequence(&input, kind, options, &mut wait)?;
        // Subsequent keys should use the actual focus selected by the real click.
        Ok(snapshot.target().automatic_keyboard_target())
    }
}

pub(super) fn focus(
    binding: &Arc<WindowBinding>,
    snapshot: &BindingSnapshot,
    wait: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    #[cfg(not(test))]
    {
        native::focus(binding, snapshot, wait)
    }
    #[cfg(test)]
    {
        let _ = (binding, snapshot, wait);
        bail!("测试禁止原生前台切换；请注入测试鼠标")
    }
}
#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    binding: &Arc<WindowBinding>,
    snapshot: &BindingSnapshot,
    x: i32,
    y: i32,
    kind: MouseKind,
    options: &ClickOptions,
    prepared: bool,
    wait: impl FnMut(u32) -> Result<()>,
) -> Result<crate::window::KeyboardTarget> {
    #[cfg(not(test))]
    {
        native::run(binding, snapshot, x, y, kind, options, prepared, wait)
    }
    #[cfg(test)]
    {
        let _ = (binding, snapshot, x, y, kind, options, prepared, wait);
        bail!("测试禁止真实鼠标输入；请使用测试替身")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    #[derive(Default)]
    struct Fake {
        events: RefCell<Vec<&'static str>>,
        unsafe_after_move: Cell<bool>,
        fail_down: Cell<bool>,
        fail_ups: Cell<u32>,
    }
    impl MouseBackend for Fake {
        fn validate(&self, moved: bool) -> Result<()> {
            ensure!(
                !moved || !self.unsafe_after_move.get(),
                "focus/cursor/binding changed"
            );
            Ok(())
        }
        fn move_to(&self) -> Result<()> {
            self.events.borrow_mut().push("move");
            Ok(())
        }
        fn button(&self, _: bool, down: bool) -> Result<()> {
            self.events
                .borrow_mut()
                .push(if down { "down" } else { "up" });
            ensure!(!down || !self.fail_down.get(), "input denied");
            if !down && self.fail_ups.get() > 0 {
                self.fail_ups.set(self.fail_ups.get() - 1);
                bail!("release denied");
            }
            Ok(())
        }
    }
    #[test]
    fn real_sequence_is_single_move_delay_down_hold_up_without_return() {
        let f = Fake::default();
        sequence(&f, MouseKind::LeftClick, &ClickOptions::default(), |ms| {
            if ms == 100 {
                f.events.borrow_mut().push("wait100");
            }
            if ms == 10 {
                f.events.borrow_mut().push("wait10");
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(
            *f.events.borrow(),
            ["move", "wait100", "down", "wait10", "wait10", "wait10", "wait10", "up"]
        );
    }
    #[test]
    fn user_interference_and_cancel_before_down_do_not_click() {
        for cancel in [false, true] {
            let f = Fake::default();
            let r = sequence(&f, MouseKind::LeftClick, &ClickOptions::default(), |ms| {
                if ms == 100 {
                    if cancel {
                        bail!("stop");
                    }
                    f.unsafe_after_move.set(true);
                }
                Ok(())
            });
            assert!(r.is_err());
            assert_eq!(*f.events.borrow(), ["move"]);
        }
    }
    #[test]
    fn cancel_or_failure_releases_without_retry() {
        for fail in [false, true] {
            let f = Fake::default();
            f.fail_down.set(fail);
            assert!(
                sequence(&f, MouseKind::RightClick, &ClickOptions::default(), |ms| {
                    ensure!(ms != 10, "stop");
                    Ok(())
                })
                .is_err()
            );
            assert_eq!(
                *f.events.borrow(),
                if fail {
                    vec!["move", "down"]
                } else {
                    vec!["move", "down", "up"]
                }
            );
        }
    }
    #[test]
    fn panic_after_down_releases_once_without_cursor_restore() {
        let f = Fake::default();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sequence(&f, MouseKind::LeftClick, &ClickOptions::default(), |ms| {
                assert_ne!(ms, 10, "injected panic");
                Ok(())
            })
        }));
        assert!(outcome.is_err());
        assert_eq!(*f.events.borrow(), ["move", "down", "up"]);
    }
    #[test]
    fn failed_release_retries_only_up_at_most_three_times() {
        for failures in [1, 2, 3, 10] {
            let f = Fake::default();
            f.fail_ups.set(failures);
            let result = sequence(&f, MouseKind::LeftClick, &ClickOptions::default(), |_| {
                Ok(())
            });
            assert_eq!(result.is_err(), failures >= 3);
            let events = f.events.borrow();
            assert_eq!(&events[..2], &["move", "down"]);
            assert_eq!(events[2..].len(), (failures + 1).min(3) as usize);
            assert!(events[2..].iter().all(|event| *event == "up"));
        }
    }
    #[test]
    fn move_only_never_sends_button_events() {
        let f = Fake::default();
        sequence(&f, MouseKind::Move, &ClickOptions::default(), |ms| {
            assert_eq!(ms, 0);
            Ok(())
        })
        .unwrap();
        assert_eq!(*f.events.borrow(), ["move"]);
    }
    #[test]
    fn absolute_multi_monitor_points_stay_inside_pixel() {
        for (origin, extent) in [(-1920, 3840), (0, 2560), (-2560, 5120)] {
            for relative in [0, 1, 400, extent - 1] {
                let n = absolute_axis(origin + relative, origin, extent).unwrap();
                assert_eq!(
                    i64::from(n) * i64::from(extent) / 65536,
                    i64::from(relative)
                );
            }
            assert!(absolute_axis(origin - 1, origin, extent).is_err());
        }
    }
}
