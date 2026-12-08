pub mod ui;
use crate::image_match::{rgb_frame, run_detection, MATCH_BUSY};

use crate::{
    config::Config,
    window::{BindingSnapshot, WindowBinding},
    workflow::{platform, Picture},
};
use anyhow::{ensure, Result};

use parking_lot::{Condvar, Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub const MAX_TARGETS: usize = 32;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub id: u64,
    pub enabled: bool,
    pub picture: Picture,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub targets: Vec<Target>,
    pub interval_ms: u32,
    pub threshold: u16,
    pub cooldown_ms: u32,
    pub sound: bool,
    pub volume: u8,
    pub sound_ms: u32,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            interval_ms: 250,
            threshold: 900,
            cooldown_ms: 1000,
            sound: true,
            volume: 100,
            sound_ms: 600,
        }
    }
}
impl Settings {
    pub fn sanitize(&mut self) {
        self.targets.truncate(MAX_TARGETS);
        self.interval_ms = self.interval_ms.clamp(250, 60000);
        self.threshold = self.threshold.clamp(500, 1000);
        self.cooldown_ms = self.cooldown_ms.clamp(250, 60000);
        self.volume = self.volume.min(100);
        self.sound_ms = self.sound_ms.clamp(100, 5000);
    }
    pub fn has_targets(&self) -> bool {
        self.targets.iter().any(|t| t.enabled)
    }
    pub fn add(&mut self, picture: Picture) -> Result<u64> {
        if let Some(target) = self.targets.iter().find(|t| t.picture.png == picture.png) {
            return Ok(target.id);
        }
        ensure!(
            self.targets.len() < MAX_TARGETS,
            "最多添加 {MAX_TARGETS} 张监控图片"
        );
        ensure!(
            self.targets
                .iter()
                .map(|t| t.picture.png.len())
                .sum::<usize>()
                + picture.png.len()
                <= 8 * 1024 * 1024,
            "监控图片总大小不能超过 8 MiB"
        );
        let mut pixels = 0u64;
        for entry in self
            .targets
            .iter()
            .map(|t| &t.picture)
            .chain(std::iter::once(&picture))
        {
            let image = entry.decode_monitor()?;
            pixels += image.width() as u64 * image.height() as u64;
            ensure!(
                pixels <= 2_000_000,
                "监控模板总像素不能超过 200 万，请减少图片或截取较小区域"
            );
        }
        let id = fastrand::u64(1..);
        self.targets.push(Target {
            id,
            enabled: true,
            picture,
        });
        Ok(id)
    }
    pub fn move_target(&mut self, from: usize, insert: usize) {
        if from >= self.targets.len() || insert > self.targets.len() {
            return;
        }
        let target = self.targets.remove(from);
        self.targets
            .insert(if insert > from { insert - 1 } else { insert }, target);
    }
}
#[derive(Default, Clone)]
pub struct Status {
    pub profile: String,
    pub active: bool,
    pub message: String,
    pub hits: BTreeMap<u64, u64>,
    pub elapsed_ms: u64,
    pub cached: bool,
}
pub static STATUS: once_cell::sync::Lazy<RwLock<Status>> =
    once_cell::sync::Lazy::new(|| RwLock::new(Status::default()));

