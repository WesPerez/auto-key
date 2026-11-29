use crate::config::{AppPreferences, Config, KeyConfig, KEY_SLOT_COUNT, MAX_DELAY_MS};
use crate::{humanizer, input, window, AppCommand};
use anyhow::{Context, Result};
use parking_lot::{Mutex, RwLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const BINDING_CHECK_INTERVAL: Duration = Duration::from_millis(500);

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(period_ms: u32) -> u32;
    fn timeEndPeriod(period_ms: u32) -> u32;
}

struct ActiveTimerResolution(bool);

impl ActiveTimerResolution {
    fn acquire() -> Self {
        // Request finer wakeups only while an actual schedule is active.
        Self(unsafe { timeBeginPeriod(1) == 0 })
    }
}

impl Drop for ActiveTimerResolution {
    fn drop(&mut self) {
        if self.0 {
            unsafe { timeEndPeriod(1) };
        }
    }
}

pub struct AutomationEngine {
    worker: Option<JoinHandle<()>>,
    shutdown: std::sync::mpsc::Sender<AppCommand>,
    active_profile: Arc<RwLock<Option<String>>>,
}

impl AutomationEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        commands: Receiver<AppCommand>,
        shutdown: std::sync::mpsc::Sender<AppCommand>,
        config: Arc<RwLock<Config>>,
        is_running: Arc<AtomicBool>,
        key_running: Arc<RwLock<Vec<bool>>>,
        bound_window: Arc<window::WindowBinding>,
        status: Arc<RwLock<String>>,
        preferences: Arc<RwLock<AppPreferences>>,
        profile_edit_gate: Arc<Mutex<()>>,
    ) -> Result<Self> {
        let panic_running = is_running.clone();
        let panic_key_running = key_running.clone();
        let panic_status = status.clone();
        let active_profile = Arc::new(RwLock::new(None));
        let worker_active_profile = active_profile.clone();
        let worker = thread::Builder::new()
            .name(crate::stealth::random_thread_name())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_engine(
                        commands,
                        config,
                        is_running,
                        key_running,
                        bound_window,
                        status,
                        preferences,
                        profile_edit_gate,
                        &worker_active_profile,
                    );
                }));
                if result.is_err() {
                    panic_running.store(false, Ordering::Release);
                    *worker_active_profile.write() = None;
                    panic_key_running.write().fill(false);
                    *panic_status.write() = "调度线程异常退出".to_owned();
                }
            })
            .context("无法启动调度线程")?;

        Ok(Self {
            worker: Some(worker),
            shutdown,
            active_profile,
        })
    }

    pub fn active_profile(&self) -> Arc<RwLock<Option<String>>> {
        self.active_profile.clone()
    }

    pub fn join(&mut self) {
        // Also stop on stack unwinding: joining an idle receiver with live
        // hook/UI senders would otherwise wait forever after a GUI panic.
        if let Some(worker) = self.worker.take() {
            let _ = self.shutdown.send(AppCommand::Exit);
            let _ = worker.join();
        }
    }
}

impl Drop for AutomationEngine {
    fn drop(&mut self) {
        self.join();
    }
}

#[derive(Debug, Clone)]
struct RunKey {
    index: usize,
    config: KeyConfig,
}

struct RunBinding {
    binding: Arc<window::WindowBinding>,
    snapshot: window::BindingSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Continue,
    Stop,
    Exit,
}

