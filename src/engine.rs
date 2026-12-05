use crate::combo::Chord;
use crate::config::{AppPreferences, Config, KeyConfig, KEY_SLOT_COUNT, MAX_DELAY_MS};
use crate::output_gate::OutputGate;
use crate::timer::HighResolutionTimer;
use crate::{humanizer, input, window, AppCommand};
use anyhow::{Context, Result};
use parking_lot::{Mutex, RwLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(test)]
mod load_probe;
mod sustained;
use sustained::SustainedKeys;

const BINDING_CHECK_INTERVAL: Duration = Duration::from_millis(500);
const MANUAL_RETRY_INTERVAL: Duration = Duration::from_millis(20);
const COMBO_SWITCH_CHECK_INTERVAL: Duration = Duration::from_millis(20);
const PRECISE_WAIT_WINDOW: Duration = Duration::from_millis(20);

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(period_ms: u32) -> u32;
    fn timeEndPeriod(period_ms: u32) -> u32;
}

pub(crate) struct ActiveTimerResolution(bool);

impl ActiveTimerResolution {
    pub(crate) fn acquire() -> Self {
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
        output: Arc<OutputGate>,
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
                        output,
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
    receiver: input::AutomaticReceiver,
    binding: Arc<window::WindowBinding>,
    snapshot: window::BindingSnapshot,
    output: Arc<OutputGate>,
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
    output: Arc<OutputGate>,
) {
    while let Ok(command) = commands.recv() {
        let should_start = match command {
            AppCommand::Start => true,
            AppCommand::ToggleRunning => !is_running.load(Ordering::Acquire),
            AppCommand::Exit => return,
            AppCommand::BindingChanged => continue,
            AppCommand::Stop => false,
        };
        if !should_start {
            set_stopped(&is_running, &key_running, &status, "已停止");
            continue;
        }
        let source = if command == AppCommand::ToggleRunning {
            "left_alt"
        } else {
            "button"
        };

        let (snapshot, profile_name) = {
            let _gate = profile_edit_gate.lock();
            (
                config.read().clone(),
                preferences.read().selected_config.clone(),
            )
        };
        if let Some(error) = snapshot.validation_error() {
            crate::alt_diagnostics::engine(source, "invalid_slots");
            set_stopped(&is_running, &key_running, &status, &error);
            continue;
        }
        if snapshot.max_loops == 0 {
            crate::alt_diagnostics::engine(source, "zero_loops");
            set_stopped(
                &is_running,
                &key_running,
                &status,
                "循环次数为 0，没有执行任务",
            );
            continue;
        }

        let Some(binding_snapshot) = bound_window.snapshot() else {
            crate::alt_diagnostics::engine(source, "no_binding");
            set_stopped(
                &is_running,
                &key_running,
                &status,
                "未绑定目标窗口，请先选择窗口",
            );
            continue;
        };
        if !bound_window.is_current(&binding_snapshot) {
            crate::alt_diagnostics::engine(source, "invalid_binding");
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
            receiver: input::AutomaticReceiver::for_run(binding_snapshot.target()),
            binding: bound_window.clone(),
            snapshot: binding_snapshot,
            output: output.clone(),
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
        crate::alt_diagnostics::engine(source, "started");
        *status.write() = format!("运行中，共 {} 个自动按键", keys.len());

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
    fn up(&self, vk: u16) -> Result<()>;
    fn auto_down(&self, vk: u16) -> Result<bool>;
    fn sustained_down(&self, vk: u16, minimum: u32) -> Result<bool> {
        match self.combo_gate() {
            Some(gate) => gate.sustained_down_if(vk, |held| {
                if held {
                    self.sustained_renewal(vk, minimum)
                } else {
                    self.combo_down(vk, minimum)
                }
            }),
            None => self.combo_down(vk, minimum),
        }
    }
    fn sustained_renewal(&self, vk: u16, minimum: u32) -> Result<bool> {
        if minimum == 0 {
            Ok(true)
        } else {
            self.combo_down(vk, minimum)
        }
    }
    fn sustained_up(&self, vk: u16) -> Result<()> {
        match self.combo_gate() {
            Some(gate) => {
                let result = gate.sustained_up(vk, || self.combo_up(vk));
                if gate.has_manual_input(&[vk]) {
                    crate::resident::wake();
                }
                result
            }
            None => self.up(vk),
        }
    }
    fn combo_gate(&self) -> Option<Arc<OutputGate>>;
    fn combo_down(&self, vk: u16, interval_ms: u32) -> Result<bool>;
    fn combo_up(&self, vk: u16) -> Result<()>;
    fn repeat_master_state(&self) -> (bool, u64);
    fn repeat_down(&self, vk: u16) -> Result<()>;
}

impl PressTarget for RunBinding {
    fn still_current(&self) -> bool {
        self.binding.is_current(&self.snapshot)
    }

    fn auto_down(&self, vk: u16) -> Result<bool> {
        self.output
            .auto_down(vk, || self.combo_down(vk, 0).map(|_| ()))
    }

    fn sustained_down(&self, vk: u16, minimum: u32) -> Result<bool> {
        self.output.sustained_down_if(vk, |held| {
            self.binding.with_current_target(&self.snapshot, |target| {
                self.snapshot.try_key_down(vk, minimum, || {
                    if held {
                        Ok(())
                    } else {
                        self.receiver.down(target, vk, true)
                    }
                })
            })
        })
    }
    fn sustained_renewal(&self, vk: u16, minimum: u32) -> Result<bool> {
        self.binding.with_current_target(&self.snapshot, |_| {
            self.snapshot.try_key_down(vk, minimum, || Ok(()))
        })
    }

    fn up(&self, vk: u16) -> Result<()> {
        // Release on the exact old target even if the selection changed. The input
        // layer still validates its identity, so it will not hit a reused HWND.
        let result = self.output.auto_up(vk, || self.combo_up(vk));
        if self.output.has_manual_input(&[vk]) {
            crate::resident::wake();
        }
        result
    }

    fn combo_gate(&self) -> Option<Arc<OutputGate>> {
        Some(self.output.clone())
    }

    fn combo_down(&self, vk: u16, interval_ms: u32) -> Result<bool> {
        self.binding.with_current_target(&self.snapshot, |target| {
            self.snapshot
                .try_key_down(vk, interval_ms, || self.receiver.down(target, vk, false))
        })
    }

    fn combo_up(&self, vk: u16) -> Result<()> {
        self.receiver.up(self.snapshot.target(), vk)
    }

    fn repeat_master_state(&self) -> (bool, u64) {
        crate::resident::master_state()
    }

    fn repeat_down(&self, vk: u16) -> Result<()> {
        self.binding.with_current_target(&self.snapshot, |target| {
            // Repeats extend the existing hold without starting its cooldown again.
            self.receiver.repeat(target, vk)
        })
    }
}

struct ActiveChord {
    chord: Chord,
    epoch: u64,
    last_down: Option<Instant>,
    separate_main: bool,
}

enum ChordProgress {
    Pending,
    Complete(Option<Instant>),
    StartSustainedMain,
}

struct HeldKeys<'a, T: PressTarget> {
    target: &'a T,
    slots: [Option<usize>; 255],
    chords: Vec<Option<ActiveChord>>,
}

impl<'a, T: PressTarget> HeldKeys<'a, T> {
    fn new(target: &'a T, rows: usize) -> Self {
        Self {
            target,
            slots: [None; 255],
            chords: (0..rows).map(|_| None).collect(),
        }
    }

    fn down(&mut self, index: usize, vk: u16) -> Result<bool> {
        let pressed = self.target.auto_down(vk)?;
        if pressed {
            self.slots[usize::from(vk)] = Some(index);
        }
        Ok(pressed)
    }

    fn up(&mut self, index: usize, vk: u16) -> Result<()> {
        if let Some(mut active) = self.chords[index].take() {
            let released = active.chord.release(|vk| self.target.combo_up(vk));
            if active.chord.overlaps_manual_input() {
                crate::resident::wake();
            }
            return released;
        }
        if self.slots[usize::from(vk)] == Some(index) {
            self.target.up(vk)?;
            self.slots[usize::from(vk)] = None;
        }
        Ok(())
    }

    fn start_chord(
        &mut self,
        index: usize,
        key: &KeyConfig,
        epoch: u64,
        separate_main: bool,
    ) -> bool {
        let Some(gate) = self.target.combo_gate() else {
            return false;
        };
        let main = (!separate_main).then_some(key.vk_code);
        let Some(chord) = Chord::try_start_automatic(gate, key.active_combo_prefix(), main, |vk| {
            separate_main || key.combo_min_interval_ms.contains_key(&vk)
        }) else {
            return false;
        };
        self.chords[index] = Some(ActiveChord {
            chord,
            epoch,
            last_down: None,
            separate_main,
        });
        true
    }

    fn advance_chord(&mut self, index: usize, key: &KeyConfig) -> Result<ChordProgress> {
        let active = self.chords[index]
            .as_mut()
            .expect("starting phase has a reserved chord");
        if active.chord.complete() && active.separate_main {
            return Ok(ChordProgress::StartSustainedMain);
        }
        if active.chord.next_is_borrowed() {
            active.last_down = Some(Instant::now());
        }
        let complete = active.chord.advance_if(|vk| {
            let interval = key.combo_min_interval_ms.get(&vk).copied().unwrap_or(0);
            let sent = self.target.combo_down(vk, interval)?;
            if sent {
                active.last_down = Some(Instant::now());
            }
            Ok(sent)
        })?;
        Ok(if complete && !active.separate_main {
            ChordProgress::Complete(active.last_down)
        } else {
            ChordProgress::Pending
        })
    }

    fn release_remaining(&mut self) -> Option<RunFailure> {
        // Try every held key, including an up that failed on the regular path.
        // A failed release must not turn an already-consumed Exit into Stop.
        let mut failure = None;
        for (index, chord) in self.chords.iter_mut().enumerate() {
            if let Some(mut active) = chord.take() {
                if let Err(error) = active.chord.release(|vk| self.target.combo_up(vk)) {
                    failure.get_or_insert(RunFailure::Key { index, error });
                }
                if active.chord.overlaps_manual_input() {
                    crate::resident::wake();
                }
            }
        }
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
    ChordPress {
        interval_start: Instant,
    },
    Held {
        release_due: Instant,
        interval_start: Instant,
    },
    Cooldown(Instant),
    Done,
}

impl Phase {
    fn next_event(self, now: Instant, vk_is_held: bool) -> Option<(Instant, u8)> {
        match self {
            Self::Held { release_due, .. } => Some((release_due, 0)),
            Self::Cooldown(due) => Some((due, 1)),
            Self::ChordPress { .. } => Some((now, 2)),
            Self::Ready(due) if !vk_is_held => Some((due, 3)),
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
    let mut held = HeldKeys::new(target, keys.len());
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
    let mut cycle_pressed = false;
    let mut sustain = SustainedKeys::new(held.target, keys);
    let timer = HighResolutionTimer::new();
    let repeat_interval = Duration::from_millis(
        config
            .rapid_interval_ms
            .max(crate::config::MIN_DELAY_MS)
            .into(),
    );

    loop {
        // Prioritize a pending stop even if multiple key events are already due.
        match queued_control(commands, held.target) {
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

        let (master_enabled, master_epoch) = held.target.repeat_master_state();
        let repeat_due =
            sustain.tick(now, (master_enabled, master_epoch), repeat_interval, &slots)?;
        let mut chord_in_progress = false;
        for (index, slot) in slots.iter_mut().enumerate() {
            let Some(active) = &held.chords[index] else {
                continue;
            };
            if master_enabled
                && master_epoch == active.epoch
                && !active.chord.overlaps_manual_input()
            {
                chord_in_progress = true;
            } else {
                let key = &keys[index];
                held.up(index, key.config.vk_code)
                    .map_err(|error| RunFailure::Key { index, error })?;
                if let Phase::Held { interval_start, .. } = slot.phase {
                    finish_press(config, key, key_running, slot, interval_start);
                } else {
                    slot.phase = Phase::Ready(now);
                }
            }
        }

        // At most 20 slots. A ready slot sharing a held VK becomes eligible as
        // soon as that VK is released, so up/down pairs cannot overlap.
        let next = slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                let vk = usize::from(keys[index].config.vk_code);
                let held_by_tap =
                    held.slots[vk].is_some() && !(master_enabled && sustain.eligible(index));
                slot.phase
                    .next_event(now, held_by_tap)
                    .map(|(deadline, priority)| (deadline, priority, index))
            })
            .min_by_key(|&(deadline, priority, index)| {
                // Catch up on already-due releases before starting additional
                // presses, without releasing any key before its own deadline.
                let ready_priority = if deadline <= now { priority } else { u8::MAX };
                (ready_priority, deadline, index)
            });
        let Some((due, _, index)) = next else {
            if sustain.has_active_hold() {
                match wait_for_control(
                    commands,
                    repeat_due.map_or(COMBO_SWITCH_CHECK_INTERVAL, |due| {
                        due.saturating_duration_since(Instant::now())
                    }),
                    held.target,
                    timer.as_ref(),
                ) {
                    Control::Continue => continue,
                    control => return Ok(control),
                }
            }
            return Ok(Control::Continue);
        };
        if due > now {
            let mut deadline = due.min(next_binding_check);
            if let Some(repeat_due) = repeat_due {
                deadline = deadline.min(repeat_due);
            }
            if chord_in_progress {
                deadline = deadline.min(now + COMBO_SWITCH_CHECK_INTERVAL);
            }
            match wait_for_control(
                commands,
                deadline.saturating_duration_since(Instant::now()),
                held.target,
                timer.as_ref(),
            ) {
                Control::Continue => continue,
                control => return Ok(control),
            }
        }

        let key = &keys[index];
        let vk = key.config.vk_code;
        let slot = &mut slots[index];
        match slot.phase {
            Phase::Ready(scheduled_due) => {
                let sustained = master_enabled && sustain.eligible(index);
                let combo = master_enabled && !key.config.active_combo_prefix().is_empty();
                let interval_start = if independent { scheduled_due } else { now };
                let minimum = if combo {
                    key.config
                        .combo_min_interval_ms
                        .get(&vk)
                        .copied()
                        .unwrap_or(0)
                } else {
                    0
                };
                if combo && held.start_chord(index, &key.config, master_epoch, sustained) {
                    slot.phase = Phase::ChordPress { interval_start };
                } else if !combo
                    && (sustained
                        && sustain
                            .trigger(index, minimum, now, repeat_interval)
                            .map_err(|error| RunFailure::Key { index, error })?
                        || !sustained
                            && held
                                .down(index, vk)
                                .map_err(|error| RunFailure::Key { index, error })?)
                {
                    cycle_pressed |= !independent;
                    if sustained {
                        finish_press(config, key, key_running, slot, interval_start);
                        if !independent
                            && index + 1 == keys.len()
                            && reached_limit(config.max_loops, completed_cycles.saturating_add(1))
                        {
                            slot.phase = Phase::Cooldown(Instant::now());
                        }
                    } else {
                        slot.phase = Phase::Held {
                            release_due: Instant::now() + press_duration(),
                            interval_start,
                        };
                    }
                } else if independent {
                    slot.phase = Phase::Ready(now + MANUAL_RETRY_INTERVAL);
                } else {
                    // A skipped key must not make the next key wait for its
                    // configured press duration or interval.
                    slot.phase = Phase::Cooldown(now);
                }
            }
            Phase::ChordPress { interval_start } => {
                let progress = held
                    .advance_chord(index, &key.config)
                    .map_err(|error| RunFailure::Key { index, error })?;
                let last_down = match progress {
                    // Advance the batch one key at a time so stop and binding
                    // commands can still interrupt it.
                    ChordProgress::Pending => continue,
                    ChordProgress::Complete(last_down) => last_down,
                    ChordProgress::StartSustainedMain => {
                        let minimum = key
                            .config
                            .combo_min_interval_ms
                            .get(&vk)
                            .copied()
                            .unwrap_or(0);
                        let triggered = sustain
                            .trigger(index, minimum, now, repeat_interval)
                            .map_err(|error| RunFailure::Key { index, error })?;
                        if triggered {
                            Some(now)
                        } else {
                            held.chords[index].as_ref().unwrap().last_down
                        }
                    }
                };
                if let Some(at) = last_down {
                    cycle_pressed |= !independent;
                    slot.phase = Phase::Held {
                        release_due: at + press_duration(),
                        interval_start,
                    };
                } else {
                    held.up(index, vk)
                        .map_err(|error| RunFailure::Key { index, error })?;
                    slot.phase = if independent {
                        Phase::Ready(now + MANUAL_RETRY_INTERVAL)
                    } else {
                        Phase::Cooldown(now)
                    };
                }
            }
            Phase::Held { interval_start, .. } => {
                held.up(index, vk)
                    .map_err(|error| RunFailure::Key { index, error })?;
                finish_press(config, key, key_running, slot, interval_start);
                if !independent
                    && index + 1 == keys.len()
                    && reached_limit(config.max_loops, completed_cycles.saturating_add(1))
                {
                    slot.phase = Phase::Cooldown(Instant::now());
                }
            }
            Phase::Cooldown(scheduled_due) => {
                set_key_running(key_running, key.index, false);
                slot.phase = Phase::Done;
                let mut next_ready = if keys.len() == 1 {
                    scheduled_due
                } else {
                    Instant::now()
                };
                let next_index = if index + 1 == keys.len() {
                    if cycle_pressed {
                        completed_cycles = completed_cycles.saturating_add(1);
                        if reached_limit(config.max_loops, completed_cycles) {
                            continue;
                        }
                    } else {
                        // Every key was busy. Wait before rechecking instead
                        // of spinning or consuming an empty iteration.
                        next_ready += MANUAL_RETRY_INTERVAL;
                    }
                    cycle_pressed = false;
                    0
                } else {
                    index + 1
                };
                slots[next_index].phase = Phase::Ready(next_ready);
                set_key_running(key_running, keys[next_index].index, true);
            }
            Phase::Done => {
                unreachable!("inactive slots cannot have a scheduled event")
            }
        }
    }
}

fn finish_press(
    config: &Config,
    key: &RunKey,
    key_running: &RwLock<Vec<bool>>,
    slot: &mut Slot,
    interval_start: Instant,
) {
    slot.completed = slot.completed.saturating_add(1);
    slot.phase = if config.independent_loop && reached_limit(config.max_loops, slot.completed) {
        set_key_running(key_running, key.index, false);
        Phase::Done
    } else {
        let next = next_scheduled_due(interval_start, calculate_delay(config, key));
        if config.independent_loop {
            Phase::Ready(next)
        } else {
            Phase::Cooldown(next)
        }
    };
}

fn queued_control(commands: &Receiver<AppCommand>, target: &impl PressTarget) -> Control {
    loop {
        match commands.try_recv() {
            Ok(AppCommand::Start) => {}
            Ok(AppCommand::BindingChanged) if target.still_current() => {}
            Ok(AppCommand::BindingChanged) => return Control::Stop,
            Ok(AppCommand::Exit) | Err(TryRecvError::Disconnected) => return Control::Exit,
            Ok(AppCommand::ToggleRunning) => return alt_stop(),
            Ok(AppCommand::Stop) => return Control::Stop,
            Err(TryRecvError::Empty) => return Control::Continue,
        }
    }
}

fn wait_for_control(
    commands: &Receiver<AppCommand>,
    duration: Duration,
    target: &impl PressTarget,
    timer: Option<&HighResolutionTimer>,
) -> Control {
    // Channel timeouts may round a 20 ms repeat up to two Windows timer ticks.
    // Keep long waits interruptible; use the timer only for the final short wait.
    let mut duration = duration;
    if let Some(timer) = timer {
        if duration > PRECISE_WAIT_WINDOW {
            duration -= PRECISE_WAIT_WINDOW;
        } else if timer.wait(duration, None) {
            return queued_control(commands, target);
        }
    }
    match commands.recv_timeout(duration) {
        Ok(AppCommand::Start) | Err(RecvTimeoutError::Timeout) => Control::Continue,
        Ok(AppCommand::BindingChanged) if target.still_current() => Control::Continue,
        Ok(AppCommand::BindingChanged) => Control::Stop,
        Ok(AppCommand::Exit) | Err(RecvTimeoutError::Disconnected) => Control::Exit,
        Ok(AppCommand::ToggleRunning) => alt_stop(),
        Ok(AppCommand::Stop) => Control::Stop,
    }
}

fn alt_stop() -> Control {
    crate::alt_diagnostics::engine("left_alt", "stop_requested");
    Control::Stop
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
    use std::collections::HashMap;
    use std::sync::mpsc::{channel, Sender};

    #[derive(Default)]
    struct FakeTarget {
        events: Mutex<Vec<(u16, bool)>>,
        down_times: Mutex<Vec<Instant>>,
        last_down: Mutex<HashMap<u16, Instant>>,
        notify_down: Option<Sender<()>>,
        notify_up: Option<Sender<u16>>,
        stop_on_check: Option<Sender<AppCommand>>,
        exit_on_down: Option<Sender<AppCommand>>,
        command_on_down: Option<(u16, Sender<AppCommand>, AppCommand)>,
        disable_master_on_down: Option<u16>,
        fail_up: bool,
        invalidate_after_up: bool,
        invalid: AtomicBool,
        gate: Option<Arc<OutputGate>>,
        denied: Option<Sender<Instant>>,
        master: Mutex<(bool, u64)>,
    }

    impl PressTarget for FakeTarget {
        fn repeat_down(&self, vk: u16) -> Result<()> {
            self.combo_down(vk, 0).map(|_| ())
        }
        fn still_current(&self) -> bool {
            if let Some(commands) = self.stop_on_check.as_ref() {
                commands.send(AppCommand::Stop).unwrap();
            }
            !self.invalid.load(Ordering::Relaxed)
        }

        fn combo_down(&self, vk: u16, interval_ms: u32) -> Result<bool> {
            let now = Instant::now();
            let mut last_down = self.last_down.lock();
            if last_down.get(&vk).is_some_and(|last| {
                now.saturating_duration_since(*last) < Duration::from_millis(interval_ms.into())
            }) {
                return Ok(false);
            }
            last_down.insert(vk, now);
            self.down_times.lock().push(now);
            self.events.lock().push((vk, true));
            if let Some(notify) = &self.notify_down {
                notify.send(()).unwrap();
            }
            if let Some(commands) = &self.exit_on_down {
                commands.send(AppCommand::Exit).unwrap();
            }
            if let Some((trigger, commands, command)) = &self.command_on_down {
                if *trigger == vk {
                    commands.send(*command).unwrap();
                }
            }
            if self.disable_master_on_down == Some(vk) {
                let mut master = self.master.lock();
                *master = (false, master.1 + 1);
            }
            Ok(true)
        }

        fn auto_down(&self, vk: u16) -> Result<bool> {
            let sent = if let Some(gate) = &self.gate {
                gate.auto_down(vk, || self.combo_down(vk, 0).map(|_| ()))?
            } else {
                self.combo_down(vk, 0)?
            };
            if !sent {
                if let Some(notify) = &self.denied {
                    notify.send(Instant::now()).unwrap();
                }
            }
            Ok(sent)
        }

        fn up(&self, vk: u16) -> Result<()> {
            if let Some(gate) = &self.gate {
                return gate.auto_up(vk, || self.record_up(vk));
            }
            self.record_up(vk)
        }

        fn combo_gate(&self) -> Option<Arc<OutputGate>> {
            self.gate.clone()
        }

        fn combo_up(&self, vk: u16) -> Result<()> {
            self.record_up(vk)
        }

        fn repeat_master_state(&self) -> (bool, u64) {
            *self.master.lock()
        }
    }

    impl FakeTarget {
        fn record_up(&self, vk: u16) -> Result<()> {
            self.events.lock().push((vk, false));
            if let Some(notify) = &self.notify_up {
                let _ = notify.send(vk);
            }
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
    fn repeated_triggers_extend_one_hold_and_stop_releases_it() {
        let target = FakeTarget {
            gate: Some(Arc::new(OutputGate::default())),
            ..Default::default()
        };
        let mut keys = test_keys(&[83], 100);
        keys[0].config.rapid_fire = true;
        let mut holds = SustainedKeys::new(&target, &keys);
        let start = Instant::now();
        let interval = Duration::from_millis(20);
        let mut slots = [Slot {
            phase: Phase::Ready(start),
            completed: 0,
        }];
        assert!(holds.trigger(0, 0, start, interval).unwrap());
        holds
            .tick(start + interval, (true, 0), interval, &slots)
            .unwrap();
        // Exactly 1000 ms is renewed before the expiry is allowed to release.
        slots[0].phase = Phase::Ready(start + Duration::from_secs(1));
        holds
            .tick(start + Duration::from_secs(1), (true, 0), interval, &slots)
            .unwrap();
        assert!(holds
            .trigger(0, 0, start + Duration::from_secs(1), interval)
            .unwrap());
        slots[0].phase = Phase::Done;
        holds
            .tick(
                start + Duration::from_millis(1999),
                (true, 0),
                interval,
                &slots,
            )
            .unwrap();
        assert!(!target.events.lock().iter().any(|&(_, down)| !down));
        holds
            .tick(start + Duration::from_secs(2), (true, 0), interval, &slots)
            .unwrap();
        assert_eq!(
            target
                .events
                .lock()
                .iter()
                .filter(|&&(vk, down)| vk == 83 && !down)
                .count(),
            1
        );
        assert!(holds
            .trigger(0, 0, start + Duration::from_secs(3), interval)
            .unwrap());
        holds
            .tick(
                start + Duration::from_millis(3001),
                (false, 1),
                interval,
                &slots,
            )
            .unwrap();
        assert!(!holds.has_active_hold());
    }

    #[test]
    fn finite_repeat_finishes_after_its_one_second_hold_without_waiting_the_next_cycle() {
        for independent_loop in [true, false] {
            let (_commands, queue) = channel();
            let target = FakeTarget {
                gate: Some(Arc::new(OutputGate::default())),
                master: Mutex::new((true, 0)),
                ..Default::default()
            };
            let mut keys = test_keys(&[83], 50_000);
            keys[0].config.rapid_fire = true;
            let config = Config {
                independent_loop,
                max_loops: 1,
                global_random_delay: 0,
                ..Config::default()
            };
            let start = Instant::now();
            let outcome = run_schedule(
                &queue,
                &config,
                &keys,
                &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                &target,
                || Duration::ZERO,
            );
            assert_eq!(outcome.control, Control::Continue);
            assert!(outcome.failure.is_none());
            assert!(start.elapsed() >= Duration::from_secs(1));
            assert!(start.elapsed() < Duration::from_secs(2));
            let events = target.events.lock();
            assert_eq!(events.iter().filter(|&&(_, down)| !down).count(), 1);
            assert_eq!(events.last(), Some(&(83, false)));
        }
    }

    #[test]
    fn shared_holds_keep_repeating_until_the_last_rows_deadline() {
        let target = FakeTarget {
            gate: Some(Arc::new(OutputGate::default())),
            ..Default::default()
        };
        let mut keys = test_keys(&[83, 83], 100);
        for key in &mut keys {
            key.config.rapid_fire = true;
        }
        let mut holds = SustainedKeys::new(&target, &keys);
        let start = Instant::now();
        let interval = Duration::from_millis(20);
        let slots = [
            Slot {
                phase: Phase::Done,
                completed: 1,
            },
            Slot {
                phase: Phase::Done,
                completed: 1,
            },
        ];
        holds.trigger(0, 0, start, interval).unwrap();
        holds
            .trigger(1, 0, start + Duration::from_millis(500), interval)
            .unwrap();
        holds
            .tick(
                start + Duration::from_millis(1000),
                (true, 0),
                interval,
                &slots,
            )
            .unwrap();
        assert!(holds.has_active_hold());
        holds
            .tick(
                start + Duration::from_millis(1500),
                (true, 0),
                interval,
                &slots,
            )
            .unwrap();
        assert_eq!(*target.events.lock(), [(83, true), (83, true), (83, false)]);
    }

    #[test]
    fn manual_prefix_input_does_not_release_a_held_main() {
        let gate = Arc::new(OutputGate::default());
        let target = FakeTarget {
            gate: Some(gate.clone()),
            ..Default::default()
        };
        let mut keys = test_keys(&[83], 100);
        keys[0].config.rapid_fire = true;
        keys[0].config.combo_prefix = vec![65, 68];
        let mut holds = SustainedKeys::new(&target, &keys);
        let start = Instant::now();
        let interval = Duration::from_millis(20);
        let slots = [Slot {
            phase: Phase::Done,
            completed: 1,
        }];
        holds.trigger(0, 0, start, interval).unwrap();
        gate.manual(65, true);
        holds
            .tick(start + interval, (true, 0), interval, &slots)
            .unwrap();
        assert_eq!(*target.events.lock(), [(83, true), (83, true)]);
        gate.manual(83, true);
        holds
            .tick(start + interval * 2, (true, 0), interval, &slots)
            .unwrap();
        assert_eq!(target.events.lock().last(), Some(&(83, false)));
    }

    #[test]
    fn disabled_combo_sends_only_the_main_and_does_not_reserve_its_saved_keys() {
        let (_commands, rx) = channel();
        let target = FakeTarget {
            gate: Some(Arc::new(OutputGate::default())),
            master: Mutex::new((true, 0)),
            ..Default::default()
        };
        let config = Config {
            max_loops: 1,
            ..Config::default()
        };
        let mut keys = test_keys(&[83, 65], 100);
        keys[0].config.combo_prefix = vec![65, 68, 71];
        keys[0].config.combo_min_interval_ms.insert(83, 10_000);
        keys[0].config.combo_enabled = false;
        let result = run_schedule(
            &rx,
            &config,
            &keys,
            &RwLock::new(vec![false; KEY_SLOT_COUNT]),
            &target,
            || Duration::ZERO,
        );
        assert!(result.failure.is_none());
        assert_eq!(
            *target.events.lock(),
            [(83, true), (83, false), (65, true), (65, false)]
        );
        for row in &mut keys {
            row.config.rapid_fire = true;
        }
        let sustained = SustainedKeys::new(&target, &keys);
        assert!(sustained.eligible(0));
        assert!(sustained.eligible(1));
        keys[0].config.combo_enabled = true;
        let sustained = SustainedKeys::new(&target, &keys);
        assert!(sustained.eligible(0));
        assert!(sustained.eligible(1));
    }

    #[test]
    fn a_tapped_combo_uses_a_prefix_already_down_on_an_ordinary_row() {
        let a = u16::from(b'A');
        let s = u16::from(b'S');
        let target = FakeTarget {
            gate: Some(Arc::new(OutputGate::default())),
            ..Default::default()
        };
        let mut keys = test_keys(&[s], 100);
        keys[0].config.combo_prefix = vec![a];
        assert!(target.auto_down(a).unwrap());
        let mut held = HeldKeys::new(&target, 1);
        assert!(held.start_chord(0, &keys[0].config, 0, false));
        target.up(a).unwrap();
        assert!(matches!(
            held.advance_chord(0, &keys[0].config).unwrap(),
            ChordProgress::Pending
        ));
        assert!(matches!(
            held.advance_chord(0, &keys[0].config).unwrap(),
            ChordProgress::Complete(Some(_))
        ));
        held.up(0, s).unwrap();
        assert_eq!(
            *target.events.lock(),
            [(a, true), (s, true), (s, false), (a, false)]
        );
    }

    #[test]
    fn unrelated_rows_run_while_the_chord_is_held() {
        let (_commands, rx) = channel();
        let target = FakeTarget {
            gate: Some(Arc::new(OutputGate::default())),
            master: Mutex::new((true, 1)),
            ..FakeTarget::default()
        };
        let config = Config {
            independent_loop: true,
            max_loops: 1,
            global_random_delay: 0,
            ..Config::default()
        };
        let mut keys = test_keys(&[83, 88], 50);
        keys[0].config.combo_prefix = vec![65, 68, 71];
        assert!(!keys[0].config.rapid_fire);
        let outcome = run_schedule(
            &rx,
            &config,
            &keys,
            &RwLock::new(vec![false; KEY_SLOT_COUNT]),
            &target,
            || Duration::from_millis(15),
        );
        assert_eq!(outcome.control, Control::Continue);
        assert!(outcome.failure.is_none());
        assert_eq!(
            *target.events.lock(),
            [
                (65, true),
                (68, true),
                (71, true),
                (83, true),
                (88, true),
                (83, false),
                (71, false),
                (68, false),
                (65, false),
                (88, false),
            ]
        );
    }

    #[test]
    fn automatic_combo_uses_one_row_delay_per_cycle() {
        let _guard = humanizer::TEST_LOCK.lock();
        humanizer::reset();
        humanizer::set_timing_variation_level(0);
        let delay_ms = 45;
        let mut keys = test_keys(&[83], delay_ms);
        keys[0].config.combo_prefix = vec![65, 68, 71];

        for independent_loop in [true, false] {
            let (_commands, rx) = channel();
            let target = FakeTarget {
                gate: Some(Arc::new(OutputGate::default())),
                master: Mutex::new((true, 0)),
                ..FakeTarget::default()
            };
            let config = Config {
                independent_loop,
                max_loops: 2,
                global_random_delay: 0,
                ..Config::default()
            };
            let outcome = run_schedule(
                &rx,
                &config,
                &keys,
                &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                &target,
                || Duration::from_millis(10),
            );
            assert_eq!(outcome.control, Control::Continue);
            assert!(outcome.failure.is_none());
            let events = target.events.lock();
            let pressed: Vec<_> = events
                .iter()
                .filter_map(|&(vk, down)| down.then_some(vk))
                .collect();
            assert_eq!(pressed, [65, 68, 71, 83, 65, 68, 71, 83]);
            let times = target.down_times.lock();
            let delay = Duration::from_millis(delay_ms.into());
            for (vk, pair) in pressed[..4].iter().zip(times[..4].iter().zip(&times[4..])) {
                let actual = *pair.1 - *pair.0;
                assert!(
                    actual >= delay * 3 / 4 && actual < delay * 2,
                    "independent_loop={independent_loop}, {vk} repeated after {actual:?}"
                );
            }
        }
    }

    #[test]
    fn automatic_combo_skips_only_the_recently_pressed_member() {
        const G: u16 = 71;
        const S: u16 = 83;
        const INTERVAL_MS: u32 = 20_000;
        let (_commands, rx) = channel();
        let target = FakeTarget {
            gate: Some(Arc::new(OutputGate::default())),
            master: Mutex::new((true, 0)),
            ..FakeTarget::default()
        };
        let mut keys = test_keys(&[S], 20);
        keys[0].config.combo_prefix = vec![65, 68, G];
        keys[0].config.combo_min_interval_ms.insert(G, INTERVAL_MS);
        let config = Config {
            max_loops: 1,
            global_random_delay: 0,
            ..Config::default()
        };
        let run_once = || {
            target.events.lock().clear();
            let outcome = run_schedule(
                &rx,
                &config,
                &keys,
                &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                &target,
                || Duration::ZERO,
            );
            assert_eq!(outcome.control, Control::Continue);
            assert!(outcome.failure.is_none());
            std::mem::take(&mut *target.events.lock())
        };

        assert!(target.auto_down(G).unwrap());
        target.up(G).unwrap();
        assert_eq!(
            run_once(),
            [
                (65, true),
                (68, true),
                (S, true),
                (S, false),
                (68, false),
                (65, false)
            ]
        );

        target.last_down.lock().insert(
            G,
            Instant::now() - Duration::from_millis(INTERVAL_MS.into()),
        );
        assert_eq!(
            run_once(),
            [
                (65, true),
                (68, true),
                (G, true),
                (S, true),
                (S, false),
                (G, false),
                (68, false),
                (65, false),
            ]
        );
        assert_eq!(
            run_once(),
            [
                (65, true),
                (68, true),
                (S, true),
                (S, false),
                (68, false),
                (65, false)
            ]
        );
    }

    #[test]
    fn minimum_limited_prefix_does_not_spend_a_row_delay_or_hold_up_other_rows() {
        const G: u16 = b'G' as u16;
        const S: u16 = b'S' as u16;
        const ROW_DELAY_MS: u32 = 300;

        let _guard = humanizer::TEST_LOCK.lock();
        humanizer::set_timing_variation_level(0);
        let config = Config {
            independent_loop: true,
            max_loops: 4,
            global_random_delay: 0,
            ..Config::default()
        };
        let (_commands, rx) = channel();
        let row_delay = Duration::from_millis(ROW_DELAY_MS.into());
        let mut keys = test_keys(&[S, G], ROW_DELAY_MS);
        keys[0].config.combo_prefix = vec![G];
        keys[0].config.combo_min_interval_ms.insert(G, 10_000);

        for separate_g in [false, true] {
            humanizer::reset();
            let target = FakeTarget {
                gate: Some(Arc::new(OutputGate::default())),
                master: Mutex::new((true, 0)),
                ..FakeTarget::default()
            };
            let rows = if separate_g { &keys[..] } else { &keys[..1] };
            let outcome = run_schedule(
                &rx,
                &config,
                rows,
                &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                &target,
                || Duration::from_millis(15),
            );
            assert_eq!(outcome.control, Control::Continue);
            assert!(outcome.failure.is_none());

            let events = target.events.lock();
            let down_times = target.down_times.lock();
            let presses: Vec<_> = events
                .iter()
                .filter_map(|&(vk, down)| down.then_some(vk))
                .zip(down_times.iter().copied())
                .collect();
            let (s, g): (Vec<_>, Vec<_>) = presses.into_iter().partition(|&(vk, _)| vk == S);
            assert_eq!(s.len(), 4);
            assert_eq!(g.len(), if separate_g { 5 } else { 1 });
            assert!(s[0].1 - g[0].1 < row_delay / 2);
            for sequence in [&s[..], &g[1..]] {
                for pair in sequence.windows(2) {
                    let gap = pair[1].1 - pair[0].1;
                    println!("separate_g={separate_g} vk={} gap={gap:?}", pair[0].0);
                    assert!(gap >= row_delay * 3 / 4 && gap < row_delay * 3 / 2);
                }
            }
        }
    }

    #[test]
    fn held_minimum_limited_prefix_cannot_block_the_main_key() {
        const G: u16 = b'G' as u16;
        const S: u16 = b'S' as u16;
        let gate = Arc::new(OutputGate::default());
        assert!(gate.auto_down(G, || Ok(())).unwrap());
        let target = FakeTarget {
            gate: Some(gate),
            master: Mutex::new((true, 0)),
            ..FakeTarget::default()
        };
        let mut keys = test_keys(&[S], 20);
        keys[0].config.combo_prefix = vec![G];
        keys[0].config.combo_min_interval_ms.insert(G, 10_000);
        let mut held = HeldKeys::new(&target, keys.len());
        assert!(held.start_chord(0, &keys[0].config, 0, false));
        assert!(matches!(
            held.advance_chord(0, &keys[0].config).unwrap(),
            ChordProgress::Pending
        ));
        assert!(matches!(
            held.advance_chord(0, &keys[0].config).unwrap(),
            ChordProgress::Complete(Some(_))
        ));
        held.up(0, S).unwrap();
        assert_eq!(*target.events.lock(), [(S, true), (S, false)]);
    }

    #[test]
    fn stop_during_auto_chord_releases_pressed_members_in_reverse() {
        let (commands, rx) = channel();
        let target = FakeTarget {
            command_on_down: Some((68, commands, AppCommand::Stop)),
            gate: Some(Arc::new(OutputGate::default())),
            master: Mutex::new((true, 1)),
            ..FakeTarget::default()
        };
        let config = Config {
            independent_loop: false,
            global_random_delay: 0,
            ..Config::default()
        };
        let mut keys = test_keys(&[83], 20);
        keys[0].config.combo_prefix = vec![65, 68, 71];
        let outcome = run_schedule(
            &rx,
            &config,
            &keys,
            &RwLock::new(vec![false; KEY_SLOT_COUNT]),
            &target,
            || Duration::from_secs(30),
        );
        assert_eq!(outcome.control, Control::Stop);
        assert!(outcome.failure.is_none());
        assert_eq!(
            *target.events.lock(),
            [(65, true), (68, true), (68, false), (65, false)]
        );
        assert!(target
            .gate
            .as_ref()
            .unwrap()
            .auto_down(71, || Ok(()))
            .unwrap());
    }

    #[test]
    fn manual_combo_takes_over_a_conflicting_held_automatic_combo() {
        let (commands, rx) = channel();
        let (downs, down_events) = channel();
        let (ups, up_events) = channel();
        let gate = Arc::new(OutputGate::default());
        let target = Arc::new(FakeTarget {
            gate: Some(gate.clone()),
            master: Mutex::new((true, 0)),
            notify_down: Some(downs),
            notify_up: Some(ups),
            ..FakeTarget::default()
        });
        let worker_target = target.clone();
        let worker = thread::spawn(move || {
            let config = Config {
                global_random_delay: 0,
                ..Config::default()
            };
            let mut keys = test_keys(&[83], 60_000);
            keys[0].config.combo_prefix = vec![65, 68, 71];
            run_schedule(
                &rx,
                &config,
                &keys,
                &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                worker_target.as_ref(),
                || Duration::from_secs(30),
            )
        });

        for _ in 0..4 {
            down_events.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        // The trigger differs from the automatic row but shares G.
        gate.manual_combo_intent(&[71], 88, true);
        assert_eq!(up_events.recv_timeout(Duration::from_secs(2)).unwrap(), 83);
        commands.send(AppCommand::Stop).unwrap();
        let outcome = worker.join().unwrap();
        assert_eq!(outcome.control, Control::Stop);
        assert!(outcome.failure.is_none());
        assert_eq!(
            *target.events.lock(),
            [
                (65, true),
                (68, true),
                (71, true),
                (83, true),
                (83, false),
                (71, false),
                (68, false),
                (65, false),
            ]
        );
        assert!(Chord::try_start_manual(gate.clone(), &[71], 88, |_| false).is_some());
        assert!(Chord::try_start(gate.clone(), &[65, 68, 71], 83).is_none());
        gate.manual_combo_intent(&[71], 88, false);
        assert!(Chord::try_start(gate, &[65, 68, 71], 83).is_some());
    }

    #[test]
    fn switching_off_master_releases_partial_chord_and_continues_auto_with_main_key() {
        let (_commands, rx) = channel();
        let target = FakeTarget {
            disable_master_on_down: Some(65),
            gate: Some(Arc::new(OutputGate::default())),
            master: Mutex::new((true, 1)),
            ..FakeTarget::default()
        };
        let config = Config {
            independent_loop: true,
            max_loops: 1,
            ..Config::default()
        };
        let mut keys = test_keys(&[83], 2_000);
        keys[0].config.combo_prefix = vec![65, 68, 71];
        let outcome = run_schedule(
            &rx,
            &config,
            &keys,
            &RwLock::new(vec![false; KEY_SLOT_COUNT]),
            &target,
            || Duration::ZERO,
        );
        assert_eq!(outcome.control, Control::Continue);
        assert!(outcome.failure.is_none());
        assert_eq!(
            *target.events.lock(),
            [(65, true), (65, false), (83, true), (83, false)]
        );
    }

    #[test]
    fn switching_off_master_during_main_hold_counts_the_completed_combo_once() {
        let (_commands, rx) = channel();
        let target = FakeTarget {
            disable_master_on_down: Some(83),
            gate: Some(Arc::new(OutputGate::default())),
            master: Mutex::new((true, 1)),
            ..FakeTarget::default()
        };
        let config = Config {
            independent_loop: true,
            max_loops: 1,
            global_random_delay: 0,
            ..Config::default()
        };
        let mut keys = test_keys(&[83], 20);
        keys[0].config.combo_prefix = vec![65];
        let outcome = run_schedule(
            &rx,
            &config,
            &keys,
            &RwLock::new(vec![false; KEY_SLOT_COUNT]),
            &target,
            || Duration::ZERO,
        );
        assert_eq!(outcome.control, Control::Continue);
        assert!(outcome.failure.is_none());
        assert_eq!(
            *target.events.lock(),
            [(65, true), (83, true), (83, false), (65, false)]
        );
    }

    #[test]
    fn late_binding_notification_only_stops_a_run_using_the_old_binding() {
        let (tx, rx) = channel();
        let target = FakeTarget::default();
        for changed in [false, true] {
            target.invalid.store(changed, Ordering::Relaxed);
            let expected = if changed {
                Control::Stop
            } else {
                Control::Continue
            };
            tx.send(AppCommand::BindingChanged).unwrap();
            assert_eq!(queued_control(&rx, &target), expected);
            tx.send(AppCommand::BindingChanged).unwrap();
            assert_eq!(
                wait_for_control(&rx, Duration::ZERO, &target, None),
                expected
            );
        }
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
    fn sequential_run_skips_a_manual_key_without_delaying_other_keys() {
        let _guard = humanizer::TEST_LOCK.lock();
        let (commands, rx) = channel();
        let (finished, result) = channel();
        let worker = thread::spawn(move || {
            let gate = Arc::new(OutputGate::default());
            gate.manual(65, true);
            let target = FakeTarget {
                gate: Some(gate),
                ..Default::default()
            };
            let mut keys = test_keys(&[65, 66, 67], 20);
            keys[0].config.base_delay = 60_000;
            keys[0].config.rapid_fire = true;
            let config = Config {
                independent_loop: false,
                max_loops: 2,
                global_random_delay: 0,
                ..Config::default()
            };
            let outcome = run_schedule(
                &rx,
                &config,
                &keys,
                &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                &target,
                || Duration::ZERO,
            );
            finished
                .send((outcome, target.events.into_inner()))
                .unwrap();
        });
        let received = result.recv_timeout(Duration::from_secs(3));
        if received.is_err() {
            let _ = commands.send(AppCommand::Exit);
        }
        worker.join().unwrap();
        let (outcome, events) = received.expect("suppressed A must not delay B and C");
        assert_eq!(outcome.control, Control::Continue);
        assert!(outcome.failure.is_none());
        assert_eq!(
            events,
            [(66, true), (66, false), (67, true), (67, false)].repeat(2)
        );
    }

    #[test]
    fn occupied_automatic_keys_wait_without_consuming_a_finite_iteration() {
        let _guard = humanizer::TEST_LOCK.lock();
        for independent in [false, true] {
            let (commands, rx) = channel();
            let (denied, observations) = channel();
            let (finished, result) = channel();
            let gate = Arc::new(OutputGate::default());
            gate.manual(65, true);
            gate.manual(66, true);
            let worker_gate = gate.clone();
            let worker = thread::spawn(move || {
                let target = FakeTarget {
                    gate: Some(worker_gate),
                    denied: Some(denied),
                    ..Default::default()
                };
                let config = Config {
                    independent_loop: independent,
                    max_loops: 1,
                    global_random_delay: 0,
                    ..Config::default()
                };
                let outcome = run_schedule(
                    &rx,
                    &config,
                    &test_keys(&[65, 66], 20),
                    &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                    &target,
                    || Duration::ZERO,
                );
                finished
                    .send((outcome, target.events.into_inner()))
                    .unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            let attempts: Vec<_> = (0..6)
                .map(|_| {
                    observations.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                })
                .collect();
            let first_two_cycles = match attempts.as_slice() {
                [Ok(first), Ok(_), Ok(_), Ok(_), Ok(third), Ok(_)] => {
                    third.saturating_duration_since(*first)
                        >= MANUAL_RETRY_INTERVAL * 2 - Duration::from_millis(4)
                }
                _ => false,
            };
            gate.manual(65, false);
            if independent {
                gate.manual(66, false);
            }
            let received = result.recv_timeout(Duration::from_secs(3));
            if received.is_err() {
                let _ = commands.send(AppCommand::Exit);
            }
            worker.join().unwrap();
            assert!(
                first_two_cycles,
                "blocked schedules must wait and retry without running out of iterations"
            );
            let (outcome, events) = received.expect("unblocked keys should eventually send");
            assert_eq!(outcome.control, Control::Continue);
            assert!(outcome.failure.is_none());
            let expected = if independent {
                vec![(65, true), (65, false), (66, true), (66, false)]
            } else {
                vec![(65, true), (65, false)]
            };
            let mut actual = events;
            actual.sort_by_key(|event| event.0);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn resident_repeat_survives_automatic_start_stop_alt_and_finite_completion() {
        let _guard = humanizer::TEST_LOCK.lock();
        crate::resident::test_repeat_before_and_after(|gate| {
            let target = FakeTarget {
                gate: Some(gate),
                ..Default::default()
            };
            for end_command in [
                Some(AppCommand::Stop),
                Some(AppCommand::ToggleRunning),
                None,
            ] {
                let (commands, rx) = channel();
                // run_schedule is the automatic task started by the main worker.
                let config = Config {
                    independent_loop: false,
                    max_loops: if end_command.is_some() { -1 } else { 1 },
                    global_random_delay: 0,
                    ..Config::default()
                };
                let finish_after_down = || {
                    if let Some(command) = end_command {
                        commands.send(command).unwrap();
                    }
                    Duration::ZERO
                };
                let outcome = run_schedule(
                    &rx,
                    &config,
                    &test_keys(&[65, 66], 25),
                    &RwLock::new(vec![false; KEY_SLOT_COUNT]),
                    &target,
                    finish_after_down,
                );
                assert_eq!(
                    outcome.control,
                    if end_command.is_some() {
                        Control::Stop
                    } else {
                        Control::Continue
                    }
                );
                assert!(outcome.failure.is_none());
            }
            assert_eq!(*target.events.lock(), [(66, true), (66, false)].repeat(3));
        });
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
                Arc::new(OutputGate::default()),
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