// The exact Screen Watch production detector. Feed original RGB pixels so its
// grayscale conversion, exact indexes, and coarse/refine scores stay identical.
struct Detector {
    prepared: Option<Arc<screen_watch_detector::detect::PreparedDetector>>,
    previous: Option<image::RgbaImage>,
    matches: Vec<u64>,
    tracked: Vec<screen_watch_detector::detect::Match>,
    match_ms: u64,
    diagnostic_ms: u64,
    hit_details: String,
}
impl Detector {
    fn prepare(settings: &Settings) -> Result<Self> {
        ensure!(settings.targets.len() <= MAX_TARGETS, "监控图片数量超限");
        ensure!(
            settings
                .targets
                .iter()
                .map(|t| t.picture.png.len())
                .sum::<usize>()
                <= 8 * 1024 * 1024,
            "监控图片总大小不能超过 8 MiB"
        );
        let mut frames = Vec::new();
        let mut pixels = 0;
        for target in settings.targets.iter().filter(|t| t.enabled) {
            let image = target.picture.decode_monitor()?;
            pixels += image.width() as u64 * image.height() as u64;
            ensure!(pixels <= 2_000_000, "监控模板总像素不能超过 200 万");
            frames.push((target.id, rgb_frame(image)));
        }
        let prepared = crate::image_match::prepare(frames, settings.threshold)?;
        Ok(Self {
            prepared,
            previous: None,
            matches: vec![],
            tracked: vec![],
            match_ms: 0,
            diagnostic_ms: 0,
            hit_details: String::new(),
        })
    }
    fn scan(
        &mut self,
        frame: image::RgbaImage,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<(Vec<u64>, bool)> {
        check()?;
        if self.previous.as_ref() == Some(&frame) {
            self.match_ms = 0;
            self.diagnostic_ms = 0;
            return Ok((self.matches.clone(), true));
        }
        // Keep the exact synchronous upstream matcher off the session's control
        // thread. A cancelled scan discards its result; a single lease prevents
        // overlapping old/new scans or an unbounded queue after rapid restarts.
        let prepared = self.prepared.clone();
        let tracked = self.tracked.clone();
        let (frame, matches, match_ms, diagnostic_ms) = run_detection(
            MATCH_BUSY.clone(),
            move || {
                let started = Instant::now();
                let matches = prepared
                    .map(|p| crate::image_match::scan_visible(&p, &frame, false, &tracked))
                    .transpose();
                let matches = match matches {
                    Ok(found) => found
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(h, _)| h)
                        .collect::<Vec<_>>(),
                    Err(error) => return Err(error),
                };
                let match_ms = started.elapsed().as_millis() as u64;
                let diagnostic_started = Instant::now();
                if matches.is_empty() {
                    crate::image_match::record_miss(&frame, false);
                }
                Ok((
                    frame,
                    matches,
                    match_ms,
                    diagnostic_started.elapsed().as_millis() as u64,
                ))
            },
            &mut check,
        )??;
        check()?;
        self.match_ms = match_ms;
        self.diagnostic_ms = diagnostic_ms;
        self.hit_details = matches
            .iter()
            .map(|hit| format!("{}:{:.4}@{:?}", hit.target_id, hit.score, hit.box_xyxy))
            .collect::<Vec<_>>()
            .join(",");
        for hit in &matches {
            if let Some(old) = self
                .tracked
                .iter_mut()
                .find(|old| old.target_id == hit.target_id)
            {
                *old = hit.clone();
            } else {
                self.tracked.push(hit.clone());
            }
        }
        self.matches = matches
            .into_iter()
            .filter_map(|m| m.target_id.parse().ok())
            .collect();
        let mut seen = std::collections::BTreeSet::new();
        self.matches.retain(|id| seen.insert(*id));
        // One source only; retain at most the upstream per-frame cache budget.
        self.previous = (frame.len() <= 32 * 1024 * 1024).then_some(frame);
        Ok((self.matches.clone(), false))
    }
}

