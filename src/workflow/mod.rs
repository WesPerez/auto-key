pub mod clipboard;
pub mod platform;
pub mod scheduler;
pub mod shortcut;
pub mod store;
#[cfg(test)]
mod tests;
pub mod ui;
pub mod vision;

use crate::{
    output_gate::OutputGate,
    window::{BindingSnapshot, WindowBinding},
    AppCommand,
};
use anyhow::{bail, ensure, Context, Result};
use image::RgbaImage;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        mpsc::{Receiver, TryRecvError},
        Arc,
    },
    time::{Duration, Instant},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Workflow {
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct TaskBook {
    pub tasks: Vec<Task>,
}
impl TaskBook {
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Task {
    pub id: u64,
    pub name: String,
    pub enabled: bool,
    pub shortcut: Option<shortcut::Shortcut>,
    /// 0 repeats until stopped; new and legacy tasks run once by default.
    pub repeat_count: u32,
    pub start_delay_ms: u32,
    pub interval_ms: u32,
    pub steps: Vec<Step>,
}
impl Default for Task {
    fn default() -> Self {
        Self {
            id: fastrand::u64(1..),
            name: "新任务".into(),
            enabled: true,
            shortcut: None,
            repeat_count: 1,
            start_delay_ms: 0,
            interval_ms: 5000,
            steps: vec![],
        }
    }
}
impl Task {
    pub fn workflow(&self) -> Workflow {
        Workflow {
            steps: self.steps.clone(),
        }
    }
}
impl<'de> Deserialize<'de> for TaskBook {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Saved {
            tasks: Vec<Task>,
            steps: Vec<Step>,
        }
        let saved = Saved::deserialize(deserializer)?;
        let mut tasks = saved.tasks;
        if !saved.steps.is_empty() {
            tasks.push(Task {
                name: "迁移的任务".into(),
                steps: saved.steps,
                ..Default::default()
            });
        }
        let mut ids = std::collections::BTreeSet::new();
        for task in &mut tasks {
            if task.id == 0 || !ids.insert(task.id) {
                loop {
                    task.id = fastrand::u64(1..);
                    if ids.insert(task.id) {
                        break;
                    }
                }
            }
            let mut old = std::mem::take(&mut task.steps).into_iter().peekable();
            while let Some(mut step) = old.next() {
                match &step.action {
                    Action::Find {
                        templates,
                        threshold,
                        timeout_ms,
                        poll_ms,
                        region,
                    } if step.enabled
                        && step.delay_ms == 0
                        && old.peek().is_some_and(|next| {
                            next.enabled
                                && matches!(
                                    next.action,
                                    Action::Click {
                                        matched: true,
                                        right: false,
                                        ..
                                    }
                                )
                        }) =>
                    {
                        // Only merge an explicitly enabled left click. Legacy recognition-only,
                        // disabled and right-click events retain their original semantics.
                        step.action = Action::ImageClick {
                            click: ClickOptions::default(),
                            templates: templates.clone(),
                            threshold: *threshold,
                            timeout_ms: *timeout_ms,
                            poll_ms: *poll_ms,
                            region: *region,
                        };
                        step.delay_ms = old.next().unwrap().delay_ms;
                    }
                    Action::Click {
                        matched: false,
                        x,
                        y,
                        right,
                    } => {
                        step.action = Action::Mouse {
                            click: ClickOptions::default(),
                            x: *x,
                            y: *y,
                            kind: if *right {
                                MouseKind::RightClick
                            } else {
                                MouseKind::LeftClick
                            },
                        };
                    }
                    _ => {}
                }
                task.steps.push(step);
            }
        }
        Ok(Self { tasks })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseKind {
    LeftClick,
    RightClick,
    Move,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub enabled: bool,
    pub delay_ms: u32,
    pub action: Action,
}
impl Step {
    pub fn new(action: Action) -> Self {
        Self {
            enabled: true,
            delay_ms: 100,
            action,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    KeySequence {
        keys: Vec<u16>,
        interval_ms: u32,
        #[serde(default)]
        mode: KeyMode,
        #[serde(default = "default_key_hold_ms")]
        hold_ms: u32,
    },
    Keys {
        value: String,
        text: bool,
        interval_ms: u32,
    },
    Find {
        templates: Vec<Picture>,
        threshold: u16,
        timeout_ms: u32,
        poll_ms: u32,
        region: Option<Region>,
    },
    ImageClick {
        templates: Vec<Picture>,
        threshold: u16,
        timeout_ms: u32,
        poll_ms: u32,
        region: Option<Region>,
        #[serde(default)]
        click: ClickOptions,
    },
    Mouse {
        x: i32,
        y: i32,
        kind: MouseKind,
        #[serde(default)]
        click: ClickOptions,
    },
    Click {
        matched: bool,
        x: i32,
        y: i32,
        right: bool,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyMode {
    #[default]
    Tap,
    Hold,
    Down,
    Up,
}

pub fn default_key_hold_ms() -> u32 {
    1000
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClickMethod {
    #[default]
    Auto,
    Message,
    Synchronous,
    Accessibility,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseTarget {
    #[default]
    Child,
    Root,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClickOptions {
    // Delivery details are chosen internally. Ignore legacy selector fields on load.
    #[serde(skip)]
    pub method: ClickMethod,
    #[serde(skip)]
    pub target: MouseTarget,
    pub hold_ms: u32,
    pub move_wait_ms: u32,
}

impl Default for ClickOptions {
    fn default() -> Self {
        Self {
            method: ClickMethod::Auto,
            target: MouseTarget::Child,
            hold_ms: 40,
            move_wait_ms: 100,
        }
    }
}

#[cfg(test)]
impl ClickOptions {
    fn background_test() -> Self {
        Self {
            method: ClickMethod::Message,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picture {
    pub name: String,
    pub png: Arc<Vec<u8>>,
}
impl Picture {
    pub fn from_image(name: String, image: &RgbaImage) -> Result<Self> {
        vision::Template::new(image)?;
        Self::encode(name, image)
    }
    pub fn for_monitor(name: String, image: &RgbaImage) -> Result<Self> {
        ensure!(
            image.width() >= 1
                && image.height() >= 1
                && image.width() <= 4096
                && image.height() <= 4096
                && image.width() as u64 * image.height() as u64 <= 2_000_000,
            "监控图片每边最多 4096 像素，总像素最多 200 万"
        );
        Self::encode(name, image)
    }
    fn encode(name: String, image: &RgbaImage) -> Result<Self> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, image::ImageFormat::Png)?;
        Ok(Self {
            name,
            png: Arc::new(bytes.into_inner()),
        })
    }
    pub fn decode(&self) -> Result<RgbaImage> {
        self.decode_with_limit(512, 4 * 1024 * 1024)
    }
    pub fn decode_monitor(&self) -> Result<RgbaImage> {
        let image = self.decode_with_limit(4096, 16 * 1024 * 1024)?;
        ensure!(
            image.width() as u64 * image.height() as u64 <= 2_000_000,
            "监控图片总像素最多 200 万"
        );
        Ok(image)
    }
    fn decode_with_limit(&self, side: u32, allocation: u64) -> Result<RgbaImage> {
        let max_bytes = if side > 512 {
            8 * 1024 * 1024
        } else {
            2 * 1024 * 1024
        };
        ensure!(self.png.len() <= max_bytes, "模板文件超过大小限制");
        let mut reader = image::ImageReader::with_format(
            std::io::Cursor::new(self.png.as_slice()),
            image::ImageFormat::Png,
        );
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(side);
        limits.max_image_height = Some(side);
        limits.max_alloc = Some(allocation);
        reader.limits(limits);
        Ok(reader.decode()?.to_rgba8())
    }
}

pub fn parse_keys(value: &str) -> Result<Vec<u16>> {
    let mut keys = Vec::new();
    for token in value.split_whitespace() {
        let token = token.to_ascii_uppercase();
        let vk = match token.as_str() {
            "ENTER" => 0x0D,
            "TAB" => 0x09,
            "SPACE" => 0x20,
            "ESC" => 0x1B,
            "BACKSPACE" => 0x08,
            "DELETE" => 0x2E,
            "LEFT" => 0x25,
            "UP" => 0x26,
            "RIGHT" => 0x27,
            "DOWN" => 0x28,
            "HOME" => 0x24,
            "END" => 0x23,
            _ if token.len() == 1 && token.as_bytes()[0].is_ascii_alphanumeric() => {
                u16::from(token.as_bytes()[0])
            }
            _ => token
                .strip_prefix('F')
                .and_then(|n| n.parse::<u16>().ok())
                .filter(|n| (1..=24).contains(n))
                .map(|n| 0x6F + n)
                .with_context(|| format!("不支持的按键 {token}；请用空格分隔，例如 A B ENTER"))?,
        };
        keys.push(vk);
    }
    ensure!(
        !keys.is_empty() && keys.len() <= 1024,
        "按键数量必须为 1 到 1024"
    );
    Ok(keys)
}

impl Workflow {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.steps.is_empty() && self.steps.len() <= 100,
            "任务需要 1 到 100 个步骤"
        );
        ensure!(self.steps.iter().any(|s| s.enabled), "没有启用的步骤");
        let mut has_match = false;
        let mut encoded_bytes = 0usize;
        for (index, step) in self.steps.iter().enumerate().filter(|(_, s)| s.enabled) {
            ensure!(step.delay_ms <= 60_000, "第 {} 步延迟超过 60 秒", index + 1);
            if let Action::ImageClick { click, .. } | Action::Mouse { click, .. } = &step.action {
                ensure!(click.hold_ms <= 5000, "鼠标按住时间不能超过 5 秒");
                ensure!(click.move_wait_ms <= 5000, "移动后等待不能超过 5 秒");
            }
            match &step.action {
                Action::KeySequence {
                    keys,
                    interval_ms,
                    hold_ms,
                    mode,
                } => {
                    ensure!(
                        !keys.is_empty()
                            && keys.len() <= 1024
                            && keys.iter().all(|k| crate::config::supported_combo_key(*k)
                                || crate::hotkey::is_modifier(*k)),
                        "第 {} 步需要有效的录入按键",
                        index + 1
                    );
                    ensure!(
                        *interval_ms <= 5000 && *hold_ms <= 60_000,
                        "按键间隔或按住时间超出范围"
                    );
                    if *mode != KeyMode::Tap {
                        let mut unique = std::collections::HashSet::new();
                        ensure!(
                            keys.iter().all(|k| unique.insert(*k)),
                            "按住、按下和松开事件不能重复录入同一个键"
                        );
                    }
                    has_match = false;
                }
                Action::Keys {
                    value,
                    text,
                    interval_ms,
                } => {
                    ensure!(
                        !value.is_empty() && value.len() <= 4096 && *interval_ms <= 5000,
                        "第 {} 步输入或间隔无效",
                        index + 1
                    );
                    if !text {
                        parse_keys(value)?;
                    }
                    has_match = false;
                }
                Action::Find {
                    templates,
                    threshold,
                    timeout_ms,
                    poll_ms,
                    ..
                }
                | Action::ImageClick {
                    templates,
                    threshold,
                    timeout_ms,
                    poll_ms,
                    ..
                } => {
                    ensure!(
                        !templates.is_empty() && templates.len() <= 8,
                        "第 {} 步需要 1 到 8 张模板",
                        index + 1
                    );
                    ensure!(
                        (500..=1000).contains(threshold)
                            && *timeout_ms <= 60_000
                            && (50..=5000).contains(poll_ms),
                        "识图阈值或等待参数无效"
                    );
                    for picture in templates {
                        encoded_bytes = encoded_bytes.saturating_add(picture.png.len());
                    }
                    ensure!(
                        encoded_bytes <= 8 * 1024 * 1024,
                        "任务模板总量超过 8 MiB，请减少模板"
                    );
                    has_match = matches!(step.action, Action::Find { .. });
                }
                Action::Click { matched, .. } => {
                    ensure!(
                        !matched || has_match,
                        "第 {} 步点击匹配中心前需要识图，且中间不能有输入或点击",
                        index + 1
                    );
                    has_match = false;
                }
                Action::Mouse { x, y, .. } => {
                    ensure!(
                        (0..=32767).contains(x) && (0..=32767).contains(y),
                        "鼠标坐标超出范围"
                    );
                    has_match = false;
                }
            }
        }
        Ok(())
    }

    pub fn validate_key_flow(&self) -> Result<()> {
        let mut held = std::collections::HashSet::new();
        for (index, step) in self.steps.iter().enumerate().filter(|(_, s)| s.enabled) {
            match &step.action {
                Action::KeySequence { keys, mode, .. } => {
                    for key in keys {
                        if *mode == KeyMode::Up {
                            ensure!(
                                held.remove(key),
                                "第 {} 步松开的键没有在前面按下",
                                index + 1
                            );
                        } else {
                            ensure!(
                                !held.contains(key),
                                "第 {} 步的键仍被前面步骤按住，请先松开",
                                index + 1
                            );
                            if *mode == KeyMode::Down {
                                held.insert(*key);
                            }
                        }
                    }
                }
                Action::Keys {
                    value, text: false, ..
                } => {
                    ensure!(
                        parse_keys(value)?.iter().all(|k| !held.contains(k)),
                        "第 {} 步与前面按住的键冲突，请先松开",
                        index + 1
                    );
                }
                _ => {}
            }
        }
        Ok(())
    }
}

pub fn locate(
    frame: &RgbaImage,
    matcher: &vision::Matcher,
    region: Option<Region>,
    mut check: impl FnMut() -> Result<()>,
) -> Result<Option<vision::Hit>> {
    let cropped;
    let (search, ox, oy) = if let Some(r) = region {
        ensure!(
            r.width > 0
                && r.height > 0
                && r.x.checked_add(r.width).is_some_and(|v| v <= frame.width())
                && r.y
                    .checked_add(r.height)
                    .is_some_and(|v| v <= frame.height()),
            "搜索区域已超出当前窗口"
        );
        cropped = image::imageops::crop_imm(frame, r.x, r.y, r.width, r.height).to_image();
        (&cropped, r.x, r.y)
    } else {
        (frame, 0, 0)
    };
    let mut hit = matcher.find(search, &mut check)?;
    if let Some(hit) = &mut hit {
        hit.x += ox;
        hit.y += oy;
    }
    Ok(hit)
}

// Keep the original recipient for every held key, even after a later mouse step.
// The guard releases in reverse order on cancellation, errors and unwinding.
struct HeldKeys {
    target: crate::window::BoundWindow,
    keys: Vec<(u16, crate::input::AutomaticReceiver)>,
}
impl HeldKeys {
    fn down(&mut self, receiver: crate::input::AutomaticReceiver, vk: u16) -> Result<()> {
        ensure!(
            !self.keys.iter().any(|(key, _)| *key == vk),
            "该按键已按住，请先添加松开事件"
        );
        receiver.down(&self.target, vk, false)?;
        self.keys.push((vk, receiver));
        Ok(())
    }
    fn up(&mut self, vk: u16) -> Result<()> {
        let index = self
            .keys
            .iter()
            .rposition(|(key, _)| *key == vk)
            .context("该按键尚未由当前任务按下")?;
        self.keys[index].1.up(&self.target, vk)?;
        self.keys.remove(index);
        Ok(())
    }
    fn release_all(&mut self) -> Result<()> {
        let mut first_error = None;
        for index in (0..self.keys.len()).rev() {
            let (vk, receiver) = self.keys[index];
            match receiver.up(&self.target, vk) {
                Ok(()) => {
                    self.keys.remove(index);
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}
impl Drop for HeldKeys {
    fn drop(&mut self) {
        if let Err(error) = self.release_all() {
            crate::logging::log_error("workflow_release", &error);
        }
    }
}

struct Control<'a> {
    commands: &'a Receiver<AppCommand>,
    binding: &'a Arc<WindowBinding>,
    snapshot: BindingSnapshot,
    pub exit: bool,
    stopped: bool,
    stop_all: bool,
    task_id: u64,
    pending: Vec<AppCommand>,
    last_identity: Instant,
}
impl Control<'_> {
    fn check(&mut self) -> Result<()> {
        loop {
            match self.commands.try_recv() {
                Ok(AppCommand::Exit) | Err(TryRecvError::Disconnected) => {
                    self.exit = true;
                    self.stopped = true;
                }
                Ok(AppCommand::Stop | AppCommand::StopWorkflow | AppCommand::ToggleWorkflow) => {
                    self.stopped = true;
                    self.stop_all = true;
                }
                Ok(AppCommand::StopTask(id) | AppCommand::ToggleTask(id)) if id == self.task_id => {
                    self.stopped = true
                }
                Ok(
                    command @ (AppCommand::StartTask(_)
                    | AppCommand::ToggleTask(_)
                    | AppCommand::StopTask(_)
                    | AppCommand::RunTaskOnce(_)
                    | AppCommand::StartWorkflow
                    | AppCommand::RunWorkflowStep(..)),
                ) => self.pending.push(command),
                Ok(AppCommand::BindingChanged) => ensure!(
                    self.binding.is_current(&self.snapshot),
                    "绑定目标已更改，任务已停止"
                ),
                Ok(
                    AppCommand::Start
                    | AppCommand::StartTaskShortcut(..)
                    | AppCommand::StopAutomatic
                    | AppCommand::ToggleRunning,
                ) => {}
                Err(TryRecvError::Empty) => break,
            }
            if self.stopped {
                break;
            }
        }
        ensure!(!self.stopped, "任务已停止");
        if self.last_identity.elapsed() >= Duration::from_millis(50) {
            self.last_identity = Instant::now();
            ensure!(
                self.binding.is_current(&self.snapshot),
                "绑定窗口已失效或更改"
            );
        }
        Ok(())
    }
    fn wait(&mut self, ms: u32) -> Result<()> {
        let until = Instant::now() + Duration::from_millis(u64::from(ms));
        loop {
            self.check()?;
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }
}

#[cfg(test)]
pub fn execute(
    workflow: &Workflow,
    commands: &Receiver<AppCommand>,
    binding: &Arc<WindowBinding>,
    snapshot: BindingSnapshot,
    output: &Arc<OutputGate>,
    status: &RwLock<String>,
) -> bool {
    execute_task(workflow, commands, binding, snapshot, output, status, 0).exit
}

pub struct Outcome {
    pub exit: bool,
    pub stopped: bool,
    pub stop_all: bool,
    pub pending: Vec<AppCommand>,
    pub result: std::result::Result<(), String>,
}
pub fn execute_task(
    workflow: &Workflow,
    commands: &Receiver<AppCommand>,
    binding: &Arc<WindowBinding>,
    snapshot: BindingSnapshot,
    output: &Arc<OutputGate>,
    status: &RwLock<String>,
    task_id: u64,
) -> Outcome {
    execute_with_capture(
        workflow,
        commands,
        binding,
        snapshot,
        output,
        status,
        task_id,
        |snapshot, check| platform::capture(binding, snapshot, check),
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_with_capture(
    workflow: &Workflow,
    commands: &Receiver<AppCommand>,
    binding: &Arc<WindowBinding>,
    snapshot: BindingSnapshot,
    output: &Arc<OutputGate>,
    status: &RwLock<String>,
    task_id: u64,
    mut capture: impl FnMut(&BindingSnapshot, &mut dyn FnMut() -> Result<()>) -> Result<RgbaImage>,
) -> Outcome {
    let start = Instant::now();
    let mut current_step = 0usize;
    let mut control = Control {
        commands,
        binding,
        snapshot,
        exit: false,
        stopped: false,
        stop_all: false,
        task_id,
        pending: Vec::new(),
        last_identity: Instant::now() - Duration::from_secs(1),
    };
    let result = (|| -> Result<()> {
        workflow.validate()?;
        workflow.validate_key_flow()?;
        // Validate and decode every template before issuing the first input; reuse on retry/click.
        let mut template_pixels = 0u64;
        let prepared = workflow
            .steps
            .iter()
            .map(|step| {
                control.check()?;
                if let Action::Find {
                    templates,
                    threshold,
                    ..
                }
                | Action::ImageClick {
                    templates,
                    threshold,
                    ..
                } = &step.action
                {
                    if step.enabled {
                        let templates = templates
                            .iter()
                            .map(|p| {
                                control.check()?;
                                let image = p.decode()?;
                                template_pixels +=
                                    u64::from(image.width()) * u64::from(image.height());
                                ensure!(
                                    template_pixels <= 2_000_000,
                                    "任务模板总像素超过 200 万，请减少模板"
                                );
                                vision::Template::new(&image)
                            })
                            .collect::<Result<Vec<_>>>()?;
                        return vision::Matcher::prepare(&templates, *threshold).map(Some);
                    }
                }
                Ok(None)
            })
            .collect::<Result<Vec<_>>>()?;
        scheduler::phase(task_id, "等待自动按键释放", None);
        let mut output_request = output.request_workflow();
        let _exclusive = loop {
            control.check()?;
            if let Some(lease) = output_request.try_begin() {
                break lease;
            }
            *status.write() = "任务编排：等待当前按键释放".into();
            control.wait(10)?;
        };
        let mut held_keys = HeldKeys {
            target: control.snapshot.target().clone(),
            keys: Vec::new(),
        };
        let mut clicked_recipient = None;
        let mut last_match: Option<(usize, (u32, u32))> = None;
        for (index, step) in workflow.steps.iter().enumerate().filter(|(_, s)| s.enabled) {
            current_step = index + 1;
            let _log_context = crate::logging::task_step(task_id, current_step);
            let step_started = Instant::now();
            control.check()?;
            *status.write() = format!("任务编排：第 {}/{} 步", index + 1, workflow.steps.len());
            let kind = match &step.action {
                Action::Keys { .. } | Action::KeySequence { .. } => "keyboard",
                Action::Mouse { .. } | Action::Click { .. } => "mouse",
                Action::Find { .. } => "image_find",
                Action::ImageClick { .. } => "image_click",
            };
            if let Some(view) = scheduler::RUNTIME.write().get_mut(&task_id) {
                view.step = index + 1;
                view.steps = workflow.steps.len();
                view.phase = match kind {
                    "keyboard" => "发送按键",
                    "mouse" => "移动并点击",
                    "image_find" => "寻找图像",
                    _ => "识图并点击",
                }
                .into();
                if let Action::KeySequence { keys, mode, .. } = &step.action {
                    let names = keys
                        .iter()
                        .take(4)
                        .map(|key| {
                            crate::hotkey::key_display_name(*key)
                                .trim_end_matches('键')
                                .to_owned()
                        })
                        .collect::<Vec<_>>()
                        .join(" + ");
                    view.phase = format!(
                        "{} {}{}",
                        match mode {
                            KeyMode::Tap => "点按",
                            KeyMode::Hold | KeyMode::Down => "按住",
                            KeyMode::Up => "松开",
                        },
                        names,
                        if keys.len() > 4 { " …" } else { "" }
                    );
                } else if let Action::Mouse { x, y, kind, .. } = &step.action {
                    view.phase = format!(
                        "{} ({x}, {y})",
                        if *kind == MouseKind::Move {
                            "移动"
                        } else {
                            "点击"
                        }
                    );
                }
                view.deadline = None;
                view.message = format!(
                    "第 {} 轮 · 第 {}/{} 步",
                    view.finished_rounds() + 1,
                    index + 1,
                    workflow.steps.len()
                );
            }
            crate::logging::log_event(
                "workflow_step",
                &format!(
                    "task_id={task_id} step={} kind={kind} event=started",
                    index + 1
                ),
            );
            match &step.action {
                Action::KeySequence {
                    keys,
                    interval_ms,
                    mode,
                    hold_ms,
                } => {
                    crate::logging::log_event(
                        "workflow_keyboard",
                        &format!("mode={mode:?} key_count={} interval_ms={interval_ms} hold_ms={hold_ms}", keys.len()),
                    );
                    last_match = None;
                    let receiver = match clicked_recipient {
                        Some(recipient) => crate::input::AutomaticReceiver::for_recipient(
                            control.snapshot.target(),
                            recipient,
                        )?,
                        None => crate::input::AutomaticReceiver::for_run(control.snapshot.target()),
                    };
                    for (position, &vk) in keys.iter().enumerate() {
                        control.check()?;
                        ensure!(binding.is_current(&control.snapshot), "绑定窗口已更改");
                        if *mode == KeyMode::Up {
                            held_keys.up(vk)?;
                        } else {
                            binding.with_current_target(&control.snapshot, |_| {
                                held_keys.down(receiver, vk)
                            })?;
                            if *mode == KeyMode::Tap {
                                control.wait(12)?;
                                held_keys.up(vk)?;
                            }
                        }
                        if *mode == KeyMode::Tap || position + 1 < keys.len() {
                            control.wait(*interval_ms)?;
                        }
                    }
                    if *mode == KeyMode::Hold {
                        scheduler::phase(
                            task_id,
                            "按住按键",
                            Some(Instant::now() + Duration::from_millis(u64::from(*hold_ms))),
                        );
                        control.wait(*hold_ms)?;
                        for &vk in keys.iter().rev() {
                            held_keys.up(vk)?;
                        }
                    }
                }
                Action::Keys {
                    value,
                    text,
                    interval_ms,
                } => {
                    last_match = None;
                    let receiver = match clicked_recipient {
                        Some(recipient) => crate::input::AutomaticReceiver::for_recipient(
                            control.snapshot.target(),
                            recipient,
                        )?,
                        None => crate::input::AutomaticReceiver::for_run(control.snapshot.target()),
                    };
                    if *text {
                        for unit in value.encode_utf16() {
                            control.check()?;
                            binding.with_current_target(&control.snapshot, |target| {
                                receiver.text(target, unit)
                            })?;
                            control.wait(*interval_ms)?;
                        }
                    } else {
                        for vk in parse_keys(value)? {
                            control.check()?;
                            binding.with_current_target(&control.snapshot, |target| {
                                receiver.down(target, vk, false)
                            })?;
                            let wait = control.wait(12);
                            let release = receiver.up(control.snapshot.target(), vk);
                            release?;
                            wait?;
                            control.wait(*interval_ms)?;
                        }
                    }
                }
                Action::Find {
                    templates: _,
                    threshold,
                    timeout_ms,
                    poll_ms,
                    region,
                }
                | Action::ImageClick {
                    templates: _,
                    threshold,
                    timeout_ms,
                    poll_ms,
                    region,
                    ..
                } => {
                    if let Action::ImageClick { click, .. } = &step.action {
                        let snap = control.snapshot.clone();
                        platform::prepare_image_click(binding, &snap, click, |ms| {
                            control.wait(ms)
                        })?;
                    }
                    // Posted keys may still be waiting for the target to repaint.
                    // GDI returns immediately; give the first frame a cancellable
                    // settling period without sending any input a second time.
                    scheduler::phase(
                        task_id,
                        "等待画面刷新",
                        Some(Instant::now() + Duration::from_millis(100)),
                    );
                    control.wait(100)?;
                    let deadline = Instant::now()
                        + Duration::from_millis(u64::from(if *timeout_ms == 0 {
                            5000
                        } else {
                            *timeout_ms
                        }));
                    scheduler::phase(task_id, "寻找图像", Some(deadline));
                    let mut frames = 0u32;
                    crate::logging::log_event("workflow_image", &format!(
                        "event=search_started templates={} threshold={threshold} timeout_ms={timeout_ms} poll_ms={poll_ms} region={region:?}", prepared[index].as_ref().unwrap().len()
                    ));
                    loop {
                        let snap = control.snapshot.clone();
                        let captured = capture(&snap, &mut || {
                            control.check()?;
                            if let Action::ImageClick { click, .. } = &step.action {
                                platform::ensure_image_foreground(&snap, click)?;
                            }
                            ensure!(Instant::now() <= deadline, "识图等待超时");
                            Ok(())
                        })
                        .context("识图截图阶段失败");
                        let frame = match captured {
                            Ok(frame) => frame,
                            Err(error) => {
                                control.check()?;
                                if *timeout_ms == 0 || Instant::now() >= deadline {
                                    return Err(error);
                                }
                                crate::logging::log_error("workflow_image_capture_retry", &error);
                                control.wait(
                                    (*poll_ms).min(
                                        deadline
                                            .saturating_duration_since(Instant::now())
                                            .as_millis()
                                            as u32,
                                    ),
                                )?;
                                continue;
                            }
                        };
                        frames += 1;
                        let hit =
                            locate(&frame, prepared[index].as_ref().unwrap(), *region, || {
                                control.check()?;
                                if let Action::ImageClick { click, .. } = &step.action {
                                    platform::ensure_image_foreground(&snap, click)?;
                                }
                                ensure!(Instant::now() <= deadline, "识图等待超时");
                                Ok(())
                            })
                            .context("图像匹配阶段失败")?;
                        if let Some(hit) = hit {
                            crate::logging::log_event("workflow_image", &format!(
                                "event=matched frames={frames} frame={}x{} score={:.5} center={:?} ambiguous={} elapsed_ms={}",
                                frame.width(), frame.height(), hit.score, hit.center(), hit.ambiguous, step_started.elapsed().as_millis()
                            ));
                            ensure!(
                                !hit.ambiguous,
                                "识图发现多个相似位置，请缩小搜索区域或换用更完整的模板"
                            );
                            if matches!(step.action, Action::ImageClick { .. }) {
                                control.check()?;
                                let snap = control.snapshot.clone();
                                ensure!(binding.is_current(&snap), "绑定窗口已更改");
                                let target = snap.target();
                                ensure!(
                                    platform::client_size(target)? == frame.dimensions(),
                                    "识图后窗口尺寸改变"
                                );
                                let (x, y) = hit.center();
                                let Action::ImageClick { click, .. } = &step.action else {
                                    unreachable!()
                                };
                                platform::ensure_image_foreground(&snap, click)?;
                                scheduler::phase(task_id, "已找到图像 · 准备点击", None);
                                let recipient = platform::mouse_image_bound(
                                    binding,
                                    &snap,
                                    x,
                                    y,
                                    MouseKind::LeftClick,
                                    click,
                                    |ms| control.wait(ms),
                                )
                                .context("识图命中后的鼠标点击阶段失败")?;
                                // Real input changes focus asynchronously. Resolve it when the
                                // next keyboard step starts, instead of caching the old focus.
                                clicked_recipient =
                                    (click.method != ClickMethod::Auto).then_some(recipient);
                            }
                            last_match = matches!(step.action, Action::Find { .. })
                                .then_some((index, frame.dimensions()));
                            *status.write() = format!(
                                "第 {} 步命中 {:.1}%，中心 {:?}",
                                index + 1,
                                hit.score * 100.0,
                                hit.center()
                            );
                            break;
                        }
                        crate::image_match::record_miss(&frame, true);
                        ensure!(
                            *timeout_ms != 0 && Instant::now() < deadline,
                            "识图未匹配，后续点击已停止"
                        );
                        control.wait(
                            (*poll_ms).min(
                                deadline
                                    .saturating_duration_since(Instant::now())
                                    .as_millis() as u32,
                            ),
                        )?;
                    }
                }
                Action::Click {
                    matched,
                    x,
                    y,
                    right,
                } => {
                    let mut expected_size = None;
                    let point = if *matched {
                        let (found, size) = last_match.take().context("没有可点击的识图结果")?;
                        let Action::Find {
                            templates: _,
                            region,
                            ..
                        } = &workflow.steps[found].action
                        else {
                            bail!("识图步骤无效")
                        };
                        let snap = control.snapshot.clone();
                        platform::prepare_image_click(
                            binding,
                            &snap,
                            &ClickOptions::default(),
                            |ms| control.wait(ms),
                        )?;
                        let deadline = Instant::now() + Duration::from_secs(5);
                        let frame = capture(&snap, &mut || {
                            control.check()?;
                            platform::ensure_image_foreground(&snap, &ClickOptions::default())?;
                            ensure!(Instant::now() <= deadline, "点击复核超时，请缩小搜索区域");
                            Ok(())
                        })
                        .context("点击复核截图阶段失败")?;
                        ensure!(frame.dimensions() == size, "窗口尺寸已变化，请重新识图");
                        expected_size = Some(size);
                        let hit =
                            locate(&frame, prepared[found].as_ref().unwrap(), *region, || {
                                control.check()?;
                                platform::ensure_image_foreground(&snap, &ClickOptions::default())?;
                                ensure!(Instant::now() <= deadline, "点击复核超时，请缩小搜索区域");
                                Ok(())
                            })?
                            .context("点击前复核未匹配，已停止")?;
                        ensure!(!hit.ambiguous, "点击前复核有多个目标，已停止");
                        hit.center()
                    } else {
                        (*x, *y)
                    };
                    last_match = None;
                    control.check()?;
                    let snap = control.snapshot.clone();
                    ensure!(binding.is_current(&snap), "绑定窗口已更改");
                    let target = snap.target();
                    if let Some(size) = expected_size {
                        ensure!(
                            platform::client_size(target)? == size,
                            "点击前窗口尺寸改变，已停止"
                        );
                    }
                    let kind = if *right {
                        MouseKind::RightClick
                    } else {
                        MouseKind::LeftClick
                    };
                    let options = ClickOptions::default();
                    let result = if *matched {
                        platform::mouse_image_bound(
                            binding,
                            &snap,
                            point.0,
                            point.1,
                            kind,
                            &options,
                            |ms| control.wait(ms),
                        )
                    } else {
                        platform::mouse_bound(
                            binding,
                            &snap,
                            point.0,
                            point.1,
                            kind,
                            &options,
                            |ms| control.wait(ms),
                        )
                    };
                    result.context("鼠标点击阶段失败")?;
                    clicked_recipient = None;
                }
                Action::Mouse { x, y, kind, click } => {
                    last_match = None;
                    control.check()?;
                    let snap = control.snapshot.clone();
                    ensure!(binding.is_current(&snap), "绑定窗口已更改");
                    let recipient =
                        platform::mouse_bound(binding, &snap, *x, *y, *kind, click, |ms| {
                            control.wait(ms)
                        })
                        .context("鼠标事件阶段失败")?;
                    if *kind != MouseKind::Move {
                        clicked_recipient =
                            (click.method != ClickMethod::Auto).then_some(recipient);
                    }
                }
            }
            if step.delay_ms > 0 {
                scheduler::phase(
                    task_id,
                    "步骤完成 · 等待下一步",
                    Some(Instant::now() + Duration::from_millis(u64::from(step.delay_ms))),
                );
            }
            control.wait(step.delay_ms)?;
            crate::logging::log_event(
                "workflow_step",
                &format!(
                    "task_id={task_id} step={} kind={kind} event=completed elapsed_ms={}",
                    index + 1,
                    step_started.elapsed().as_millis()
                ),
            );
        }
        held_keys.release_all()?;
        Ok(())
    })();
    *status.write() = match &result {
        Ok(()) => format!(
            "任务编排已完成 · {} 步 · {:.0} ms",
            workflow.steps.iter().filter(|s| s.enabled).count(),
            start.elapsed().as_secs_f64() * 1000.0
        ),
        Err(e) => {
            let _log_context = crate::logging::task_step(task_id, current_step);
            crate::logging::log_error(
                "workflow_task",
                &format!("task_id={task_id} step={current_step} error={e:#}"),
            );
            format!("当前轮中断：{e:#}")
        }
    };
    Outcome {
        exit: control.exit,
        stopped: control.stopped,
        stop_all: control.stop_all,
        pending: control.pending,
        result: result.map_err(|e| format!("{e:#}")),
    }
}
