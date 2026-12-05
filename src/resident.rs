//! The current profile's manual repeat service. It is not an automation run.
use crate::timer::HighResolutionTimer;
use crate::{
    config::{Config, MAX_DELAY_MS, MIN_DELAY_MS},
    input,
    output_gate::OutputGate,
    rapid_fire, window,
};
use parking_lot::RwLock;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, OnceLock,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

static THREAD: OnceLock<thread::Thread> = OnceLock::new();
static INPUT_WAKE: OnceLock<Option<OwnedHandle>> = OnceLock::new();
static REVISION: AtomicU64 = AtomicU64::new(1);
static PROFILE: AtomicU64 = AtomicU64::new(1);
// Even generations are enabled. An off/on cycle must invalidate an old chord.
static MASTER: AtomicU64 = AtomicU64::new(0);
pub fn master_state() -> (bool, u64) {
    let epoch = MASTER.load(Ordering::Acquire);
    (epoch & 1 == 0, epoch)
}
pub fn master_enabled() -> bool {
    master_state().0
}
pub fn toggle_master() {
    MASTER.fetch_add(1, Ordering::AcqRel);
    settings_changed();
}
static ACTIVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn wake() {
    if let Some(Some(event)) = INPUT_WAKE.get() {
        let _ = unsafe { SetEvent(HANDLE(event.as_raw_handle())) };
    }
    if let Some(thread) = THREAD.get() {
        thread.unpark();
    }
}

// An interruptible high-resolution wait keeps the 20 ms cadence even when
// Windows coalesces ordinary timeouts for a hidden or occluded process.
fn wait_for_input_or_deadline(timer: Option<&HighResolutionTimer>, timeout: Duration) {
    if timeout.is_zero() {
        return;
    }
    if let (Some(timer), Some(Some(event))) = (timer, INPUT_WAKE.get()) {
        if timer.wait(timeout, Some(event)) {
            return;
        }
    }
    thread::park_timeout(timeout);
}
pub fn settings_changed() {
    REVISION.fetch_add(1, Ordering::AcqRel);
    wake();
}
pub fn settings_revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}
pub fn profile_changed() {
    PROFILE.fetch_add(1, Ordering::AcqRel);
    settings_changed();
}
pub fn active(index: usize) -> bool {
    index < 32 && ACTIVE.load(Ordering::Acquire) & (1 << index) != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    row: usize,
    vk: u16,
}

