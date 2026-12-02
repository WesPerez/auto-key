use anyhow::{bail, Context, Result};
use windows::Win32::Foundation::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::stealth;
use crate::window::{BoundWindow, KeyboardFocus, KeyboardTarget};

pub struct ManualReceiver<'a> {
    bound: &'a BoundWindow,
    recipient: KeyboardTarget,
}

#[derive(Clone)]
pub(crate) struct ChordReceiver {
    bound: BoundWindow,
    recipient: KeyboardTarget,
}

impl ChordReceiver {
    pub(crate) fn focused(bound: &BoundWindow) -> Option<Self> {
        let receiver = manual_receiver(bound)?;
        Some(Self {
            bound: bound.clone(),
            recipient: receiver.recipient,
        })
    }

    pub(crate) fn current(&self) -> bool {
        self.current_with_focus(|| self.bound.foreground_keyboard_focus())
    }

    fn current_with_focus(&self, focus: impl FnOnce() -> Option<KeyboardFocus>) -> bool {
        focus().and_then(|f| self.bound.keyboard_target(f)) == Some(self.recipient)
            && self.bound.owns_keyboard_target(self.recipient)
    }

    pub(crate) fn down(&self, vk: u16) -> Result<()> {
        self.down_with_focus(vk, || self.bound.foreground_keyboard_focus())
    }

    fn down_with_focus(
        &self,
        vk: u16,
        focus: impl FnOnce() -> Option<KeyboardFocus>,
    ) -> Result<()> {
        anyhow::ensure!(self.current_with_focus(focus), "组合接收窗口已切换");
        self.post(vk, false)
    }

    pub(crate) fn up(&self, vk: u16) -> Result<()> {
        // Release in the original control even after focus has moved elsewhere.
        anyhow::ensure!(
            self.bound.owns_keyboard_target(self.recipient),
            "组合接收窗口已失效"
        );
        self.post(vk, true)
    }

    pub(crate) fn repeat(&self, vk: u16) -> Result<bool> {
        self.repeat_with_focus(vk, || self.bound.foreground_keyboard_focus())
    }

    fn repeat_with_focus(
        &self,
        vk: u16,
        focus: impl FnOnce() -> Option<KeyboardFocus>,
    ) -> Result<bool> {
        ManualReceiver {
            bound: &self.bound,
            recipient: self.recipient,
        }
        .repeat_with_focus(vk, focus)
    }

    fn post(&self, vk: u16, up: bool) -> Result<()> {
        validate_vk(vk)?;
        let flags = keyboard_flags(self.recipient.thread_id, vk)
            | if up { (1 << 30) | (1 << 31) } else { 0 };
        unsafe {
            PostMessageW(
                self.recipient.hwnd,
                if up { WM_KEYUP } else { WM_KEYDOWN },
                WPARAM(usize::from(vk)),
                LPARAM(flags as isize),
            )
        }
        .context("投递组合按键失败")
    }
}

fn keyboard_flags(thread_id: u32, vk: u16) -> u32 {
    let scan = unsafe {
        MapVirtualKeyExW(
            u32::from(vk),
            MAPVK_VK_TO_VSC_EX,
            GetKeyboardLayout(thread_id),
        )
    };
    let extended = scan & 0xff00 == 0xe000 || is_extended_key(vk);
    1 | ((scan & 0xff) << 16) | (u32::from(extended) << 24)
}

pub fn manual_receiver(target: &BoundWindow) -> Option<ManualReceiver<'_>> {
    manual_receiver_with_focus(target, target.foreground_keyboard_focus()?)
}

fn manual_receiver_with_focus(
    bound: &BoundWindow,
    focus: KeyboardFocus,
) -> Option<ManualReceiver<'_>> {
    let recipient = bound.keyboard_target(focus)?;
    Some(ManualReceiver { bound, recipient })
}