#[allow(clippy::too_many_arguments)]
fn run_engine(
    commands: Receiver<AppCommand>,
    config: Arc<RwLock<Config>>,
    is_running: Arc<AtomicBool>,
    key_running: Arc<RwLock<Vec<bool>>>,
    bound_window: Arc<window::WindowBinding>,
    status: Arc<RwLock<String>>,
    preferences: Arc<RwLock<AppPreferences>>,
    profile_edit_gate: Arc<Mutex<()>>,
    active_profile: &RwLock<Option<String>>,
) {
    while let Ok(command) = commands.recv() {
        let should_start = match command {
            AppCommand::Start => true,
            AppCommand::ToggleRunning => !is_running.load(Ordering::Acquire),
            AppCommand::Exit => return,
            AppCommand::Stop => false,
        };
        if !should_start {
            set_stopped(&is_running, &key_running, &status, "已停止");
            continue;
        }

        let (snapshot, profile_name) = {
            let _gate = profile_edit_gate.lock();
            (
                config.read().clone(),
                preferences.read().selected_config.clone(),
            )
        };
        if let Some(error) = snapshot.validation_error() {
            set_stopped(&is_running, &key_running, &status, &error);
            continue;
        }
        if snapshot.max_loops == 0 {
            set_stopped(
                &is_running,
                &key_running,
                &status,
                "循环次数为 0，没有执行任务",
            );
            continue;
        }

        let Some(binding_snapshot) = bound_window.snapshot() else {
            set_stopped(
                &is_running,
                &key_running,
                &status,
                "未绑定目标窗口，请先选择窗口",
            );
            continue;
        };
        if !bound_window.is_current(&binding_snapshot) {
            bound_window.clear_if_current(&binding_snapshot);
            set_stopped(
                &is_running,
                &key_running,
                &status,
                "绑定窗口身份已变化或窗口已失效，请重新选择窗口",
            );
            continue;
        }
        let run_binding = RunBinding {
            binding: bound_window.clone(),
            snapshot: binding_snapshot,
        };

        let keys: Vec<RunKey> = snapshot
            .keys
            .iter()
            .cloned()
            .enumerate()
            .filter(|(_, key)| key.enabled && key.vk_code > 0)
            .map(|(index, config)| RunKey { index, config })
            .collect();

        humanizer::set_timing_variation_level(snapshot.timing_variation_level);
        humanizer::reset();
        *active_profile.write() = Some(profile_name);
        is_running.store(true, Ordering::Release);
        *status.write() = format!("运行中，共 {} 个按键", keys.len());

        let outcome = {
            let _resolution = ActiveTimerResolution::acquire();
            run_schedule(
                &commands,
                &snapshot,
                &keys,
                &key_running,
                &run_binding,
                || Duration::from_millis(humanizer::next_press_duration() as u64),
            )
        };

        key_running.write().fill(false);
        is_running.store(false, Ordering::Release);
        *active_profile.write() = None;
        if let Some(failure) = outcome.failure {
            // A queue/permissions error does not make a live window invalid.
            // Clear only an invalid binding and never touch a replacement.
            let still_current = run_binding.still_current();
            let invalid_selection_cleared =
                !still_current && run_binding.binding.clear_if_current(&run_binding.snapshot);
            let message = match failure {
                RunFailure::BindingInvalid if invalid_selection_cleared => {
                    "绑定窗口身份已变化或窗口已失效，请重新选择窗口".to_owned()
                }
                RunFailure::BindingInvalid => "绑定目标已更改，本次运行已停止".to_owned(),
                RunFailure::Key { index, error } => {
                    format!("按键 [{}] 发送失败: {error}", keys[index].config.key_name)
                }
            };
            crate::logging::log_error("schedule", &message);
            let mut status = status.write();
            if still_current || invalid_selection_cleared || status.starts_with("运行中") {
                *status = message;
            }
        }
        match outcome.control {
            Control::Continue => *status.write() = "已完成".to_owned(),
            Control::Stop => {
                let mut status = status.write();
                if status.starts_with("运行中") {
                    *status = "已停止".to_owned();
                }
            }
            Control::Exit => return,
        }
    }
}

#[derive(Debug)]
struct RunOutcome {
    control: Control,
    failure: Option<RunFailure>,
}

#[derive(Debug)]
enum RunFailure {
    BindingInvalid,
    Key { index: usize, error: anyhow::Error },
}

trait PressTarget {
    fn still_current(&self) -> bool;
    fn down(&self, vk: u16) -> Result<()>;
    fn up(&self, vk: u16) -> Result<()>;
}

impl PressTarget for RunBinding {
    fn still_current(&self) -> bool {
        self.binding.is_current(&self.snapshot)
    }

    fn down(&self, vk: u16) -> Result<()> {
        self.binding
            .with_current_target(&self.snapshot, |target| input::key_down(target, vk))
    }

    fn up(&self, vk: u16) -> Result<()> {
        // Release on the exact old target even if the selection changed. The input
        // layer still validates its identity, so it will not hit a reused HWND.
        input::key_up(self.snapshot.target(), vk)
    }
}

struct HeldKeys<'a, T: PressTarget> {
    target: &'a T,
    slots: [Option<usize>; 255],
}

impl<'a, T: PressTarget> HeldKeys<'a, T> {
    fn new(target: &'a T) -> Self {
        Self {
            target,
            slots: [None; 255],
        }
    }