fn plan(config: &Config) -> Vec<Key> {
    let mut seen = [false; 256];
    config
        .keys
        .iter()
        .enumerate()
        .filter_map(|(row, k)| {
            if !k.rapid_fire
                || !k.active_combo_prefix().is_empty()
                || !(1..=254).contains(&k.vk_code)
                || std::mem::replace(&mut seen[usize::from(k.vk_code)], true)
            {
                return None;
            }
            Some(Key { row, vk: k.vk_code })
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct HoldRepeat {
    press: Option<u32>,
    due: Option<Instant>,
}

impl HoldRepeat {
    pub(crate) fn tick(
        &mut self,
        now: Instant,
        vk: u16,
        press: Option<u32>,
        interval: Duration,
        gate: &OutputGate,
        send: impl FnOnce() -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        if self.press != press {
            self.press = press;
            gate.manual(vk, press.is_some());
            self.due = press.map(|_| now + interval);
        }
        if self.due.is_some_and(|due| now >= due) {
            // The first down and the eventual key-up both come from the keyboard.
            // Send at most once per tick, including after a long scheduling delay.
            self.due = Some(now + interval);
            gate.repeat(vk, send)?;
        }
        Ok(())
    }
}

struct LiveKey {
    key: Key,
    watch: rapid_fire::Watch,
    repeat: HoldRepeat,
    snapshot: window::BindingSnapshot,
    output: Arc<OutputGate>,
    failed_press: Option<u32>,
}

impl LiveKey {
    fn tick(
        &mut self,
        now: Instant,
        foreground: isize,
        revision: u64,
        interval: Duration,
        binding: &window::WindowBinding,
    ) -> anyhow::Result<()> {
        let vk = self.key.vk;
        // Sampling away from the target also retires a missed release.
        let physical = self.watch.press();
        let press = physical.filter(|_| foreground == self.snapshot.target().hwnd());
        if self.failed_press.is_some() && self.failed_press != physical {
            self.failed_press = None;
        }
        let eligible = press.filter(|p| Some(*p) != self.failed_press);
        let result = self
            .repeat
            .tick(now, vk, eligible, interval, &self.output, || {
                binding.with_current_target(&self.snapshot, |target| {
                    let Some(receiver) = input::manual_receiver(target) else {
                        return Ok(false);
                    };
                    if REVISION.load(Ordering::Acquire) != revision || self.watch.press() != press {
                        return Ok(false);
                    }
                    receiver.repeat(vk)
                })
            });
        if result.is_err() {
            self.failed_press = press;
            self.repeat = HoldRepeat::default();
            self.output.manual(vk, false);
        }
        result
    }
}

impl Drop for LiveKey {
    fn drop(&mut self) {
        self.output.manual(self.key.vk, false);
    }
}

#[derive(PartialEq, Eq)]
struct Rule {
    row: usize,
    vk: u16,
    prefix: Vec<u16>,
    repeat: bool,
    minimums: std::collections::BTreeMap<u16, u32>,
}

impl Rule {
    fn members(&self) -> impl Iterator<Item = u16> + '_ {
        self.prefix.iter().copied().chain([self.vk])
    }

    fn minimum(&self, vk: u16) -> u32 {
        self.minimums.get(&vk).copied().unwrap_or(0)
    }
}

struct ManualChord {
    rule: Rule,
    watch: rapid_fire::ComboWatch,
    // Down/Up from a quick tap can arrive before the worker's first tick.
    pressed: bool,
    receiver: Option<input::ChordReceiver>,
    chord: Option<crate::combo::Chord>,
    release_due: Option<Instant>,
    due: Option<Instant>,
    snapshot: window::BindingSnapshot,
    gate: Arc<OutputGate>,
}

impl ManualChord {
    fn hold_intent(&self, active: bool) {
        self.gate.manual_hold_intent(
            self.rule.members().filter(|&vk| self.rule.minimum(vk) == 0),
            active,
        );
    }

    fn release_pulses(&mut self) {
        if let (Some(chord), Some(receiver)) = (&mut self.chord, &self.receiver) {
            if let Err(error) =
                chord.release_pulses(|vk| self.rule.minimum(vk) > 0, |vk| receiver.up(vk))
            {
                crate::logging::log_error("combo_release", &error);
            }
        }
        self.release_due = None;
    }

    fn finish(&mut self) {
        if let (Some(mut chord), Some(receiver)) = (self.chord.take(), self.receiver.take()) {
            if let Err(error) = chord.release(|vk| receiver.up(vk)) {
                crate::logging::log_error("combo_release", &error);
            }
        }
        if self.pressed {
            self.hold_intent(false);
        }
        self.pressed = false;
        self.due = None;
        self.release_due = None;
    }

    fn tick(
        &mut self,
        now: Instant,
        interval: Duration,
        current: impl Fn() -> bool,
        binding: &window::WindowBinding,
    ) -> anyhow::Result<()> {
        if !current() {
            return Ok(());
        }
        if self.release_due.is_some_and(|at| at <= now) {
            self.release_pulses();
        }
        // Never resume an old hold in a different control or window.
        if self.receiver.as_ref().is_some_and(|r| !r.current()) {
            self.finish();
            self.watch.cancel_capture();
        }
        // Bound each pass so queued taps cannot starve other keys or shutdown.
        for _ in 0..32 {
            if !current() {
                break;
            }
            let Some(edge) = self.watch.pop() else {
                break;
            };
            match edge {
                rapid_fire::ComboEdge::Down => {
                    self.finish();
                    self.receiver = binding.with_current_target(&self.snapshot, |target| {
                        Ok(input::ChordReceiver::focused(target))
                    })?;
                    if self.receiver.is_some() {
                        self.pressed = true;
                        self.hold_intent(true);
                        self.send_batch(now, interval, &current, binding)?;
                    }
                }
                rapid_fire::ComboEdge::Up => {
                    self.finish();
                }
            }
        }
        if self.pressed && self.due.is_some_and(|at| at <= now) {
            self.send_batch(now, interval, &current, binding)?;
        }
        Ok(())
    }

    fn send_batch(
        &mut self,
        now: Instant,
        interval: Duration,
        current: impl Fn() -> bool,
        binding: &window::WindowBinding,
    ) -> anyhow::Result<()> {
        let Some(receiver) = &self.receiver else {
            return Ok(());
        };
        if self.chord.is_none() {
            self.chord = crate::combo::Chord::try_start_manual(
                self.gate.clone(),
                &self.rule.prefix,
                self.rule.vk,
                |vk| self.rule.minimum(vk) > 0,
            );
        }
        let Some(chord) = &mut self.chord else {
            self.due = Some(now + Duration::from_millis(8));
            return Ok(());
        };
        let mut down = |vk| {
            let minimum = self.rule.minimum(vk);
            let sent = binding.with_current_target(&self.snapshot, |_| {
                self.snapshot
                    .try_key_down(vk, minimum, || receiver.down(vk))
            })?;
            if sent && minimum > 0 {
                self.release_due = Some(now + Duration::from_millis(20));
            }
            Ok(sent)
        };
        if chord.complete() {
            for vk in self.rule.members() {
                if !current() || self.watch.has_edges() {
                    break;
                }
                if self.rule.minimum(vk) > 0 {
                    chord.pulse(vk, &mut down)?;
                } else {
                    binding.with_current_target(&self.snapshot, |_| receiver.repeat(vk))?;
                }
            }
        } else {
            // A short tap still gets one complete initial down/up sequence.
            while !chord.complete() && current() {
                chord.advance_if(&mut down)?;
            }
        }
        self.due = if chord.complete() {
            self.rule.repeat.then_some(now + interval)
        } else {
            Some(now)
        };
        Ok(())
    }
}

impl Drop for ManualChord {
    fn drop(&mut self) {
        self.finish();
    }
}

pub struct Resident {
    quit: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Resident {
    pub fn start(
        config: Arc<RwLock<Config>>,
        binding: Arc<window::WindowBinding>,
        output: Arc<OutputGate>,
        status: Arc<RwLock<String>>,
    ) -> anyhow::Result<Self> {
        let quit = Arc::new(AtomicBool::new(false));
        let stop = quit.clone();
        let worker = thread::Builder::new()
            .name("manual-repeat".into())
            .spawn(move || {
                run(
                    &stop,
                    &config,
                    &binding,
                    &output,
                    &status,
                    crate::hook::GlobalHooks::keyboard_available,
                )
            })?;
        let _ = THREAD.set(worker.thread().clone());
        worker.thread().unpark();
        Ok(Self {
            quit,
            worker: Some(worker),
        })
    }
}

fn run(
    stop: &AtomicBool,
    config: &RwLock<Config>,
    binding: &window::WindowBinding,
    output: &Arc<OutputGate>,
    status: &RwLock<String>,
    keyboard_available: impl Fn() -> bool,
) {
    let mut revision = 0;
    let mut identity = None;
    let mut interval = Duration::from_millis(crate::config::MIN_DELAY_MS.into());
    let mut keys: Vec<LiveKey> = Vec::new();
    let mut combos: Vec<ManualChord> = Vec::new();
    let mut timer_resolution = None;
    INPUT_WAKE.get_or_init(|| unsafe {
        CreateEventW(None, false, false, None)
            .ok()
            .map(|h| OwnedHandle::from_raw_handle(h.0))
    });
    let timer = HighResolutionTimer::new();
    while !stop.load(Ordering::Acquire) {
        let current = REVISION.load(Ordering::Acquire);
        if revision != current {
            revision = current;
            let (enabled, epoch) = master_state();
            let target = binding
                .snapshot()
                .filter(|_| enabled && keyboard_available());
            let new_identity = target
                .as_ref()
                .map(|t| (t.generation(), PROFILE.load(Ordering::Acquire), epoch));
            if identity != new_identity {
                keys.clear();
                combos.clear();
                identity = new_identity;
            }
            if let Some(snapshot) = target {
                let config = config.read();
                let mut seen = [false; 256];
                let rules: Vec<_> = config
                    .keys
                    .iter()
                    .enumerate()
                    .filter_map(|(row, k)| {
                        if k.active_combo_prefix().is_empty()
                            || !(1..=254).contains(&k.vk_code)
                            || std::mem::replace(&mut seen[usize::from(k.vk_code)], true)
                        {
                            return None;
                        }
                        Some(Rule {
                            row,
                            vk: k.vk_code,
                            prefix: k.combo_prefix.clone(),
                            repeat: k.rapid_fire,
                            minimums: k.combo_min_interval_ms.clone(),
                        })
                    })
                    .collect();
                combos.retain(|live| rules.contains(&live.rule));
                for live in &combos {
                    live.watch.refresh_revision(revision);
                }
                let desired: Vec<_> = plan(&config)
                    .into_iter()
                    .filter(|k| !seen[usize::from(k.vk)])
                    .collect();
                let new_interval = Duration::from_millis(u64::from(
                    config.rapid_interval_ms.clamp(MIN_DELAY_MS, MAX_DELAY_MS),
                ));
                if new_interval != interval {
                    interval = new_interval;
                    let due = Instant::now() + interval;
                    for live in &mut keys {
                        if live.repeat.press.is_some() {
                            live.repeat.due = Some(due);
                        }
                    }
                    for live in &mut combos {
                        if live.rule.repeat
                            && live
                                .chord
                                .as_ref()
                                .is_some_and(crate::combo::Chord::complete)
                        {
                            live.due = Some(due);
                        }
                    }
                }
                keys.retain(|live| desired.contains(&live.key));
                for rule in rules {
                    if !combos.iter().any(|live| live.rule == rule) {
                        combos.push(ManualChord {
                            watch: rapid_fire::ComboWatch::start(
                                rule.vk,
                                snapshot.target().hwnd(),
                                revision,
                                epoch,
                            ),
                            rule,
                            pressed: false,
                            receiver: None,
                            chord: None,
                            release_due: None,
                            due: None,
                            snapshot: snapshot.clone(),
                            gate: output.clone(),
                        });
                    }
                }
                for key in desired {
                    if !keys.iter().any(|live| live.key == key) {
                        keys.push(LiveKey {
                            key,
                            watch: rapid_fire::Watch::start(key.vk),
                            repeat: HoldRepeat::default(),
                            snapshot: snapshot.clone(),
                            output: output.clone(),
                            failed_press: None,
                        });
                    }
                }
            }
        }
        let now = Instant::now();
        let mut pending = false;
        let mut mask = 0;
        let mut deadline: Option<Instant> = None;
        let mut foreground = None;
        for combo in &mut combos {
            if !combo.pressed && !combo.watch.has_edges() {
                continue;
            }
            if let Err(error) = combo.tick(
                now,
                interval,
                || master_enabled() && revision == settings_revision(),
                binding,
            ) {
                combo.finish();
                combo.watch.cancel_capture();
                *status.write() = format!("第 {} 行组合已停止：{error}", combo.rule.row + 1);
                crate::logging::log_error("manual_combo", &error);
            }
            if combo.pressed {
                mask |= 1 << combo.rule.row;
            }
            pending |= combo.pressed || combo.watch.has_edges();
            for at in combo.due.into_iter().chain(combo.release_due) {
                deadline = Some(deadline.map_or(at, |old| old.min(at)));
            }
        }
        for live in &mut keys {
            if !live.watch.pending() && live.repeat.press.is_none() {
                live.failed_press = None;
                continue;
            }
            if REVISION.load(Ordering::Acquire) != revision {
                break;
            }
            let front = *foreground.get_or_insert_with(|| unsafe {
                windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize
            });
            if let Err(e) = live.tick(now, front, revision, interval, binding) {
                crate::logging::log_error("rapid_fire", &e);
                *status.write() = format!("第 {} 行连发失败：{e}", live.key.row + 1);
            }
            if live.repeat.press.is_some() {
                mask |= 1 << live.key.row;
            }
            pending |= live.watch.pending() || live.repeat.press.is_some();
            if let Some(at) = live.repeat.due {
                deadline = Some(deadline.map_or(at, |old| old.min(at)));
            }
        }
        ACTIVE.store(mask, Ordering::Release);
        if timer.is_none() && deadline.is_some() {
            timer_resolution.get_or_insert_with(crate::engine::ActiveTimerResolution::acquire);
        } else {
            timer_resolution = None;
        }
        if stop.load(Ordering::Acquire) || REVISION.load(Ordering::Acquire) != revision {
            continue;
        }
        if pending {
            let focus_check = Duration::from_millis(16);
            let wait = deadline.map_or(focus_check, |at| {
                at.saturating_duration_since(Instant::now())
                    .min(focus_check)
            });
            wait_for_input_or_deadline(timer.as_ref(), wait);
        } else {
            // Input edges, setting changes and shutdown latch an unpark token.
            thread::park();
        }
    }
    ACTIVE.store(0, Ordering::Release);
}
impl Drop for Resident {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
pub(crate) fn test_repeat_before_and_after(auto_actions: impl FnOnce(Arc<OutputGate>)) {
    let gate = Arc::new(OutputGate::default());
    let mut repeat = HoldRepeat::default();
    let start = Instant::now();
    let interval = Duration::from_millis(20);
    let mut count = 0;
    let mut tick = |ms, press| {
        repeat
            .tick(
                start + Duration::from_millis(ms),
                65,
                press,
                interval,
                &gate,
                || {
                    count += 1;
                    Ok(true)
                },
            )
            .unwrap();
        count
    };
    assert_eq!(tick(0, Some(1)), 0);
    assert_eq!(tick(20, Some(1)), 1);
    auto_actions(gate.clone());
    assert_eq!(tick(40, Some(1)), 2);
    assert_eq!(tick(45, None), 2);
    assert_eq!(tick(80, None), 2);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::KeyConfig, rapid_fire::SimulatedKeys};

    // Run separately so concurrent tests cannot change the global hook/profile
    // state while sampling actual Windows scheduler and message-queue timing.
    #[test]
    #[ignore = "wall-clock probe, run in its own test process"]
    fn measure_manual_combo_at_hidden_window() {
        measure_combo(None);
        measure_combo(Some(10_000));
    }

    fn measure_combo(g_minimum_ms: Option<u32>) {
        use crate::input::tests::HiddenWindow;
        use windows::Win32::UI::WindowsAndMessaging::{WM_KEYDOWN, WM_KEYUP};
        let root = HiddenWindow::create(Default::default());
        let child = HiddenWindow::create(root.0);
        let binding = window::WindowBinding::for_hidden_window(root.0, child.0);
        let mut config = Config::default();
        config.keys[0] = KeyConfig {
            vk_code: 83,
            rapid_fire: true,
            combo_prefix: vec![65, 68, 71],
            combo_min_interval_ms: g_minimum_ms.map(|ms| (71, ms)).into_iter().collect(),
            ..KeyConfig::default()
        };
        let config = RwLock::new(config);
        let gate = Arc::new(OutputGate::default());
        let status = RwLock::new(String::new());
        let stop = AtomicBool::new(false);
        let mut events = Vec::new();
        let duration = Duration::from_millis(g_minimum_ms.map_or(2000, |ms| u64::from(ms) + 500));
        thread::scope(|scope| {
            let worker = scope.spawn(|| run(&stop, &config, &binding, &gate, &status, || true));
            let limit = Instant::now() + Duration::from_secs(3);
            let start = Instant::now();
            if g_minimum_ms.is_some() {
                binding.observe_physical_down(71, || root.0 .0 as isize);
            }
            let epoch = loop {
                if let Some(epoch) =
                    rapid_fire::capture_combo_down(83, || root.0 .0 as isize, || true)
                {
                    break Some(epoch);
                }
                if Instant::now() >= limit {
                    break None;
                }
                thread::sleep(Duration::from_millis(1));
            };
            if let Some(epoch) = epoch {
                worker.thread().unpark();
                while start.elapsed() < duration {
                    while let Some(msg) = child.key_message() {
                        events.push((msg.message, msg.wParam.0, start.elapsed()));
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                rapid_fire::capture_combo_up(83, epoch);
                worker.thread().unpark();
                let end = Instant::now() + Duration::from_millis(250);
                while Instant::now() < end
                    && events.last().is_none_or(|e| (e.0, e.1) != (WM_KEYUP, 65))
                {
                    if let Some(msg) = child.key_message() {
                        events.push((msg.message, msg.wParam.0, start.elapsed()));
                    } else {
                        thread::yield_now();
                    }
                }
            }
            stop.store(true, Ordering::Release);
            worker.thread().unpark();
        });
        let downs = events
            .iter()
            .filter(|e| e.0 == WM_KEYDOWN)
            .collect::<Vec<_>>();
        if let Some(ms) = g_minimum_ms {
            let g: Vec<_> = events.iter().filter(|e| e.1 == 71).collect();
            assert_eq!(
                g.iter().map(|e| e.0).collect::<Vec<_>>(),
                [WM_KEYDOWN, WM_KEYUP]
            );
            assert!(g[0].2 >= Duration::from_millis(ms.into()));
            let other: Vec<_> = downs.iter().filter(|e| e.1 != 71).collect();
            for batch in other.chunks_exact(3) {
                assert_eq!(batch.iter().map(|e| e.1).collect::<Vec<_>>(), [65, 68, 83]);
            }
            println!(
                "after physical G: G at {:.3}s; {} A/D/S batches in {:.1}s",
                g[0].2.as_secs_f64(),
                other.len() / 3,
                duration.as_secs_f64()
            );
            assert!(other.len() / 3 > 350);
            return;
        }
        for batch in downs.chunks_exact(4) {
            assert_eq!(
                batch.iter().map(|e| e.1).collect::<Vec<_>>(),
                [65, 68, 71, 83]
            );
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| e.0 == WM_KEYUP)
                .map(|e| e.1)
                .collect::<Vec<_>>(),
            [83, 71, 68, 65]
        );
        let s_ticks = downs.iter().filter(|e| e.1 == 83).collect::<Vec<_>>();
        assert!(
            s_ticks.len() > 30,
            "received only {} S downs",
            s_ticks.len()
        );
        let mut gaps: Vec<_> = s_ticks
            .windows(2)
            .map(|e| (e[1].2 - e[0].2).as_micros())
            .collect();
        gaps.sort_unstable();
        println!("2s ADGS: {} full batches, first S observed at {:.2} ms; S gap median {:.2} ms, p95 {:.2} ms",
            s_ticks.len(), s_ticks[0].2.as_secs_f64()*1000.0, gaps[gaps.len()/2] as f64/1000.0, gaps[gaps.len()*95/100] as f64/1000.0);
    }

    #[test]
    fn manual_combo_repeats_all_members_at_the_single_key_interval() {
        use crate::input::tests::HiddenWindow;
        use windows::Win32::UI::WindowsAndMessaging::{WM_KEYDOWN, WM_KEYUP};
        let root = HiddenWindow::create(Default::default());
        let child = HiddenWindow::create(root.0);
        let binding = window::WindowBinding::for_hidden_window(root.0, child.0);
        let gate = Arc::new(OutputGate::default());
        let hwnd = root.0 .0 as isize;
        let mut live = ManualChord {
            rule: Rule {
                row: 0,
                vk: 83,
                prefix: vec![65, 68, 71],
                repeat: true,
                minimums: Default::default(),
            },
            watch: rapid_fire::ComboWatch::start(83, hwnd, 1, 0),
            pressed: false,
            receiver: None,
            chord: None,
            release_due: None,
            due: None,
            snapshot: binding.snapshot().unwrap(),
            gate: gate.clone(),
        };
        let start = Instant::now();
        let tick = |live: &mut ManualChord, ms| {
            live.tick(
                start + Duration::from_millis(ms),
                Duration::from_millis(20),
                || true,
                &binding,
            )
            .unwrap()
        };
        let messages = || {
            std::iter::from_fn(|| child.key_message())
                .map(|msg| (msg.wParam.0, msg.message, (msg.lParam.0 >> 30) & 1))
                .collect::<Vec<_>>()
        };
        live.watch.press_in_test_window(hwnd);
        let down = [65, 68, 71, 83].map(|vk| (vk, WM_KEYDOWN, 0));
        let repeat = [65, 68, 71, 83].map(|vk| (vk, WM_KEYDOWN, 1));
        let up = [83, 71, 68, 65].map(|vk| (vk, WM_KEYUP, 1));
        tick(&mut live, 0);
        assert_eq!(messages(), down);
        for ms in (20..=1000).step_by(20) {
            tick(&mut live, ms - 1);
            assert!(messages().is_empty());
            tick(&mut live, ms);
            assert_eq!(messages(), repeat);
        }
        live.watch.release_in_test_window();
        tick(&mut live, 1001);
        assert_eq!(messages(), up);
        tick(&mut live, 1050);
        assert!(messages().is_empty());
        live.rule.repeat = false;
        live.watch.press_in_test_window(hwnd);
        live.watch.release_in_test_window();
        tick(&mut live, 1060);
        assert_eq!(messages(), [down, up].concat());
        live.watch.press_in_test_window(hwnd);
        tick(&mut live, 1100);
        assert_eq!(messages(), down);
        tick(&mut live, 1200);
        assert!(messages().is_empty());
        live.watch.release_in_test_window();
        tick(&mut live, 1201);
        assert_eq!(messages(), up);

        // G was sent just above, so its ten-second cooldown is active.
        // An overlapping automatic G press must not delay the manual S batch.
        live.rule.repeat = true;
        live.rule.minimums.insert(71, 10_000);
        assert!(gate.auto_down(71, || Ok(())).unwrap());
        live.watch.press_in_test_window(hwnd);
        tick(&mut live, 1300);
        assert_eq!(messages(), [down[0], down[1], down[3]]);
        for ms in (1320..=1580).step_by(20) {
            tick(&mut live, ms);
            assert_eq!(messages(), [repeat[0], repeat[1], repeat[3]]);
        }
        gate.auto_up(71, || Ok(())).unwrap();
        tick(&mut live, 1600);
        assert_eq!(messages(), [repeat[0], repeat[1], repeat[3]]);
        // G remains independently usable while the combo is still held.
        assert!(gate.auto_down(71, || Ok(())).unwrap());
        gate.auto_up(71, || Ok(())).unwrap();
        drop(live);
        assert_eq!(messages(), [up[0], up[2], up[3]]);
        assert!(gate.reserve_chord(&[65, 68, 71, 83], false));
        assert!(root.key_message().is_none());
    }

    #[test]
    fn two_to_five_held_keys_repeat_independently_until_their_own_release() {
        for count in 2..=5 {
            let physical = SimulatedKeys::default();
            let configured = Config {
                keys: (65..65 + count)
                    .map(|vk| KeyConfig {
                        rapid_fire: true,
                        enabled: false,
                        vk_code: vk,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
            let keys = plan(&configured);
            let watches: Vec<_> = keys
                .iter()
                .map(|key| physical.watch(key.vk, false))
                .collect();
            let mut repeats: Vec<_> = keys.iter().map(|_| HoldRepeat::default()).collect();
            let start = Instant::now();
            let gate = OutputGate::default();
            let interval = Duration::from_millis(20);
            let mut held = vec![true; keys.len()];
            for key in &keys {
                physical.observe(key.vk, true, false);
            }
            let mut tick = |ms: u64, held: &[bool]| {
                let mut sent = vec![];
                let now = start + Duration::from_millis(ms);
                for (i, key) in keys.iter().enumerate() {
                    repeats[i]
                        .tick(
                            now,
                            key.vk,
                            watches[i].press_simulated(now, held[i]),
                            interval,
                            &gate,
                            || {
                                sent.push(key.vk);
                                Ok(true)
                            },
                        )
                        .unwrap();
                }
                sent
            };
            assert!(tick(0, &held).is_empty());
            for i in 0..keys.len() {
                let ms = (i as u64 + 1) * 20;
                let expected = keys[i..].iter().map(|k| k.vk).collect::<Vec<_>>();
                assert_eq!(tick(ms, &held), expected);
                held[i] = false;
                physical.observe(keys[i].vk, false, true);
            }
            assert!(tick(200, &held).is_empty());
        }
    }
    #[test]
    fn disabling_a_configured_combo_uses_the_single_key_repeat_setting() {
        let mut config = Config::default();
        let row = &mut config.keys[0];
        row.vk_code = 83;
        row.rapid_fire = true;
        row.combo_prefix = vec![65, 68, 71];
        assert!(plan(&config).is_empty());
        config.keys[0].combo_enabled = false;
        assert_eq!(plan(&config), [Key { row: 0, vk: 83 }]);
        config.keys[0].rapid_fire = false;
        assert!(plan(&config).is_empty());
    }

    #[test]
    fn checked_rows_deduplicate_one_key_without_requiring_auto_enable() {
        let key = |vk_code, enabled, rapid_fire| KeyConfig {
            vk_code,
            enabled,
            rapid_fire,
            ..KeyConfig::default()
        };
        let config = Config {
            keys: vec![
                key(65, true, false),
                key(65, false, true),
                key(65, true, true),
                key(66, true, true),
                key(0, false, true),
                key(255, true, true),
            ],
            max_loops: 0,
            ..Config::default()
        };
        assert_eq!(
            plan(&config)
                .iter()
                .map(|k| (k.row, k.vk))
                .collect::<Vec<_>>(),
            [(1, 65), (3, 66)]
        );
    }
}
