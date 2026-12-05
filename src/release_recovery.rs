//! Failed releases outlive their scheduler/chord, but never a replacement down.
use crate::window::{BoundWindow, KeyboardTarget};
use anyhow::{bail, Context, Result};
use parking_lot::{Condvar, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_KEYDOWN, WM_KEYUP};

const MAX_PENDING: usize = 512;
const RETRY_LIFETIME: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(250);
static PASSED_INPUT: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

// Called only for input actually passed to Windows, including modifiers and
// injected input. Independent of rebinding/history and never locks in the hook.
pub(crate) fn passed_input(vk: u16, down: bool) {
    if let Some(stamp) = PASSED_INPUT.get(usize::from(vk)) {
        let _ = stamp.fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            Some((old.wrapping_add(2) & !1) | u64::from(down))
        });
    }
}
fn physical_stamp(vk: u16) -> u64 {
    PASSED_INPUT[usize::from(vk)].load(Ordering::Acquire)
}

struct Pending {
    bound: BoundWindow,
    hwnd: isize,
    thread_id: u32,
    vk: u16,
    flags: isize,
    next: Instant,
    expires: Instant,
    delay: Duration,
}

impl Pending {
    fn recipient(&self) -> KeyboardTarget {
        KeyboardTarget {
            hwnd: HWND(self.hwnd as *mut _),
            thread_id: self.thread_id,
        }
    }
    fn valid(&self) -> bool {
        self.bound.owns_keyboard_target(self.recipient())
    }
    fn send(&self) -> Result<()> {
        post_native(self.recipient(), self.vk, WM_KEYUP, self.flags)
    }
    fn passed_input_is_held(&self) -> bool {
        // The physical Down may precede the failed old Up, so a generation
        // sampled at failure cannot establish which press owns this hold.
        physical_stamp(self.vk) & 1 != 0
    }
}

#[derive(Default)]
struct State {
    pending: Vec<Pending>,
    stopping: Option<Instant>,
}

#[derive(Default)]
struct Broker {
    state: Mutex<State>,
    wake: Condvar,
}

static BROKER: OnceLock<Arc<Broker>> = OnceLock::new();

pub struct Session {
    broker: Arc<Broker>,
    worker: Option<JoinHandle<()>>,
}