    fn down(&mut self, index: usize, vk: u16) -> Result<()> {
        self.target.down(vk)?;
        self.slots[usize::from(vk)] = Some(index);
        Ok(())
    }

    fn up(&mut self, vk: u16) -> Result<()> {
        self.target.up(vk)?;
        self.slots[usize::from(vk)] = None;
        Ok(())
    }

    fn release_remaining(&mut self) -> Option<RunFailure> {
        // Try every held key, including an up that failed on the regular path.
        // A failed release must not turn an already-consumed Exit into Stop.
        let mut failure = None;
        for (vk, held) in self.slots.iter_mut().enumerate() {
            if let Some(index) = held.take() {
                if let Err(error) = self.target.up(vk as u16) {
                    failure.get_or_insert(RunFailure::Key { index, error });
                }
            }
        }
        failure
    }
}

impl<T: PressTarget> Drop for HeldKeys<'_, T> {
    fn drop(&mut self) {
        // Also give the target a release if this worker is unwinding.
        let _ = self.release_remaining();
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Ready(Instant),
    Held {
        release_due: Instant,
        scheduled_start: Instant,
    },
    Cooldown(Instant),
    Done,
}

impl Phase {
    fn next_event(self, vk_is_held: bool) -> Option<(Instant, u8)> {
        match self {
            Self::Held { release_due, .. } => Some((release_due, 0)),
            Self::Cooldown(due) => Some((due, 1)),
            Self::Ready(due) if !vk_is_held => Some((due, 2)),
            _ => None,
        }
    }
}

struct Slot {
    phase: Phase,
    completed: u32,
}

fn run_schedule(
    commands: &Receiver<AppCommand>,
    config: &Config,
    keys: &[RunKey],
    key_running: &RwLock<Vec<bool>>,
    target: &impl PressTarget,
    press_duration: impl Fn() -> Duration,
) -> RunOutcome {
    let mut held = HeldKeys::new(target);
    let result = run_scheduled_events(
        commands,
        config,
        keys,
        key_running,
        &mut held,
        press_duration,
    );
    let mut outcome = match result {
        Ok(control) => RunOutcome {
            control,
            failure: None,
        },
        Err(failure) => RunOutcome {
            control: Control::Stop,
            failure: Some(failure),
        },
    };
    let cleanup_failure = held.release_remaining();
    if outcome.failure.is_none() {
        outcome.failure = cleanup_failure;
    }
    outcome
}