impl ManualReceiver<'_> {
    pub fn repeat(&self, vk_code: u16) -> Result<bool> {
        self.repeat_with_focus(vk_code, || self.bound.foreground_keyboard_focus())
    }

    fn repeat_with_focus(
        &self,
        vk_code: u16,
        current_focus: impl FnOnce() -> Option<KeyboardFocus>,
    ) -> Result<bool> {
        validate_vk(vk_code)?;
        if !self.bound.validate() {
            bail!("绑定窗口身份已变化或窗口已失效");
        }
        let flags = keyboard_flags(self.recipient.thread_id, vk_code) | (1 << 30);
        if current_focus().and_then(|focus| self.bound.keyboard_target(focus))
            != Some(self.recipient)
        {
            return Ok(false);
        }
        self.bound.send_repeat(vk_code, || {
            unsafe {
                PostMessageW(
                    self.recipient.hwnd,
                    WM_KEYDOWN,
                    WPARAM(usize::from(vk_code)),
                    LPARAM(flags as isize),
                )
            }
            .context("投递连发 KeyDown 失败")
        })
    }
}

pub fn key_down(target: &BoundWindow, vk_code: u16) -> Result<()> {
    send_key_event(target, vk_code, false)
}

pub(crate) fn background_repeat(target: &BoundWindow, vk: u16) -> Result<()> {
    validate_vk(vk)?;
    let flags = keyboard_flags(target.thread_id(), vk) | (1 << 30);
    unsafe {
        PostMessageW(
            HWND(target.hwnd() as *mut _),
            WM_KEYDOWN,
            WPARAM(usize::from(vk)),
            LPARAM(flags as isize),
        )
    }
    .context("投递自动长按重复消息失败")
}

pub fn key_up(target: &BoundWindow, vk_code: u16) -> Result<()> {
    send_key_event(target, vk_code, true)
}

fn send_key_event(target: &BoundWindow, vk_code: u16, is_key_up: bool) -> Result<()> {
    validate_vk(vk_code)?;
    post_window_event(target, vk_code, is_key_up)
}

fn post_window_event(target: &BoundWindow, vk_code: u16, is_key_up: bool) -> Result<()> {
    if !target.validate() {
        bail!("绑定窗口身份已变化或窗口已失效");
    }
    let hwnd = HWND(target.hwnd() as *mut _);
    // SAFETY: hwnd is validated before use and the key message fields follow Win32 layout.
    unsafe {
        let scan_code = MapVirtualKeyW(vk_code as u32, MAPVK_VK_TO_VSC);
        let mut bits = 1u32 | (scan_code << 16);
        if is_extended_key(vk_code) {
            bits |= 1 << 24;
        }

        if is_key_up {
            bits |= (1 << 30) | (1 << 31);
        }

        let lparam = stealth::randomize_lparam(bits, is_key_up);

        PostMessageW(
            hwnd,
            if is_key_up { WM_KEYUP } else { WM_KEYDOWN },
            WPARAM(vk_code as usize),
            LPARAM(lparam),
        )
        .context(if is_key_up {
            "投递 KeyUp 失败"
        } else {
            "投递 KeyDown 失败"
        })?;
    }
    Ok(())
}

fn validate_vk(vk_code: u16) -> Result<()> {
    if !(1..=254).contains(&vk_code) {
        bail!("虚拟键码 {vk_code} 超出有效范围 1..=254");
    }
    Ok(())
}