impl Session {
    pub fn start() -> Result<Self> {
        let broker = Arc::new(Broker::default());
        // A second service in one process is a programming error, not another worker.
        if BROKER.get().is_some() {
            bail!("释放恢复服务已启动");
        }
        let worker_broker = broker.clone();
        let worker = thread::Builder::new()
            .name("key-release-recovery".into())
            .spawn(move || worker_broker.run())
            .context("无法启动释放恢复服务")?;
        if BROKER.set(broker.clone()).is_err() {
            broker.state.lock().stopping = Some(Instant::now());
            broker.wake.notify_one();
            let _ = worker.join();
            bail!("释放恢复服务重复启动");
        }
        Ok(Self {
            broker,
            worker: Some(worker),
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.broker.state.lock().stopping = Some(Instant::now() + SHUTDOWN_GRACE);
        self.broker.wake.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn post_native(target: KeyboardTarget, vk: u16, message: u32, flags: isize) -> Result<()> {
    unsafe { PostMessageW(target.hwnd, message, WPARAM(vk as usize), LPARAM(flags)) }
        .context("投递按键失败")
}

pub(crate) fn post(
    bound: &BoundWindow,
    recipient: KeyboardTarget,
    vk: u16,
    message: u32,
    flags: isize,
) -> Result<()> {
    if let Some(broker) = BROKER.get() {
        broker.post(bound, recipient, vk, message, flags)
    } else {
        // Unit tests without a process service still use the ordinary native path.
        post_native(recipient, vk, message, flags)
    }
}

impl Broker {
    fn post(
        &self,
        bound: &BoundWindow,
        recipient: KeyboardTarget,
        vk: u16,
        message: u32,
        flags: isize,
    ) -> Result<()> {
        let mut state = self.state.lock();
        let matches = |p: &Pending| {
            p.hwnd == recipient.hwnd.0 as isize && p.thread_id == recipient.thread_id && p.vk == vk
        };
        if message == WM_KEYDOWN {
            if let Some(index) = state.pending.iter().position(matches) {
                let old = &state.pending[index];
                if old.valid() && !old.passed_input_is_held() {
                    // This lock also covers the new Down. No delayed Up may follow it.
                    old.send().context("上次松开尚未成功，本次按下已取消")?;
                    state.pending.remove(index);
                } else if !old.valid() {
                    state.pending.remove(index);
                }
            }
        }
        let result = post_native(recipient, vk, message, flags);
        // Only a successfully queued Down can inherit the outstanding release.
        if message == WM_KEYDOWN && result.is_ok() {
            state.pending.retain(|p| !matches(p));
        }
        if message == WM_KEYUP {
            if result.is_ok() {
                state.pending.retain(|p| !matches(p));
            } else if !state.pending.iter().any(matches) {
                if state.pending.len() >= MAX_PENDING {
                    bail!("待释放队列已满，按键 {vk} 未能释放");
                }
                let now = Instant::now();
                state.pending.push(Pending {
                    bound: bound.clone(),
                    hwnd: recipient.hwnd.0 as isize,
                    thread_id: recipient.thread_id,
                    vk,
                    flags,
                    next: now + Duration::from_millis(20),
                    expires: now + RETRY_LIFETIME,
                    delay: Duration::from_millis(20),
                });
                self.wake.notify_one();
            }
        }
        result
    }

    fn retry(&self, now: Instant) -> Vec<String> {
        let mut state = self.state.lock();
        let stop = state.stopping.is_some_and(|at| now >= at);
        let mut errors = Vec::new();
        state.pending.retain_mut(|p| {
            if !p.valid() {
                return false;
            }
            if now < p.next && !stop {
                return true;
            }
            // A passed Down can belong to another foreground window: do not
            // forget the original release. Defer until Up to avoid interrupting
            // a newer physical hold, or transfer it to a new generated Down.
            if !p.passed_input_is_held() && p.send().is_ok() {
                return false;
            }
            if now >= p.expires || stop {
                errors.push(format!("按键 {} 在原窗口仍未能释放，已停止重试", p.vk));
                return false;
            }
            p.delay = (p.delay * 2).min(Duration::from_millis(250));
            p.next = now + p.delay;
            true
        });
        errors
    }

    fn run(&self) {
        loop {
            for error in self.retry(Instant::now()) {
                crate::logging::log_error("key_release_recovery", &error);
            }
            let mut state = self.state.lock();
            if state.stopping.is_some() && state.pending.is_empty() {
                break;
            }
            let next = state
                .pending
                .iter()
                .map(|p| p.next)
                .chain(state.stopping)
                .min();
            if let Some(at) = next {
                self.wake
                    .wait_for(&mut state, at.saturating_duration_since(Instant::now()));
            } else {
                self.wake.wait(&mut state);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::tests::HiddenWindow;
    use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE, WM_APP};

    fn fill(hwnd: HWND) {
        for _ in 0..20_000 {
            if unsafe { PostMessageW(hwnd, WM_APP + 99, WPARAM(0), LPARAM(0)) }.is_err() {
                return;
            }
        }
        panic!("test queue did not fill");
    }
    fn drain(hwnd: HWND) {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, hwnd, WM_APP + 99, WM_APP + 99, PM_REMOVE) }.as_bool()
        {
        }
    }
    fn fixture() -> (HiddenWindow, BoundWindow, KeyboardTarget) {
        let window = HiddenWindow::create(HWND::default());
        let bound = BoundWindow::capture_for_test(window.0).unwrap();
        let target = bound.automatic_keyboard_target();
        (window, bound, target)
    }

    #[test]
    fn full_queue_recovers_original_release_and_orders_next_down() {
        let (window, bound, target) = fixture();
        let broker = Arc::new(Broker::default());
        let worker_broker = broker.clone();
        let worker = thread::spawn(move || worker_broker.run());
        // Cover ordinary, combo and repeat releases through their common sender.
        for vk in [65, 68, 83] {
            broker.post(&bound, target, vk, WM_KEYDOWN, 1).unwrap();
            assert_eq!(window.key_message().unwrap().message, WM_KEYDOWN);
        }
        fill(window.0);
        for vk in [83, 68, 65] {
            assert!(broker
                .post(&bound, target, vk, WM_KEYUP, (3u32 << 30) as isize)
                .is_err());
        }
        assert_eq!(broker.state.lock().pending.len(), 3);
        drain(window.0);
        let limit = Instant::now() + Duration::from_secs(2);
        let mut released = Vec::new();
        while released.len() < 3 && Instant::now() < limit {
            if let Some(msg) = window.key_message() {
                assert_eq!(msg.message, WM_KEYUP);
                released.push(msg.wParam.0);
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
        broker.state.lock().stopping = Some(Instant::now());
        broker.wake.notify_one();
        worker.join().unwrap();
        assert_eq!(released, [83, 68, 65]);

        fill(window.0);
        assert!(broker.post(&bound, target, 83, WM_KEYUP, 0).is_err());
        assert!(broker.post(&bound, target, 83, WM_KEYDOWN, 0).is_err());
        drain(window.0);
        broker.post(&bound, target, 83, WM_KEYDOWN, 0).unwrap();
        assert_eq!(window.key_message().unwrap().message, WM_KEYUP);
        assert_eq!(window.key_message().unwrap().message, WM_KEYDOWN);
        broker.retry(Instant::now() + Duration::from_secs(1));
        assert!(window.key_message().is_none());
        broker.post(&bound, target, 83, WM_KEYUP, 0).unwrap();
    }

    #[test]
    fn recovery_is_bounded_and_never_uses_a_new_target() {
        let (old, bound, target) = fixture();
        let (new, new_bound, new_target) = fixture();
        let broker = Broker::default();
        fill(old.0);
        assert!(broker.post(&bound, target, 83, WM_KEYUP, 0).is_err());
        // Both windows share this test thread/queue, so free room before new output.
        drain(old.0);
        broker
            .post(&new_bound, new_target, 83, WM_KEYDOWN, 0)
            .unwrap();
        broker.retry(Instant::now() + Duration::from_millis(30));
        assert_eq!(old.key_message().unwrap().message, WM_KEYUP);
        assert_eq!(new.key_message().unwrap().message, WM_KEYDOWN);
        assert!(new.key_message().is_none());

        fill(old.0);
        for _ in 0..100 {
            assert!(broker.post(&bound, target, 83, WM_KEYUP, 0).is_err());
        }
        assert_eq!(broker.state.lock().pending.len(), 1);
        let errors = broker.retry(Instant::now() + RETRY_LIFETIME + Duration::from_secs(1));
        assert_eq!(errors.len(), 1);
        assert!(broker.state.lock().pending.is_empty());
        drain(old.0);

        fill(old.0);
        assert!(broker.post(&bound, target, 83, WM_KEYUP, 0).is_err());
        drain(old.0);
        drop(old);
        assert!(broker
            .retry(Instant::now() + Duration::from_secs(1))
            .is_empty());
        assert!(broker.state.lock().pending.is_empty());
    }

    #[test]
    fn a_new_passed_hold_defers_old_up_or_transfers_it_to_new_output() {
        let (window, bound, target) = fixture();
        let broker = Broker::default();
        for next_down in [false, true] {
            fill(window.0);
            assert!(broker.post(&bound, target, 88, WM_KEYUP, 0).is_err());
            passed_input(88, true);
            assert!(broker.post(&bound, target, 88, WM_KEYDOWN, 0).is_err());
            assert_eq!(broker.state.lock().pending.len(), 1);
            drain(window.0);
            if next_down {
                broker.post(&bound, target, 88, WM_KEYDOWN, 0).unwrap();
                assert_eq!(window.key_message().unwrap().message, WM_KEYDOWN);
            } else {
                broker.retry(Instant::now() + Duration::from_secs(1));
                assert_eq!(broker.state.lock().pending.len(), 1);
                assert!(window.key_message().is_none());
                // This input could have gone to a different application. Its
                // release must not erase our original target's pending Up.
                passed_input(88, false);
                broker.retry(Instant::now() + Duration::from_secs(2));
                assert_eq!(window.key_message().unwrap().message, WM_KEYUP);
            }
            assert!(window.key_message().is_none());
            assert!(broker.state.lock().pending.is_empty());
            passed_input(88, false);
        }
    }

    #[test]
    fn shutdown_finishes_with_a_persistently_full_receiver_queue() {
        let (window, bound, target) = fixture();
        let broker = Arc::new(Broker::default());
        fill(window.0);
        assert!(broker.post(&bound, target, 89, WM_KEYUP, 0).is_err());
        let worker_broker = broker.clone();
        let worker = thread::spawn(move || worker_broker.run());
        let started = Instant::now();
        drop(Session {
            broker: broker.clone(),
            worker: Some(worker),
        });
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(broker.state.lock().pending.is_empty());
        drain(window.0);
    }

    #[test]
    fn a_passed_down_before_release_failure_also_defers_recovery() {
        let (window, bound, target) = fixture();
        let broker = Broker::default();
        passed_input(90, true);
        fill(window.0);
        assert!(broker.post(&bound, target, 90, WM_KEYUP, 0).is_err());
        drain(window.0);
        broker.retry(Instant::now() + Duration::from_secs(1));
        assert!(window.key_message().is_none());
        assert_eq!(broker.state.lock().pending.len(), 1);
        passed_input(90, false);
        broker.retry(Instant::now() + Duration::from_secs(2));
        assert_eq!(window.key_message().unwrap().message, WM_KEYUP);
        assert!(broker.state.lock().pending.is_empty());
    }
}