fn run_scheduled_events<T: PressTarget>(
    commands: &Receiver<AppCommand>,
    config: &Config,
    keys: &[RunKey],
    key_running: &RwLock<Vec<bool>>,
    held: &mut HeldKeys<'_, T>,
    press_duration: impl Fn() -> Duration,
) -> std::result::Result<Control, RunFailure> {
    let independent = config.independent_loop;
    let now = Instant::now();
    let mut slots: Vec<_> = keys
        .iter()
        .enumerate()
        .map(|(index, key)| {
            let active = independent || index == 0;
            set_key_running(key_running, key.index, active);
            Slot {
                phase: if active {
                    Phase::Ready(now)
                } else {
                    Phase::Done
                },
                completed: 0,
            }
        })
        .collect();
    let mut next_binding_check = now + BINDING_CHECK_INTERVAL;
    let mut completed_cycles = 0u32;

    loop {
        // Prioritize a pending stop even if multiple key events are already due.
        match queued_control(commands) {
            Control::Continue => {}
            control => return Ok(control),
        }

        let now = Instant::now();
        if now >= next_binding_check {
            if !held.target.still_current() {
                return Err(RunFailure::BindingInvalid);
            }
            next_binding_check = now + BINDING_CHECK_INTERVAL;
        }

        // At most 20 slots. A ready slot sharing a held VK becomes eligible as
        // soon as that VK is released, so up/down pairs cannot overlap.
        let next = slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                let vk = usize::from(keys[index].config.vk_code);
                slot.phase
                    .next_event(held.slots[vk].is_some())
                    .map(|(deadline, priority)| (deadline, priority, index))
            })
            .min_by_key(|&(deadline, priority, index)| {
                // Catch up on already-due releases before starting additional
                // presses, without releasing any key before its own deadline.
                let ready_priority = if deadline <= now { priority } else { u8::MAX };
                (ready_priority, deadline, index)
            });
        let Some((due, _, index)) = next else {
            return Ok(Control::Continue);
        };
        if due > now {
            let deadline = due.min(next_binding_check);
            match wait_for_control(commands, deadline.saturating_duration_since(Instant::now())) {
                Control::Continue => continue,
                control => return Ok(control),
            }
        }

        let key = &keys[index];
        let vk = key.config.vk_code;
        let slot = &mut slots[index];
        match slot.phase {
            Phase::Ready(scheduled_due) => {
                let scheduled_start = if independent { scheduled_due } else { now };
                held.down(index, vk)
                    .map_err(|error| RunFailure::Key { index, error })?;
                slot.phase = Phase::Held {
                    release_due: Instant::now() + press_duration(),
                    scheduled_start,
                };
            }
            Phase::Held {
                scheduled_start, ..
            } => {
                held.up(vk)
                    .map_err(|error| RunFailure::Key { index, error })?;
                slot.completed = slot.completed.saturating_add(1);
                slot.phase = if independent && reached_limit(config.max_loops, slot.completed) {
                    set_key_running(key_running, key.index, false);
                    Phase::Done
                } else {
                    let next = next_scheduled_due(scheduled_start, calculate_delay(config, key));
                    if independent {
                        Phase::Ready(next)
                    } else {
                        Phase::Cooldown(next)
                    }
                };
            }
            Phase::Cooldown(_) => {
                set_key_running(key_running, key.index, false);
                slot.phase = Phase::Done;
                let next_index = if index + 1 == keys.len() {
                    completed_cycles = completed_cycles.saturating_add(1);
                    if reached_limit(config.max_loops, completed_cycles) {
                        return Ok(Control::Continue);
                    }
                    0
                } else {
                    index + 1
                };
                slots[next_index].phase = Phase::Ready(Instant::now());
                set_key_running(key_running, keys[next_index].index, true);
            }
            Phase::Done => unreachable!("inactive slots cannot have a scheduled event"),
        }
    }
}

fn queued_control(commands: &Receiver<AppCommand>) -> Control {
    loop {
        match commands.try_recv() {
            Ok(AppCommand::Start) => {}
            Ok(AppCommand::Exit) | Err(TryRecvError::Disconnected) => return Control::Exit,
            Ok(AppCommand::Stop | AppCommand::ToggleRunning) => return Control::Stop,
            Err(TryRecvError::Empty) => return Control::Continue,
        }
    }
}

fn wait_for_control(commands: &Receiver<AppCommand>, duration: Duration) -> Control {
    match commands.recv_timeout(duration) {
        Ok(AppCommand::Start) | Err(RecvTimeoutError::Timeout) => Control::Continue,
        Ok(AppCommand::Exit) | Err(RecvTimeoutError::Disconnected) => Control::Exit,
        Ok(AppCommand::Stop | AppCommand::ToggleRunning) => Control::Stop,
    }
}

fn next_scheduled_due(previous_due: Instant, delay: Duration) -> Instant {
    let now = Instant::now();
    previous_due
        .checked_add(delay)
        .map_or(now, |due| due.max(now))
}

fn calculate_delay(config: &Config, key: &RunKey) -> Duration {
    let combined_range = key
        .config
        .random_range
        .saturating_add(config.global_random_delay)
        .min(MAX_DELAY_MS);

    Duration::from_millis(
        humanizer::next_delay(key.config.base_delay, combined_range, key.index) as u64,
    )
}

fn reached_limit(max_loops: i32, completed: u32) -> bool {
    max_loops >= 0 && completed >= max_loops as u32
}

fn set_key_running(key_running: &RwLock<Vec<bool>>, index: usize, running: bool) {
    let mut states = key_running.write();
    if states.len() != KEY_SLOT_COUNT {
        states.resize(KEY_SLOT_COUNT, false);
    }
    if let Some(state) = states.get_mut(index) {
        *state = running;
    }
}