fn is_extended_key(vk: u16) -> bool {
    matches!(
        vk,
        0x21 | 0x22
            | 0x23
            | 0x24
            | 0x25
            | 0x26
            | 0x27
            | 0x28
            | 0x2D
            | 0x2E
            | 0x5B
            | 0x5C
            | 0x5D
            | 0x90
            | 0xA3
            | 0xA5
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        combo::Chord, output_gate::OutputGate, rapid_fire::SimulatedKeys, resident::HoldRepeat,
    };
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use windows::core::w;

    pub(crate) struct HiddenWindow(pub(crate) HWND);

    impl HiddenWindow {
        pub(crate) fn create(parent: HWND) -> Self {
            let style = if parent.0.is_null() {
                WS_POPUP
            } else {
                WS_CHILD
            };
            Self(
                unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        w!("STATIC"),
                        w!("AutoKeyRust input test"),
                        style,
                        0,
                        0,
                        40,
                        40,
                        parent,
                        None,
                        None,
                        None,
                    )
                }
                .unwrap(),
            )
        }

        pub(crate) fn key_message(&self) -> Option<MSG> {
            let mut msg = MSG::default();
            unsafe {
                PeekMessageW(&mut msg, self.0, WM_KEYDOWN, WM_KEYUP, PM_REMOVE)
                    .as_bool()
                    .then_some(msg)
            }
        }
    }

    impl Drop for HiddenWindow {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    #[test]
    fn manual_repeat_reaches_focused_child_and_skips_changed_focus() {
        let root = HiddenWindow::create(HWND::default());
        let child = HiddenWindow::create(root.0);
        let other_child = HiddenWindow::create(root.0);
        let unrelated = HiddenWindow::create(HWND::default());
        let bound = BoundWindow::capture_for_test(root.0).unwrap();
        let focus = |focused| KeyboardFocus {
            foreground: root.0,
            active: root.0,
            focused,
        };

        let receiver = manual_receiver_with_focus(&bound, focus(child.0)).unwrap();
        assert!(receiver
            .repeat_with_focus(b'S'.into(), || Some(focus(child.0)))
            .unwrap());
        let msg = child
            .key_message()
            .expect("child receives the repeat message");
        assert_eq!(msg.hwnd, child.0);
        assert_eq!(msg.message, WM_KEYDOWN);
        assert_eq!(msg.wParam, WPARAM(b'S'.into()));
        assert_eq!(msg.lParam.0 & 0xffff, 1);
        assert_ne!(msg.lParam.0 & (1 << 30), 0);
        assert_eq!(msg.lParam.0 & (1 << 31), 0);
        assert!(root.key_message().is_none());
        assert!(
            child.key_message().is_none(),
            "repeat has no synthetic release"
        );

        assert!(!receiver
            .repeat_with_focus(b'S'.into(), || Some(focus(other_child.0)))
            .unwrap());
        assert!(!receiver
            .repeat_with_focus(b'S'.into(), || Some(KeyboardFocus {
                foreground: unrelated.0,
                ..focus(child.0)
            }))
            .unwrap());
        assert!(manual_receiver_with_focus(&bound, focus(unrelated.0)).is_none());
        assert!(child.key_message().is_none());
        assert!(other_child.key_message().is_none());
        assert!(unrelated.key_message().is_none());

        let root_receiver = manual_receiver_with_focus(&bound, focus(root.0)).unwrap();
        assert!(root_receiver
            .repeat_with_focus(0x27, || Some(focus(root.0)))
            .unwrap());
        let right = root.key_message().unwrap();
        assert_eq!(right.hwnd, root.0);
        assert_eq!(right.message, WM_KEYDOWN);
        assert_eq!(right.lParam.0 & (1 << 24), 1 << 24);
    }

    #[test]
    fn held_s_reaches_focused_window_across_unconfigured_a_press_and_release() {
        const S: u16 = b'S' as u16;
        const A: u16 = b'A' as u16;
        let root = HiddenWindow::create(HWND::default());
        let child = HiddenWindow::create(root.0);
        let bound = BoundWindow::capture_for_test(root.0).unwrap();
        let focus = || KeyboardFocus {
            foreground: root.0,
            active: root.0,
            focused: child.0,
        };
        let receiver = manual_receiver_with_focus(&bound, focus()).unwrap();
        let keys = SimulatedKeys::default();
        let watched_s = keys.watch(S, false);
        let mut hold = HoldRepeat::default();
        let gate = OutputGate::default();
        let started = Instant::now();
        let interval = Duration::from_millis(20);
        let mut tick = |step, s_down| {
            let now = started + interval * step;
            hold.tick(
                now,
                S,
                watched_s.press_simulated(now, s_down),
                interval,
                &gate,
                || receiver.repeat_with_focus(S, || Some(focus())),
            )
            .unwrap();
        };
        let expect_repeat = |phase| {
            let message = child.key_message().unwrap_or_else(|| panic!("{phase}"));
            assert_eq!(message.hwnd, child.0, "{phase}");
            assert_eq!(message.message, WM_KEYDOWN, "{phase}");
            assert_eq!(message.wParam, WPARAM(usize::from(S)), "{phase}");
            assert_ne!(message.lParam.0 & (1 << 30), 0, "{phase}");
            assert!(child.key_message().is_none(), "{phase}");
        };

        keys.observe(S, true, false);
        tick(0, true);
        assert!(
            child.key_message().is_none(),
            "the first physical down passes through"
        );
        tick(1, true);
        expect_repeat("first repeat while S is held");
        tick(2, true);
        expect_repeat("second repeat while S is held");

        keys.observe(A, true, false);
        tick(3, true);
        expect_repeat("S continues after A is pressed");
        keys.observe(A, false, true);
        tick(4, true);
        expect_repeat("S continues after A is released");

        keys.observe(S, false, true);
        // Even before the next asynchronous sample reflects the release,
        // the hook's S-up edge must stop sending.
        tick(5, true);
        tick(6, false);
        assert!(
            child.key_message().is_none(),
            "S stops after physical release"
        );
        assert!(root.key_message().is_none());
    }

    #[test]
    fn chord_reaches_only_the_original_hidden_control_and_releases_in_reverse() {
        const A: u16 = b'A' as u16;
        const D: u16 = b'D' as u16;
        const G: u16 = b'G' as u16;
        const S: u16 = b'S' as u16;
        let root = HiddenWindow::create(HWND::default());
        let child = HiddenWindow::create(root.0);
        let sibling = HiddenWindow::create(root.0);
        let unrelated = HiddenWindow::create(HWND::default());
        let bound = BoundWindow::capture_for_test(root.0).unwrap();
        let focus_at = |foreground, focused| KeyboardFocus {
            foreground,
            active: root.0,
            focused,
        };
        let receiver = ChordReceiver {
            recipient: bound.keyboard_target(focus_at(root.0, child.0)).unwrap(),
            bound,
        };
        let focus = || Some(focus_at(root.0, child.0));
        let gate = Arc::new(OutputGate::default());
        let assert_messages = |expected: &[(u16, u32, isize)]| {
            for &(vk, message, transition_bits) in expected {
                let received = child.key_message().expect("original control receives key");
                assert_eq!(received.hwnd, child.0);
                assert_eq!(received.wParam, WPARAM(usize::from(vk)));
                assert_eq!(received.message, message);
                assert_eq!(received.lParam.0 & (3 << 30), transition_bits);
            }
            assert!(child.key_message().is_none());
            assert!(root.key_message().is_none());
            assert!(sibling.key_message().is_none());
            assert!(unrelated.key_message().is_none());
        };

        let mut chord = Chord::try_start(gate.clone(), &[A, D, G], S).unwrap();
        for index in 0..4 {
            assert_eq!(
                chord
                    .advance(|key| receiver.down_with_focus(key, focus))
                    .unwrap(),
                index == 3
            );
        }
        assert!(receiver.repeat_with_focus(S, focus).unwrap());
        chord.release(|key| receiver.up(key)).unwrap();
        assert_messages(&[
            (A, WM_KEYDOWN, 0),
            (D, WM_KEYDOWN, 0),
            (G, WM_KEYDOWN, 0),
            (S, WM_KEYDOWN, 0),
            (S, WM_KEYDOWN, 1 << 30),
            (S, WM_KEYUP, 3 << 30),
            (G, WM_KEYUP, 3 << 30),
            (D, WM_KEYUP, 3 << 30),
            (A, WM_KEYUP, 3 << 30),
        ]);

        let mut chord = Chord::try_start(gate, &[A, D, G], S).unwrap();
        assert!(!chord
            .advance(|key| receiver.down_with_focus(key, focus))
            .unwrap());
        assert!(!chord
            .advance(|key| receiver.down_with_focus(key, focus))
            .unwrap());
        let changed = || Some(focus_at(root.0, sibling.0));
        let outside = || Some(focus_at(unrelated.0, child.0));
        assert!(chord
            .advance(|key| receiver.down_with_focus(key, changed))
            .is_err());
        assert!(chord
            .advance(|key| receiver.down_with_focus(key, outside))
            .is_err());
        assert!(!receiver.repeat_with_focus(S, changed).unwrap());
        assert!(!receiver.repeat_with_focus(S, outside).unwrap());
        chord.release(|key| receiver.up(key)).unwrap();
        assert_messages(&[
            (A, WM_KEYDOWN, 0),
            (D, WM_KEYDOWN, 0),
            (D, WM_KEYUP, 3 << 30),
            (A, WM_KEYUP, 3 << 30),
        ]);
    }

    #[test]
    fn validates_virtual_key_range() {
        assert!(validate_vk(0).is_err());
        assert!(validate_vk(0x41).is_ok());
        assert!(validate_vk(255).is_err());
    }
}