struct AlertRound {
    hits: Vec<u64>,
    sound_until: Instant,
    gap: Duration,
}
impl AlertRound {
    fn new(hits: &[u64], now: Instant, settings: &Settings) -> Option<Self> {
        if hits.is_empty() {
            return None;
        }
        let mut unique = hits.to_vec();
        unique.sort_unstable();
        unique.dedup();
        Some(Self {
            hits: unique,
            sound_until: now + Duration::from_millis(settings.sound_ms.into()),
            gap: Duration::from_millis(settings.cooldown_ms.into()),
        })
    }
    fn resume_at(&self, sound_finished: Instant) -> Instant {
        // Audio backends may finish slightly late. Always leave the full gap
        // after playback, including when audio is muted or unavailable.
        sound_finished.max(self.sound_until) + self.gap
    }
}
#[derive(Default)]
struct Stop {
    stopped: Mutex<bool>,
    wake: Condvar,
    flag: AtomicBool,
}
impl Stop {
    fn stop(&self) {
        self.flag.store(true, Ordering::Release);
        *self.stopped.lock() = true;
        self.wake.notify_all();
    }
    fn wait(&self, duration: Duration) {
        let mut stopped = self.stopped.lock();
        if !*stopped {
            self.wake.wait_for(&mut stopped, duration);
        }
    }
    fn check(&self) -> Result<()> {
        ensure!(!self.flag.load(Ordering::Acquire), "监控已停止");
        Ok(())
    }
    fn wait_until(&self, until: Instant, mut check: impl FnMut() -> Result<()>) -> Result<()> {
        loop {
            self.check()?;
            check()?;
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            // Stop wakes immediately; binding changes are checked at most 4 Hz.
            self.wait(remaining.min(Duration::from_millis(250)));
        }
    }
}
pub struct Session {
    stop: Arc<Stop>,
    worker: Option<JoinHandle<()>>,
}
impl Session {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        initial: Settings,
        profile: String,
        config: Arc<RwLock<Config>>,
        preferences: Arc<RwLock<crate::config::AppPreferences>>,
        edit_gate: Arc<Mutex<()>>,
        binding: Arc<WindowBinding>,
        snapshot: BindingSnapshot,
    ) -> Result<Self> {
        Self::start_with_capture(
            initial,
            profile,
            config,
            preferences,
            edit_gate,
            binding,
            snapshot,
            |binding, snapshot, check| platform::capture(binding, snapshot, check),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with_capture(
        initial: Settings,
        profile: String,
        config: Arc<RwLock<Config>>,
        preferences: Arc<RwLock<crate::config::AppPreferences>>,
        edit_gate: Arc<Mutex<()>>,
        binding: Arc<WindowBinding>,
        snapshot: BindingSnapshot,
        mut capture: impl FnMut(
                &Arc<WindowBinding>,
                &BindingSnapshot,
                &mut dyn FnMut() -> Result<()>,
            ) -> Result<image::RgbaImage>
            + Send
            + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(Stop::default());
        let worker_stop = stop.clone();
        *STATUS.write() = Status {
            profile: profile.clone(),
            active: true,
            message: "准备监控".into(),
            ..Default::default()
        };
        let worker = thread::Builder::new()
            .name("image-monitor".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // Leave key dispatch and the foreground application at normal priority.
                    screen_watch_detector::detect::enter_background_work_mode();
                    let mut settings = initial;
                    let mut prepared_settings = None;
                    let mut detector = None;
                    let mut last_scan_log = Instant::now()-Duration::from_secs(10);
                    while worker_stop.check().is_ok() && binding.is_current(&snapshot) {
                        {
                            let _edit = edit_gate.lock();
                            if preferences.read().selected_config == profile {
                                settings = config.read().image_monitor.clone();
                            }
                        }
                        settings.sanitize();
                        if prepared_settings.as_ref().is_none_or(|old: &Settings| {
                            old.targets != settings.targets || old.threshold != settings.threshold
                        }) {
                            detector = match Detector::prepare(&settings) {
                                Ok(detector) => Some(detector),
                                Err(error) => {
                                    STATUS.write().message = error.to_string();
                                    None
                                }
                            };
                            prepared_settings = Some(settings.clone());
                            crate::logging::log_event("image_monitor_config", &format!("threshold={} interval_ms={} templates={:?}", settings.threshold, settings.interval_ms, settings.targets.iter().filter(|t| t.enabled).map(|t| (t.id, t.picture.decode_monitor().map(|im| im.dimensions()).ok())).collect::<Vec<_>>()));
                            STATUS
                                .write()
                                .hits
                                .retain(|id, _| settings.targets.iter().any(|t| t.id == *id));
                        }
                        if !settings.has_targets() || detector.is_none() {
                            if !settings.has_targets() {
                                STATUS.write().message = "粘贴图片后自动监控".into();
                            }
                            worker_stop.wait(Duration::from_millis(500));
                            continue;
                        }
                        let started = Instant::now();
                        // Yield to workflow captures instead of competing for the capture resource.
                        let mut check = || {
                            worker_stop.check()?;
                            ensure!(binding.is_current(&snapshot), "监控绑定已改变");
                            ensure!(
                                !crate::output_gate::workflow_active(),
                                "编排执行中，稍后检测"
                            );
                            Ok(())
                        };
                        let scan = (|| -> Result<_> {
                            let frame = capture(&binding, &snapshot, &mut check)?;
                            detector
                                .as_mut()
                                .unwrap()
                                .scan(frame, &mut check)
                        })();
                        if worker_stop.check().is_err() || !binding.is_current(&snapshot) {
                            break;
                        }
                        let mut failed = false;
                        match scan {
                            Ok((hits, cached)) => {
                                if last_scan_log.elapsed()>=Duration::from_secs(10) {
                                    let diagnostic = detector.as_ref().unwrap();
                                    crate::logging::log_event("image_monitor_scan", &format!("hits={} cached={cached} elapsed_ms={} match_ms={} diagnostic_ms={} interval_ms={} threshold={}",hits.len(),started.elapsed().as_millis(),diagnostic.match_ms,diagnostic.diagnostic_ms,settings.interval_ms,settings.threshold));
                                    last_scan_log=Instant::now();
                                }

                                let round = AlertRound::new(&hits, Instant::now(), &settings);
                                let mut status = STATUS.write();
                                status.elapsed_ms = started.elapsed().as_millis() as u64;
                                status.cached = cached;
                                status.message = if hits.is_empty() {
                                    "监控中 · 暂未命中".into()
                                } else {
                                    format!("命中 {} 张图片", hits.len())
                                };
                                if let Some(round) = &round {
                                    for id in &round.hits {
                                        *status.hits.entry(*id).or_default() += 1;
                                    }
                                }
                                drop(status);
                                if let Some(round) = round {
                                    crate::logging::log_event(
                                        "image_monitor",
                                        &format!(
                                            "event=round templates={} cached={cached} sound_ms={} gap_ms={} matches={}",
                                            round.hits.len(), settings.sound_ms, settings.cooldown_ms, detector.as_ref().unwrap().hit_details
                                        ),
                                    );
                                    let round_check = || {
                                        worker_stop.check()?;
                                        ensure!(binding.is_current(&snapshot), "监控绑定已改变");
                                        Ok(())
                                    };
                                    STATUS.write().message = format!("命中 {} 张 · 提示中", round.hits.len());
                                    if settings.sound && settings.volume > 0 {
                                        play_alert(settings.volume, round.sound_until, &worker_stop, round_check);
                                    }
                                    let _ = worker_stop.wait_until(round.sound_until, round_check);
                                    STATUS.write().message = "提示间隔中".into();
                                    let _ = worker_stop.wait_until(round.resume_at(Instant::now()), round_check);
                                    // A full round replaces the ordinary scan delay. No capture,
                                    // matching or additional counts occur during sound + gap.
                                    continue;
                                }
                            }
                            Err(error) => {
                                failed = true;
                                STATUS.write().message = format!("稍后重试：{error:#}");
                                if !crate::output_gate::workflow_active() {
                                    crate::logging::log_error("image_monitor", &error);
                                }
                            }
                        }
                        // Screen Watch production cadence, with a separate error backoff.
                        let delay = scan_delay(settings.interval_ms, started.elapsed(), failed);
                        worker_stop.wait(delay);
                    }
                    worker_stop.stop();
                }));
                let mut status = STATUS.write();
                status.active = false;
                status.message = if result.is_ok() {
                    "已停止"
                } else {
                    "监控异常停止，请重新启动"
                }
                .into();
            });
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                STATUS.write().active = false;
                return Err(error.into());
            }
        };
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stop.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
fn scan_delay(interval_ms: u32, elapsed: Duration, failed: bool) -> Duration {
    if failed {
        return Duration::from_secs(2);
    }
    let interval = Duration::from_millis(interval_ms.into());
    if elapsed >= interval {
        Duration::from_millis(250)
    } else {
        interval
            .saturating_sub(elapsed)
            .max(Duration::from_millis(80))
    }
}
fn play_alert(volume: u8, until: Instant, stop: &Stop, mut check: impl FnMut() -> Result<()>) {
    if cfg!(test) || crate::background_smoke() || volume == 0 {
        return;
    }
    let wave = beep_wave(volume, 180);
    while check().is_ok() {
        let remaining = until.saturating_duration_since(Instant::now());
        let ms = remaining.as_millis().min(180) as u32;
        if ms == 0 {
            break;
        }
        // Keep audio on the existing monitor worker and shorten the final chunk.
        // Synchronous playback keeps its buffer alive and bounds stop latency.
        let tail;
        let chunk = if ms == 180 {
            &wave
        } else {
            tail = beep_wave(volume, ms);
            &tail
        };
        let ok = unsafe { PlaySoundW(chunk.as_ptr(), std::ptr::null_mut(), 0x0004 | 0x0002) };
        if ok == 0 {
            crate::logging::log_error("image_monitor_audio", &"提示音播放失败");
            let _ = stop.wait_until(until, &mut check);
            break;
        }
    }
}
#[link(name = "winmm")]
extern "system" {
    fn PlaySoundW(sound: *const u8, module: *mut std::ffi::c_void, flags: u32) -> i32;
}
// Same short PCM alert as Screen Watch: 1200 Hz, 180 ms, mono 16-bit.
fn beep_wave(volume: u8, ms: u32) -> Vec<u8> {
    use screen_watch_detector::audio::{
        beep_wave_with_params, DEFAULT_BEEP_FREQUENCY_HZ, DEFAULT_BEEP_MILLISECONDS,
        DEFAULT_BEEP_SAMPLE_RATE,
    };
    beep_wave_with_params(
        volume.into(),
        ms.min(DEFAULT_BEEP_MILLISECONDS),
        DEFAULT_BEEP_FREQUENCY_HZ,
        DEFAULT_BEEP_SAMPLE_RATE,
    )
}
#[cfg(test)]
mod tests;