fn set_stopped(
    is_running: &AtomicBool,
    key_running: &RwLock<Vec<bool>>,
    status: &RwLock<String>,
    message: &str,
) {
    is_running.store(false, Ordering::Release);
    key_running.write().fill(false);
    *status.write() = message.to_owned();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{channel, Sender};

    #[derive(Default)]
    struct FakeTarget {
        events: Mutex<Vec<(u16, bool)>>,
        notify_down: Option<Sender<()>>,
        stop_on_check: Option<Sender<AppCommand>>,
        exit_on_down: Option<Sender<AppCommand>>,
        fail_up: bool,
        invalidate_after_up: bool,
        invalid: AtomicBool,
    }

    impl PressTarget for FakeTarget {
        fn still_current(&self) -> bool {
            if let Some(commands) = self.stop_on_check.as_ref() {
                commands.send(AppCommand::Stop).unwrap();
            }
            !self.invalid.load(Ordering::Relaxed)
        }

        fn down(&self, vk: u16) -> Result<()> {
            self.events.lock().push((vk, true));
            if let Some(notify) = &self.notify_down {
                notify.send(()).unwrap();
            }
            if let Some(commands) = &self.exit_on_down {
                commands.send(AppCommand::Exit).unwrap();
            }
            Ok(())
        }

        fn up(&self, vk: u16) -> Result<()> {
            self.events.lock().push((vk, false));
            if self.invalidate_after_up {
                self.invalid.store(true, Ordering::Relaxed);
            }
            if self.fail_up {
                anyhow::bail!("simulated KeyUp failure");
            }
            Ok(())
        }
    }

    fn test_keys(vks: &[u16], base_delay: u32) -> Vec<RunKey> {
        vks.iter()
            .enumerate()
            .map(|(index, &vk_code)| RunKey {
                index,
                config: KeyConfig {
                    vk_code,
                    base_delay,
                    random_range: 0,
                    ..KeyConfig::default()
                },
            })
            .collect()
    }

    #[test]
    fn independent_slots_sharing_a_key_finish_without_overlapping_presses() {
        let (_commands, rx) = channel();
        let running = RwLock::new(vec![false; KEY_SLOT_COUNT]);
        let target = FakeTarget::default();
        let config = Config {
            independent_loop: true,
            max_loops: 1,
            ..Config::default()
        };
        let keys = test_keys(&[65, 65, 66], 30);
        let outcome = run_schedule(&rx, &config, &keys, &running, &target, || {
            Duration::from_millis(12)
        });
        assert_eq!(outcome.control, Control::Continue);
        assert!(outcome.failure.is_none());
        let events = target.events.lock();
        assert_eq!(
            events
                .iter()
                .filter(|&&(vk, _)| vk == 65)
                .copied()
                .collect::<Vec<_>>(),
            vec![(65, true), (65, false), (65, true), (65, false)]
        );
        assert_eq!(events.len(), 6);
        assert!(running.read().iter().all(|&running| !running));
    }

    #[test]
    fn exit_during_sequential_hold_survives_a_release_failure() {
        let (commands, rx) = channel();
        let target = FakeTarget {
            exit_on_down: Some(commands),
            fail_up: true,
            ..FakeTarget::default()
        };
        let config = Config {
            independent_loop: false,
            ..Config::default()
        };
        let outcome = run_schedule(
            &rx,
            &config,
            &test_keys(&[65, 66], 5000),
            &RwLock::new(vec![false; KEY_SLOT_COUNT]),
            &target,
            || Duration::from_secs(30),
        );
        assert_eq!(outcome.control, Control::Exit);
        assert!(matches!(
            outcome.failure,
            Some(RunFailure::Key { index: 0, .. })
        ));
        assert_eq!(*target.events.lock(), vec![(65, true), (65, false)]);
    }

    #[test]
    fn stop_wakes_long_holds_and_releases_each_pressed_key() {
        let (commands, rx) = channel();
        let (notify, downs) = channel();
        let (finished, outcome) = channel();
        let worker = thread::spawn(move || {
            let target = FakeTarget {
                notify_down: Some(notify),
                ..FakeTarget::default()
            };
            let result = run_schedule(
                &rx,
                &Config::default(),
                &test_keys(&[65, 66], 60_000),
                &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                &target,
                || Duration::from_secs(30),
            );
            finished.send((result, target.events.into_inner())).unwrap();
        });
        downs.recv_timeout(Duration::from_secs(3)).unwrap();
        downs.recv_timeout(Duration::from_secs(3)).unwrap();
        commands.send(AppCommand::Stop).unwrap();
        let (result, events) = outcome.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(result.control, Control::Stop);
        assert!(result.failure.is_none());
        assert_eq!(
            events,
            vec![(65, true), (66, true), (65, false), (66, false)]
        );
        worker.join().unwrap();
    }

    #[test]
    fn binding_loss_stops_well_before_the_next_scheduled_press() {
        let _guard = humanizer::TEST_LOCK.lock();
        let (_commands, rx) = channel();
        let (finished, outcome) = channel();
        let worker = thread::spawn(move || {
            let target = FakeTarget {
                invalidate_after_up: true,
                ..FakeTarget::default()
            };
            let config = Config {
                independent_loop: true,
                max_loops: -1,
                global_random_delay: 0,
                ..Config::default()
            };
            let result = run_schedule(
                &rx,
                &config,
                &test_keys(&[65], 60_000),
                &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                &target,
                || Duration::ZERO,
            );
            finished.send((result, target.events.into_inner())).unwrap();
        });
        let (result, events) = outcome.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(result.control, Control::Stop);
        assert!(matches!(result.failure, Some(RunFailure::BindingInvalid)));
        assert_eq!(events, vec![(65, true), (65, false)]);
        worker.join().unwrap();
    }

    #[test]
    fn twenty_waiting_slots_share_one_binding_check_and_stay_interruptible() {
        let _guard = humanizer::TEST_LOCK.lock();
        let (commands, rx) = channel();
        let (finished, outcomes) = channel();
        let worker = thread::spawn(move || {
            let target = FakeTarget {
                stop_on_check: Some(commands),
                ..FakeTarget::default()
            };
            let config = Config {
                independent_loop: true,
                max_loops: -1,
                global_random_delay: 0,
                ..Config::default()
            };
            let vks: Vec<_> = (65..65 + KEY_SLOT_COUNT as u16).collect();
            let result = run_schedule(
                &rx,
                &config,
                &test_keys(&vks, 60_000),
                &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                &target,
                || Duration::ZERO,
            );
            finished.send((result, target.events.into_inner())).unwrap();
        });

        let (result, events) = outcomes.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(result.control, Control::Stop);
        assert!(result.failure.is_none());
        assert_eq!(events.len(), KEY_SLOT_COUNT * 2);
        worker.join().unwrap();
    }

    #[test]
    fn sequential_cycles_finish_each_press_before_starting_the_next() {
        let _guard = humanizer::TEST_LOCK.lock();
        let (_commands, rx) = channel();
        let config = Config {
            independent_loop: false,
            max_loops: 2,
            global_random_delay: 0,
            ..Config::default()
        };
        let target = FakeTarget::default();
        let result = run_schedule(
            &rx,
            &config,
            &test_keys(&[66, 65], 20),
            &RwLock::new(vec![false; KEY_SLOT_COUNT]),
            &target,
            || Duration::ZERO,
        );
        assert_eq!(result.control, Control::Continue);
        assert_eq!(
            *target.events.lock(),
            [(66, true), (66, false), (65, true), (65, false)].repeat(2),
        );
    }

    #[test]
    fn dropping_idle_engine_stops_with_other_senders_still_alive() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (sender, receiver) = std::sync::mpsc::channel();
            let engine = AutomationEngine::spawn(
                receiver,
                sender.clone(),
                Arc::new(RwLock::new(Config::default())),
                Arc::new(AtomicBool::new(false)),
                Arc::new(RwLock::new(vec![false; KEY_SLOT_COUNT])),
                Arc::new(window::WindowBinding::default()),
                Arc::new(RwLock::new(String::new())),
                Arc::new(RwLock::new(AppPreferences::default())),
                Arc::new(Mutex::new(())),
            )
            .unwrap();
            drop(engine);
            done_tx.send(()).unwrap();
            drop(sender);
        });
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("engine Drop must wake its idle receiver");
    }

    #[test]
    fn loop_limit_is_inclusive() {
        assert!(!reached_limit(3, 2));
        assert!(reached_limit(3, 3));
        assert!(!reached_limit(-1, u32::MAX));
    }

    #[test]
    fn combines_per_key_and_global_random_ranges() {
        let _guard = humanizer::TEST_LOCK.lock();
        humanizer::reset();
        humanizer::set_timing_variation_level(1);
        let config = Config {
            global_random_delay: 200,
            ..Config::default()
        };
        let key = RunKey {
            index: 0,
            config: KeyConfig {
                base_delay: 1000,
                random_range: 100,
                ..KeyConfig::default()
            },
        };
        for _ in 0..100 {
            let delay = calculate_delay(&config, &key).as_millis();
            assert!((700..=1300).contains(&delay));
        }
    }
}
