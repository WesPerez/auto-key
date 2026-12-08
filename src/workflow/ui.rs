use super::*;
use crate::key_capture::WindowKeyCapture;
use egui::{Color32, Context as EguiContext, TextureHandle};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

// egui-winit consumes Ctrl+V when the clipboard has no text. Observe the native
// shortcut only while our image box owns focus; never register a global hotkey.
static PASTE_FOCUSED: AtomicBool = AtomicBool::new(false);
static PASTE_REQUEST: AtomicU64 = AtomicU64::new(0);
pub fn native_message(msg: &windows::Win32::UI::WindowsAndMessaging::MSG) {
    if PASTE_FOCUSED.load(Ordering::Acquire) && clipboard::native_paste(msg) {
        PASTE_REQUEST.fetch_add(1, Ordering::AcqRel);
    }
}

enum JobResult {
    Picture(Picture),
    Point(i32, i32),
    Match(String),
}
struct Job {
    receiver: Receiver<Result<JobResult, String>>,
    cancel: Arc<AtomicBool>,
    generation: u64,
    started: Instant,
    point: bool,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
struct TaskDraft {
    task: Task,
    original: Option<u64>,
}
struct StepDraft {
    step: Step,
    index: Option<usize>,
    generation: u64,
}
#[derive(Default)]
pub struct Editor {
    task: Option<u64>,
    selected: usize,
    draft: Option<TaskDraft>,
    step: Option<StepDraft>,
    choosing: bool,
    job: Option<Job>,
    generation: u64,
    delete_task: Option<u64>,
    pub message: String,
    thumbs: Vec<(Arc<Vec<u8>>, TextureHandle)>,
    paste_epoch: u64,
    key_capture: Option<WindowKeyCapture>,
    capture_index: Option<usize>,
    #[cfg(test)]
    paste_fixture: Option<Picture>,
}
impl Drop for Editor {
    fn drop(&mut self) {
        self.cancel_key_capture();
        PASTE_FOCUSED.store(false, Ordering::Release);
    }
}
impl Editor {
    // The top-level run button cannot execute a half-edited task.
    pub fn busy(&self) -> bool {
        self.draft.is_some() || self.job.is_some()
    }
    pub fn suspend(&mut self) {
        self.cancel_key_capture();
        self.job = None;
        self.paste_epoch = PASTE_REQUEST.load(Ordering::Acquire);
        PASTE_FOCUSED.store(false, Ordering::Release);
    }
    fn open_task(&mut self, task: Task, original: Option<u64>) {
        self.selected = 0;
        self.message.clear();
        self.draft = Some(TaskDraft { task, original });
    }
    fn open_step(&mut self, step: Step, index: Option<usize>) {
        // task_dialog may have temporarily taken the draft. Cancel the recorder
        // itself before changing editor owners or their generation tags.
        if let Some(capture) = &self.key_capture {
            capture.cancel();
        }
        self.generation = self.generation.wrapping_add(1);
        self.step = Some(StepDraft {
            step,
            index,
            generation: self.generation,
        });
        self.choosing = false;
        self.message.clear();
        self.thumbs.clear();
    }
    fn close_step(&mut self) {
        self.cancel_key_capture();
        self.job = None;
        self.step = None;
        self.thumbs.clear();
        self.message.clear();
        PASTE_FOCUSED.store(false, Ordering::Release);
    }
    fn capture_tag(&self) -> u64 {
        0x5746_4B45_0000_0000 | (self.generation & 0xFFFF_FFFF)
    }
    fn cancel_key_capture(&mut self) {
        if let Some(capture) = &self.key_capture {
            capture.cancel_external(self.capture_tag());
            if let Some(draft) = &self.draft {
                capture.cancel_external(draft.task.id ^ 0x53484f5254435554);
            }
        }
        self.capture_index = None;
    }
    fn job(
        &mut self,
        ctx: &EguiContext,
        task: u64,
        point: bool,
        run: impl FnOnce(Arc<AtomicBool>) -> Result<JobResult> + Send + 'static,
    ) {
        if self.job.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let context = ctx.clone();
        let step_number = self
            .step
            .as_ref()
            .and_then(|s| s.index)
            .map_or(0, |i| i + 1);
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("task-editor".into())
            .spawn(move || {
                let _log_context = crate::logging::task_step(task, step_number);
                let result = run(worker_cancel);
                if let Err(error) = &result {
                    crate::logging::log_error(
                        "workflow_editor",
                        &format!("event=operation_failed coordinate_read={point} error={error:#}"),
                    );
                }
                let _ = tx.send(result.map_err(|e| format!("{e:#}")));
                context.request_repaint();
            }) {
            Ok(_) => {
                self.job = Some(Job {
                    receiver: rx,
                    cancel,
                    generation: self.generation,
                    started: Instant::now(),
                    point,
                });
                self.message = if point {
                    "3 秒后读取鼠标位置，请移到绑定窗口内".into()
                } else {
                    "处理中…".into()
                };
            }
            Err(e) => self.message = e.to_string(),
        }
    }
    fn poll(&mut self) {
        let result = self.job.as_ref().and_then(|j| match j.receiver.try_recv() {
            Ok(r) => Some(r),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("操作线程已停止".into())),
            Err(mpsc::TryRecvError::Empty) => None,
        });
        let Some(result) = result else {
            return;
        };
        let job = self.job.take().unwrap();
        let applied = (|| -> Result<()> {
            let result = result.map_err(anyhow::Error::msg)?;
            let draft = self
                .step
                .as_mut()
                .filter(|s| s.generation == job.generation)
                .context("原步骤已关闭")?;
            match result {
                JobResult::Picture(picture) => {
                    let Action::ImageClick { templates, .. } = &mut draft.step.action else {
                        bail!("原步骤类型已改变")
                    };
                    ensure!(templates.len() < 8, "最多 8 张候选图");
                    templates.push(picture);
                    self.thumbs.clear();
                    self.message = "图片已粘贴，确认步骤后保存。".into();
                }
                JobResult::Point(x, y) => {
                    let Action::Mouse { x: px, y: py, .. } = &mut draft.step.action else {
                        bail!("原步骤类型已改变")
                    };
                    *px = x;
                    *py = y;
                    self.message = format!("已记录坐标 ({x}, {y})，未执行鼠标动作。");
                }
                JobResult::Match(message) => self.message = message,
            }
            Ok(())
        })();
        if let Err(e) = applied {
            self.message = e.to_string();
        }
    }
    fn paste(&mut self, ctx: &EguiContext, task: u64) {
        #[cfg(test)]
        {
            let picture = self.paste_fixture.take();
            self.job(ctx, task, false, move |_| {
                Ok(JobResult::Picture(picture.context("测试未提供图片")?))
            });
        }
        #[cfg(not(test))]
        self.job(ctx, task, false, |cancel| {
            ensure!(!cancel.load(Ordering::Acquire), "已取消");
            Ok(JobResult::Picture(Picture::from_image(
                "粘贴图片".into(),
                &clipboard::read()?,
            )?))
        });
    }
    #[cfg(test)]
    pub(crate) fn inject_paste(&mut self, picture: Picture) {
        self.paste_fixture = Some(picture);
    }

    #[cfg(test)]
    pub(crate) fn inject_key(&mut self, index: usize, key: u16) {
        self.capture_index = Some(index);
        self.key_capture
            .as_ref()
            .expect("key recorder attached")
            .inject_external_result(self.capture_tag(), key);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ctx: &EguiContext,
        book: &mut TaskBook,
        binding: &Arc<WindowBinding>,
        running: bool,
        _profile: &str,
        commands: &mpsc::Sender<AppCommand>,
        key_capture: &WindowKeyCapture,
    ) {
        self.key_capture = Some(key_capture.clone());
        self.poll();
        PASTE_FOCUSED.store(false, Ordering::Release);
        let runtime = scheduler::RUNTIME.read().clone();
        let can_start = true;
        let modal = self.draft.is_some() || self.delete_task.is_some();
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(246, 248, 252))
                    .inner_margin(16.0),
            )
            .show(ctx, |ui| {
                ui.add_enabled_ui(!modal, |ui| {
                    ui.horizontal(|ui| {
                        ui.heading(
                            egui::RichText::new("任务列表")
                                .size(21.0)
                                .color(Color32::from_rgb(36, 49, 71)),
                        );
                        ui.label(format!("{} 个任务", book.tasks.len()));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    book.tasks.len() < 32,
                                    egui::Button::new("＋ 新建任务"),
                                )
                                .clicked()
                            {
                                self.open_task(
                                    Task {
                                        name: format!("任务 {}", book.tasks.len() + 1),
                                        ..Default::default()
                                    },
                                    None,
                                );
                            }
                            if ui
                                .add_enabled(
                                    can_start && book.tasks.iter().any(|t| t.enabled),
                                    egui::Button::new("运行勾选任务"),
                                )
                                .clicked()
                            {
                                let _ = commands.send(AppCommand::StartWorkflow);
                            }
                        });
                    });
                    ui.label(
                        egui::RichText::new(
                            "独立任务库 · 不随 Ctrl+Z 切换。双击查看步骤，快捷键独立启停。",
                        )
                        .color(Color32::from_rgb(109, 120, 138)),
                    );
                    ui.separator();
                    let migration = super::store::migration_note();
                    if !migration.is_empty() {
                        ui.colored_label(Color32::from_rgb(180, 106, 40), migration);
                    }
                    egui::ScrollArea::vertical()
                        .id_salt("tasks")
                        .show(ui, |ui| {
                            if book.tasks.is_empty() {
                                ui.add_space(48.0);
                                ui.vertical_centered(|ui| {
                                    ui.heading("创建你的第一个任务");
                                    ui.label("按顺序添加键盘、鼠标或识图点击步骤。");
                                });
                            }
                            for task in &mut book.tasks {
                                let view = runtime.get(&task.id);
                                let active = view.is_some_and(|s| s.active);
                                ui.push_id(task.id, |ui| {
                                    egui::Frame::none()
                                        .fill(if self.task == Some(task.id) {
                                            Color32::from_rgb(234, 243, 255)
                                        } else {
                                            Color32::WHITE
                                        })
                                        .stroke(egui::Stroke::new(
                                            1.0,
                                            Color32::from_rgb(226, 231, 238),
                                        ))
                                        .rounding(10.0)
                                        .inner_margin(14.0)
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.add_enabled(
                                                    !active,
                                                    egui::Checkbox::new(&mut task.enabled, ""),
                                                );
                                                let response = ui.add(
                                                    egui::Button::new(
                                                        egui::RichText::new(&task.name)
                                                            .strong()
                                                            .size(16.0),
                                                    )
                                                    .frame(false),
                                                );
                                                if response.clicked() {
                                                    self.task = Some(task.id);
                                                }
                                                if response.double_clicked() {
                                                    self.open_task(task.clone(), Some(task.id));
                                                }
                                                response.context_menu(|ui| {
                                                    if ui.button("查看 / 编辑步骤").clicked()
                                                    {
                                                        self.open_task(task.clone(), Some(task.id));
                                                        ui.close_menu();
                                                    }
                                                    if ui
                                                        .add_enabled(
                                                            !active,
                                                            egui::Button::new("删除任务"),
                                                        )
                                                        .clicked()
                                                    {
                                                        self.delete_task = Some(task.id);
                                                        ui.close_menu();
                                                    }
                                                });
                                                if ui
                                                    .small_button(
                                                        task.shortcut.map_or(
                                                            "设置快捷键".into(),
                                                            |key| key.label(),
                                                        ),
                                                    )
                                                    .on_hover_text("打开任务设置，录制独立快捷键")
                                                    .clicked()
                                                {
                                                    self.open_task(task.clone(), Some(task.id));
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if ui.button("查看步骤").clicked() {
                                                            self.open_task(
                                                                task.clone(),
                                                                Some(task.id),
                                                            );
                                                        }
                                                        if active {
                                                            if ui.button("停止").clicked() {
                                                                let _ = commands.send(
                                                                    AppCommand::StopTask(task.id),
                                                                );
                                                            }
                                                        } else if ui
                                                            .add_enabled(
                                                                can_start,
                                                                egui::Button::new(
                                                                    if task.repeat_count == 0 {
                                                                        "开始循环"
                                                                    } else {
                                                                        "运行任务"
                                                                    },
                                                                ),
                                                            )
                                                            .clicked()
                                                        {
                                                            let _ = commands.send(
                                                                AppCommand::StartTask(task.id),
                                                            );
                                                        }
                                                    },
                                                );
                                            });
                                            ui.label(format!(
                                                "{} 个步骤  ·  {}  ·  启动延迟 {:.2} 秒",
                                                task.steps.len(),
                                                schedule_summary(task),
                                                task.start_delay_ms as f64 / 1000.0
                                            ));
                                            if let Some(error) =
                                                shortcut::ERRORS.read().get(&task.id)
                                            {
                                                ui.colored_label(
                                                    Color32::from_rgb(190, 60, 60),
                                                    error,
                                                );
                                            }
                                            if let Some(view) = view {
                                                ui.colored_label(
                                                    if active {
                                                        Color32::from_rgb(24, 96, 174)
                                                    } else {
                                                        Color32::from_rgb(100, 110, 124)
                                                    },
                                                    format!(
                                                        "{}  ·  {}",
                                                        view.activity(Instant::now()),
                                                        view.progress()
                                                    ),
                                                );
                                            }
                                        });
                                    ui.add_space(8.0);
                                });
                            }
                        });
                });
            });
        if self.draft.is_some() {
            self.task_dialog(ctx, book, binding, running, "", &runtime);
        }
        if let Some(id) = self.delete_task {
            let mut remove = false;
            let mut cancel = false;
            egui::Window::new("删除任务")
                .id(egui::Id::new("delete-task"))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("确认删除此任务及其步骤？");
                    ui.horizontal(|ui| {
                        remove = ui.button("确认删除").clicked();
                        cancel = ui.button("取消").clicked();
                    });
                });
            if remove {
                // A hotkey may have started this task after the dialog opened.
                // Cancel the scheduler's snapshot as well as deleting the row.
                let _ = commands.send(AppCommand::StopTask(id));
                book.tasks.retain(|t| t.id != id);
                scheduler::RUNTIME.write().remove(&id);
                self.delete_task = None;
            } else if cancel {
                self.delete_task = None;
            }
        }
    }
    fn task_dialog(
        &mut self,
        ctx: &EguiContext,
        book: &mut TaskBook,
        binding: &Arc<WindowBinding>,
        running: bool,
        _profile: &str,
        runtime: &std::collections::BTreeMap<u64, scheduler::TaskStatus>,
    ) {
        if self.choosing {
            self.type_dialog(ctx);
            return;
        }
        if self.step.is_some() {
            self.step_dialog(ctx, binding, running);
            return;
        }
        let mut draft = self.draft.take().unwrap();
        let active = runtime.get(&draft.task.id).is_some_and(|s| s.active);
        let mut save = false;
        let mut close = false;
        let mut open = true;
        let title = if draft.original.is_some() {
            "编辑任务"
        } else {
            "新建任务"
        };
        egui::Window::new(title)
            .id(egui::Id::new("task-editor"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(760.0)
            .max_width((ctx.screen_rect().width() - 40.0).max(500.0))
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.add_enabled_ui(!active, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("任务名称");
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.task.name).desired_width(330.0),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("独立快捷键");
                        let tag = draft.task.id ^ 0x53484f5254435554;
                        if let Some(capture) = &self.key_capture {
                            if let Some(key) = capture.take_shortcut(tag) {
                                if key.key != 0x1b {
                                    match key.validate() {
                                        Ok(()) => {
                                            draft.task.shortcut = Some(key);
                                            self.message.clear();
                                        }
                                        Err(e) => self.message = e.to_string(),
                                    }
                                }
                            }
                            let armed = capture.external_active(tag);
                            if ui
                                .button(if armed {
                                    "请按快捷键…".into()
                                } else {
                                    draft.task.shortcut.map_or("点击录制".into(), |k| k.label())
                                })
                                .clicked()
                            {
                                capture.arm_shortcut(tag);
                            }
                            if ui.small_button("清除").clicked() {
                                capture.cancel_external(tag);
                                draft.task.shortcut = None;
                            }
                        }
                        ui.small("再次按下停止此任务");
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.label("运行方式");
                        let mut mode = if draft.task.repeat_count == 1 {
                            0
                        } else if draft.task.repeat_count == 0 {
                            2
                        } else {
                            1
                        };
                        let before = mode;
                        ui.selectable_value(&mut mode, 0, "仅一次");
                        ui.selectable_value(&mut mode, 1, "指定次数");
                        ui.selectable_value(&mut mode, 2, "持续循环");
                        if mode != before {
                            draft.task.repeat_count = match mode {
                                0 => 1,
                                1 => 2,
                                _ => 0,
                            };
                        }
                        if mode == 1 {
                            crate::gui::normal_numeric_cursor(ui.add(
                                egui::DragValue::new(&mut draft.task.repeat_count)
                                    .range(2..=1_000_000)
                                    .suffix(" 次"),
                            ));
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.label("启动延迟");
                        seconds(ui, &mut draft.task.start_delay_ms, 0.0..=86400.0);
                        if draft.task.repeat_count != 1 {
                            ui.label("每轮完成后间隔");
                            seconds(ui, &mut draft.task.interval_ms, 0.1..=86400.0);
                        }
                    });
                });
                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.heading("执行步骤");
                    ui.label("从上到下执行");
                    if ui
                        .add_enabled(
                            !active && draft.task.steps.len() < 100,
                            egui::Button::new("＋ 添加步骤"),
                        )
                        .clicked()
                    {
                        self.choosing = true;
                    }
                });
                if active {
                    ui.label("任务正在运行，可以查看；停止后才能编辑。");
                }
                let max_height = (ctx.screen_rect().height() - 365.0).clamp(70.0, 480.0);
                let mut edit = None;
                let mut operation = None;
                egui::ScrollArea::vertical()
                    .id_salt("step-lines")
                    .max_height(max_height)
                    .show(ui, |ui| {
                        if draft.task.steps.is_empty() {
                            ui.add_space(20.0);
                            ui.label("还没有步骤。点击添加步骤，选择类型并确认。");
                            ui.add_space(20.0);
                        }
                        for (index, step) in draft.task.steps.iter_mut().enumerate() {
                            ui.push_id(index, |ui| {
                                egui::Frame::none()
                                    .fill(if self.selected == index {
                                        Color32::from_rgb(236, 244, 255)
                                    } else {
                                        Color32::from_rgb(248, 250, 252)
                                    })
                                    .stroke(egui::Stroke::new(1.0,if self.selected==index{Color32::from_rgb(167,196,237)}else{Color32::from_rgb(226,232,241)}))
                                    .rounding(8.0)
                                    .inner_margin(10.0)
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.add_enabled(
                                                !active,
                                                egui::Checkbox::new(&mut step.enabled, ""),
                                            );
                                            ui.label(
                                                egui::RichText::new(format!("{:02}", index + 1))
                                                    .monospace()
                                                    .color(Color32::from_rgb(91, 111, 137)),
                                            );
                                            let tint = match step.action {Action::KeySequence{..}|Action::Keys{..}=>Color32::from_rgb(64,106,178), Action::Mouse{..}|Action::Click{..}=>Color32::from_rgb(36,139,120), _=>Color32::from_rgb(133,91,181)};
                                            let response = ui.vertical(|ui| {
                                                ui.label(egui::RichText::new(action_name(&step.action)).strong().size(13.0).color(tint));
                                                ui.add(egui::Label::new(egui::RichText::new(action_summary(&step.action)).size(12.0).color(Color32::from_rgb(104,116,135))).truncate().sense(egui::Sense::click()))
                                            }).inner;
                                            if response.clicked() {
                                                self.selected = index;
                                            }
                                            if response.double_clicked() && !active {
                                                edit = Some(index);
                                            }
                                            response.context_menu(|ui| {
                                                if ui
                                                    .add_enabled(
                                                        !active,
                                                        egui::Button::new("编辑步骤"),
                                                    )
                                                    .clicked()
                                                {
                                                    edit = Some(index);
                                                    ui.close_menu();
                                                }
                                                for (label, op) in [
                                                    ("上移", -1),
                                                    ("下移", 1),
                                                    ("复制", 2),
                                                    ("删除步骤", 3),
                                                ] {
                                                    if ui
                                                        .add_enabled(
                                                            !active,
                                                            egui::Button::new(label),
                                                        )
                                                        .clicked()
                                                    {
                                                        operation = Some((index, op));
                                                        ui.close_menu();
                                                    }
                                                }
                                            });
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui
                                                        .add_enabled(
                                                            !active,
                                                            egui::Button::new("编辑"),
                                                        )
                                                        .clicked()
                                                    {
                                                        edit = Some(index);
                                                    }
                                                    ui.small(format!(
                                                        "等待 {:.2}s",
                                                        step.delay_ms as f64 / 1000.0
                                                    ));
                                                },
                                            );
                                        });
                                    });
                                ui.add_space(4.0);
                            });
                        }
                    });
                ui.add_enabled_ui(!active, |ui| {
                    ui.horizontal(|ui| {
                        let count = draft.task.steps.len();
                        if ui
                            .add_enabled(self.selected > 0 && count > 0, egui::Button::new("上移"))
                            .clicked()
                        {
                            operation = Some((self.selected, -1));
                        }
                        if ui
                            .add_enabled(self.selected + 1 < count, egui::Button::new("下移"))
                            .clicked()
                        {
                            operation = Some((self.selected, 1));
                        }
                        if ui
                            .add_enabled(count > 0, egui::Button::new("删除步骤"))
                            .clicked()
                        {
                            operation = Some((self.selected, 3));
                        }
                        ui.small("双击编辑 · Insert 添加 · Ctrl+↑/↓ 排序");
                    });
                    if !ctx.wants_keyboard_input() {
                        if ui.input(|i| i.key_pressed(egui::Key::Insert)) {
                            self.choosing = true;
                        }
                        if ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::ArrowUp)) {
                            operation = Some((self.selected, -1));
                        }
                        if ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::ArrowDown)) {
                            operation = Some((self.selected, 1));
                        }
                    }
                });
                if let Some(index) = edit {
                    self.open_step(draft.task.steps[index].clone(), Some(index));
                }
                if let Some((index, op)) = operation {
                    let count = draft.task.steps.len();
                    if index < count {
                        match op {
                            -1 if index > 0 => {
                                draft.task.steps.swap(index, index - 1);
                                self.selected = index - 1;
                            }
                            1 if index + 1 < count => {
                                draft.task.steps.swap(index, index + 1);
                                self.selected = index + 1;
                            }
                            2 if count < 100 => {
                                draft
                                    .task
                                    .steps
                                    .insert(index + 1, draft.task.steps[index].clone());
                                self.selected = index + 1;
                            }
                            3 => {
                                draft.task.steps.remove(index);
                                self.selected = index.saturating_sub(1);
                            }
                            _ => {}
                        }
                    }
                }
                ui.separator();
                if !self.message.is_empty() {
                    ui.colored_label(Color32::from_rgb(164, 62, 38), &self.message);
                }
                ui.horizontal(|ui| {
                    save = ui
                        .add_enabled(!active, egui::Button::new("保存任务"))
                        .clicked();
                    close = ui.button(if active { "关闭" } else { "取消" }).clicked();
                });
            });
        if !open || close {
            if let Some(capture) = &self.key_capture {
                capture.cancel_external(draft.task.id ^ 0x53484f5254435554);
            }
            self.draft = None;
            self.choosing = false;
            self.close_step();
            return;
        }
        if save {
            let mut candidate = book.clone();
            candidate.tasks.retain(|t| Some(t.id) != draft.original);
            candidate.tasks.push(draft.task.clone());
            match shortcut::validate(&candidate).and_then(|_| validate_task(&draft.task)) {
                Ok(()) => {
                    if let Some(c) = &self.key_capture {
                        c.cancel_external(draft.task.id ^ 0x53484f5254435554);
                    }
                    self.task = Some(draft.task.id);
                    if let Some(id) = draft.original {
                        if let Some(task) = book.tasks.iter_mut().find(|t| t.id == id) {
                            *task = draft.task;
                        }
                    } else {
                        book.tasks.push(draft.task);
                    }
                    self.message.clear();
                    return;
                }
                Err(e) => self.message = e.to_string(),
            }
        }
        self.draft = Some(draft);
        if self.choosing {
            self.type_dialog(ctx);
        }
    }
    fn type_dialog(&mut self, ctx: &EguiContext) {
        let mut open = true;
        let mut action = None;
        egui::Window::new("选择步骤类型")
            .id(egui::Id::new("step-kind"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(320.0);
                for (name, hint, value) in [
                    (
                        "键盘事件",
                        "录制实际按键，按顺序发送",
                        Action::KeySequence {
                            keys: Vec::new(),
                            interval_ms: 10,
                            mode: KeyMode::Tap,
                            hold_ms: default_key_hold_ms(),
                        },
                    ),
                    (
                        "鼠标事件",
                        "点击坐标或移动到指定位置",
                        Action::Mouse {
                            x: 0,
                            y: 0,
                            kind: MouseKind::LeftClick,
                            click: ClickOptions::default(),
                        },
                    ),
                    (
                        "识图点击",
                        "粘贴图片，匹配后点击中心",
                        Action::ImageClick {
                            templates: vec![],
                            threshold: 900,
                            timeout_ms: 3000,
                            poll_ms: 150,
                            region: None,
                            click: ClickOptions::default(),
                        },
                    ),
                ] {
                    if ui
                        .add_sized([320.0, 48.0], egui::Button::new(format!("{name}\n{hint}")))
                        .clicked()
                    {
                        action = Some(value);
                    }
                    ui.add_space(5.0);
                }
            });
        if !open {
            self.choosing = false;
        }
        if let Some(action) = action {
            self.open_step(Step::new(action), None);
        }
    }
    fn step_dialog(&mut self, ctx: &EguiContext, binding: &Arc<WindowBinding>, running: bool) {
        let mut draft = self.step.take().unwrap();
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        let task = self.draft.as_ref().unwrap().task.id;
        let title = format!(
            "{} · {}",
            if draft.index.is_some() {
                "编辑步骤"
            } else {
                "添加步骤"
            },
            action_name(&draft.step.action)
        );
        egui::Window::new(title)
            .id(egui::Id::new("step-editor"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(540.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("step-fields")
                    .max_height((ctx.screen_rect().height() - 200.0).max(150.0))
                    .show(ui, |ui| {
                        ui.add_enabled_ui(self.job.is_none(), |ui| {
                            self.event(ui, ctx, task, &mut draft.step, binding, !running);
                            ui.separator();
                            ui.horizontal(|ui| {
                                ui.label("完成此步骤后等待");
                                seconds(ui, &mut draft.step.delay_ms, 0.0..=60.0);
                            });
                        });
                    });
                if !self.message.is_empty() {
                    ui.label(&self.message);
                }
                if let Some(job) = &self.job {
                    if job.point {
                        ui.label(format!(
                            "倒计时 {:.1} 秒",
                            3.0 - job.started.elapsed().as_secs_f64().min(3.0)
                        ));
                        ctx.request_repaint_after(Duration::from_millis(100));
                    }
                    if ui.button("取消当前操作").clicked() {
                        self.job = None;
                        self.message = "已取消操作".into();
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    save = ui
                        .add_enabled(
                            self.job.is_none()
                                && !self.key_capture.as_ref().is_some_and(|capture| {
                                    capture.external_active(self.capture_tag())
                                }),
                            egui::Button::new("确认步骤"),
                        )
                        .clicked();
                    cancel = ui.button("取消").clicked();
                });
            });
        if !open || cancel {
            self.close_step();
            return;
        }
        if save {
            match validate_step(&draft.step) {
                Ok(()) => {
                    let steps = &mut self.draft.as_mut().unwrap().task.steps;
                    if let Some(index) = draft.index {
                        steps[index] = draft.step;
                        self.selected = index;
                    } else {
                        self.selected = steps.len();
                        steps.push(draft.step);
                    }
                    self.close_step();
                    return;
                }
                Err(e) => self.message = e.to_string(),
            }
        }
        self.step = Some(draft);
    }
    #[allow(clippy::too_many_arguments)]
    fn event(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &EguiContext,
        task: u64,
        step: &mut Step,
        binding: &Arc<WindowBinding>,
        can_verify: bool,
    ) {
        let mut replace_action = None;
        match &mut step.action {
            Action::KeySequence {
                keys,
                interval_ms,
                mode,
                hold_ms,
            } => {
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(mode, KeyMode::Tap, "按一下");
                    ui.selectable_value(mode, KeyMode::Hold, "按住后松开");
                    ui.selectable_value(mode, KeyMode::Down, "按下不松开");
                    ui.selectable_value(mode, KeyMode::Up, "松开");
                });
                if *mode == KeyMode::Hold {
                    ui.horizontal(|ui| {
                        ui.label("按住时间");
                        seconds(ui, hold_ms, 0.0..=60.0);
                    });
                }
                if *mode == KeyMode::Down {
                    ui.small("保持按下直到后续松开步骤；任务结束或停止时会自动释放。");
                }
                self.recorded_keys(ui, keys);
                ui.horizontal(|ui| {
                    ui.label("按键间隔");
                    seconds(ui, interval_ms, 0.0..=5.0);
                });
            }
            Action::Keys {
                value,
                text,
                interval_ms,
            } => {
                ui.label(if *text {
                    "旧版文字输入"
                } else {
                    "旧版按键表达式"
                });
                ui.small("保留此步骤原有行为。新建键盘事件使用实际按键录制。");
                ui.add(
                    egui::TextEdit::multiline(value)
                        .desired_rows(2)
                        .desired_width(f32::INFINITY),
                );
                ui.small(if *text {
                    "输入到绑定应用的文本控件。"
                } else {
                    "空格分隔：A B ENTER F1 LEFT"
                });
                ui.horizontal(|ui| {
                    ui.label("输入间隔");
                    seconds(ui, interval_ms, 0.0..=5.0);
                });
                if ui.button("清空内容并改为按键录制").clicked() {
                    replace_action = Some(Action::KeySequence {
                        keys: Vec::new(),
                        interval_ms: *interval_ms,
                        mode: KeyMode::Tap,
                        hold_ms: default_key_hold_ms(),
                    });
                }
            }
            Action::Mouse { x, y, kind, click } => {
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(kind, MouseKind::LeftClick, "左键点击");
                    ui.selectable_value(kind, MouseKind::RightClick, "右键点击");
                    ui.selectable_value(kind, MouseKind::Move, "移动到此处");
                });
                ui.horizontal(|ui| {
                    ui.label("X");
                    crate::gui::normal_numeric_cursor(
                        ui.add(egui::DragValue::new(x).range(0..=32767)),
                    );
                    ui.label("Y");
                    crate::gui::normal_numeric_cursor(
                        ui.add(egui::DragValue::new(y).range(0..=32767)),
                    );
                });
                if ui.button("3 秒后获取鼠标坐标").clicked() {
                    let binding = binding.clone();
                    self.job(ctx, task, true, move |cancel| {
                        let snapshot = binding.snapshot().context("请先绑定窗口")?;
                        let until = Instant::now() + Duration::from_secs(3);
                        while Instant::now() < until {
                            ensure!(!cancel.load(Ordering::Acquire), "已取消");
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        ensure!(!cancel.load(Ordering::Acquire), "已取消");
                        let (x, y) =
                            binding.with_current_target(&snapshot, platform::cursor_client)?;
                        Ok(JobResult::Point(x, y))
                    });
                }
                ui.small("运行时切到绑定窗口并操作真实鼠标，结束后不返回原位。坐标相对绑定窗口。");
                if *kind != MouseKind::Move {
                    click_options(ui, click);
                }
            }
            Action::ImageClick {
                templates,
                threshold,
                timeout_ms,
                poll_ms,
                region,
                click,
            } => {
                click_options(ui, click);
                ui.small("识图点击会切到目标并使用真实鼠标；验证匹配不会点击。");
                let response = ui.add_sized(
                    [ui.available_width(), 80.0],
                    egui::Button::new(
                        "点击此空白区域，然后 Ctrl+V 粘贴图片\n也可按 V 或点击下方粘贴按钮",
                    ),
                );
                if response.clicked() {
                    response.request_focus();
                }
                let focused = response.has_focus() && ui.is_enabled();
                PASTE_FOCUSED.store(focused, Ordering::Release);
                let epoch = PASTE_REQUEST.load(Ordering::Acquire);
                let paste = focused
                    && (epoch != self.paste_epoch
                        || ui.input(|i| {
                            i.key_pressed(egui::Key::V)
                                || i.events.iter().any(|e| matches!(e, egui::Event::Paste(_)))
                        }));
                self.paste_epoch = epoch;
                let button = ui
                    .add_enabled(templates.len() < 8, egui::Button::new("粘贴图片"))
                    .clicked();
                if (paste || button) && templates.len() < 8 {
                    self.paste(ctx, task);
                }
                let mut remove = None;
                for (i, picture) in templates.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if !self
                            .thumbs
                            .iter()
                            .any(|(png, _)| Arc::ptr_eq(png, &picture.png))
                        {
                            if let Ok(image) = picture.decode() {
                                let texture = ctx.load_texture(
                                    format!("template-{i}"),
                                    egui::ColorImage::from_rgba_unmultiplied(
                                        [image.width() as usize, image.height() as usize],
                                        image.as_raw(),
                                    ),
                                    egui::TextureOptions::NEAREST,
                                );
                                self.thumbs.push((picture.png.clone(), texture));
                            }
                        }
                        if let Some((_, texture)) = self
                            .thumbs
                            .iter()
                            .find(|(png, _)| Arc::ptr_eq(png, &picture.png))
                        {
                            let size = texture.size_vec2();
                            ui.image((
                                texture.id(),
                                size * (100.0 / size.x).min(48.0 / size.y).min(1.0),
                            ));
                        }
                        ui.label(format!("候选图 {}", i + 1));
                        if ui.small_button("移除图片").clicked() {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    templates.remove(i);
                    self.thumbs.clear();
                }
                ui.small(
                    "命中后移到图片中心，按设定时间等待再点击。最多 8 张图；重复目标会跳过本轮。",
                );
                ui.horizontal(|ui| {
                    ui.label("相似阈值");
                    crate::gui::normal_numeric_cursor(
                        ui.add(
                            egui::DragValue::new(threshold)
                                .range(500..=1000)
                                .suffix(" /1000"),
                        ),
                    );
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("最多等待");
                    seconds(ui, timeout_ms, 0.0..=60.0);
                    if *timeout_ms == 0 {
                        ui.weak("0 = 只识别一帧");
                    }
                    ui.label("重试间隔");
                    seconds(ui, poll_ms, 0.05..=5.0);
                });
                ui.collapsing("限定搜索区域", |ui| {
                    let mut limited = region.is_some();
                    if ui
                        .checkbox(&mut limited, "只在指定客户区范围搜索")
                        .changed()
                    {
                        *region = limited.then_some(Region {
                            x: 0,
                            y: 0,
                            width: 300,
                            height: 200,
                        });
                    }
                    if let Some(r) = region {
                        ui.horizontal_wrapped(|ui| {
                            for (label, value) in [
                                ("X", &mut r.x),
                                ("Y", &mut r.y),
                                ("宽", &mut r.width),
                                ("高", &mut r.height),
                            ] {
                                ui.label(label);
                                crate::gui::normal_numeric_cursor(
                                    ui.add(egui::DragValue::new(value).range(0..=10000)),
                                );
                            }
                        });
                    }
                });
                if ui
                    .add_enabled(
                        can_verify && !templates.is_empty(),
                        egui::Button::new("验证匹配（不点击）"),
                    )
                    .clicked()
                {
                    let pictures = templates.clone();
                    let threshold = *threshold;
                    let region = *region;
                    let binding = binding.clone();
                    self.job(ctx, task, false, move |cancel| {
                        let started = Instant::now();
                        let snapshot = binding.snapshot().context("请先绑定窗口")?;
                        let mut check = || {
                            ensure!(!cancel.load(Ordering::Acquire), "已取消");
                            ensure!(
                                started.elapsed() < Duration::from_secs(5),
                                "验证超时，请缩小范围"
                            );
                            Ok(())
                        };
                        let frame = platform::capture(&binding, &snapshot, &mut check).context("匹配验证的截图阶段失败")?;
                        let prepared = pictures
                            .iter()
                            .map(|p| vision::Template::new(&p.decode()?))
                            .collect::<Result<Vec<_>>>()?;
                        let hit = locate(&frame, &vision::Matcher::prepare(&prepared, threshold)?, region, &mut check)?;
                        crate::logging::log_event("workflow_image_verify", &format!(
                            "matched={} score={:?} center={:?} ambiguous={} frame={}x{} elapsed_ms={}",
                            hit.is_some(), hit.as_ref().map(|h| h.score), hit.as_ref().map(|h| h.center()),
                            hit.as_ref().is_some_and(|h| h.ambiguous), frame.width(), frame.height(), started.elapsed().as_millis()
                        ));
                        ensure!(binding.is_current(&snapshot), "绑定已改变");
                        Ok(JobResult::Match(match hit {
                            Some(h) => format!(
                                "{} {:.2}% · 中心 {:?} · {:.1} ms",
                                if h.ambiguous {
                                    "多个目标，禁止点击"
                                } else {
                                    "唯一匹配"
                                },
                                h.score * 100.0,
                                h.center(),
                                started.elapsed().as_secs_f64() * 1000.0
                            ),
                            None => "未匹配，不会点击".into(),
                        }))
                    });
                }
            }
            _ => {
                ui.label("已保留旧事件的识别/点击方式。可删除后添加新的识图点击事件。");
            }
        }
        if let Some(action) = replace_action {
            self.cancel_key_capture();
            step.action = action;
        }
    }

    fn recorded_keys(&mut self, ui: &mut egui::Ui, keys: &mut Vec<u16>) {
        let Some(capture) = self.key_capture.clone() else {
            ui.label("按键录制尚未就绪");
            return;
        };
        let tag = self.capture_tag();
        if let Some(key) = capture.take_external(tag) {
            if let Some(index) = self.capture_index.take() {
                if let Some(existing) = keys.get_mut(index) {
                    *existing = key;
                } else if keys.len() < 256 {
                    keys.push(key);
                }
            }
        }
        ui.label("按键顺序");
        ui.small("点击添加或某个按键，再按一次要录入的键；可重复添加同一个键。");
        let mut remove = None;
        let mut move_key = None;
        for (index, key) in keys.iter().copied().enumerate() {
            ui.push_id(index, |ui| {
                ui.horizontal(|ui| {
                    ui.label(format!("{}.", index + 1));
                    let recording =
                        capture.external_active(tag) && self.capture_index == Some(index);
                    if ui
                        .button(if recording {
                            "请按一个键…".into()
                        } else {
                            crate::hotkey::key_display_name(key)
                        })
                        .clicked()
                    {
                        if capture.arm_external(tag) {
                            self.capture_index = Some(index);
                        } else {
                            self.message = "请在 AutoKey 窗口内录制按键".into();
                        }
                    }
                    if ui.add_enabled(index > 0, egui::Button::new("↑")).clicked() {
                        move_key = Some((index, index - 1));
                    }
                    if ui
                        .add_enabled(index + 1 < keys.len(), egui::Button::new("↓"))
                        .clicked()
                    {
                        move_key = Some((index, index + 1));
                    }
                    if ui.button("删除").clicked() {
                        remove = Some(index);
                    }
                });
            });
        }
        if let Some(index) = remove {
            self.cancel_key_capture();
            keys.remove(index);
        }
        if let Some((from, to)) = move_key {
            self.cancel_key_capture();
            keys.swap(from, to);
        }
        ui.horizontal(|ui| {
            let recording = capture.external_active(tag) && self.capture_index == Some(keys.len());
            if ui
                .add_enabled(
                    keys.len() < 256,
                    egui::Button::new(if recording {
                        "请按一个键…"
                    } else {
                        "＋ 添加按键"
                    }),
                )
                .clicked()
            {
                if capture.arm_external(tag) {
                    self.capture_index = Some(keys.len());
                } else {
                    self.message = "请在 AutoKey 窗口内录制按键".into();
                }
            }
            if capture.external_active(tag) && ui.button("取消录制").clicked() {
                self.cancel_key_capture();
            }
        });
        if keys.is_empty() {
            ui.small("尚未添加按键");
        }
    }
}
fn seconds(ui: &mut egui::Ui, value: &mut u32, range: std::ops::RangeInclusive<f64>) {
    let mut seconds = f64::from(*value) / 1000.0;
    if crate::gui::normal_numeric_cursor(
        ui.add(
            egui::DragValue::new(&mut seconds)
                .speed(0.1)
                .range(range)
                .suffix(" 秒")
                .max_decimals(3),
        ),
    )
    .changed()
    {
        *value = (seconds * 1000.0).round() as u32;
    }
}

fn click_options(ui: &mut egui::Ui, options: &mut ClickOptions) {
    ui.horizontal(|ui| {
        ui.label("移动后等待");
        crate::gui::normal_numeric_cursor(
            ui.add(
                egui::DragValue::new(&mut options.move_wait_ms)
                    .range(0..=5000)
                    .suffix(" 毫秒"),
            ),
        );
    });
    ui.small("移到目标后等待，再点击坐标或图片中心；程序自动选择点击方式。");
}

fn action_name(action: &Action) -> &'static str {
    match action {
        Action::KeySequence { .. } => "键盘事件",
        Action::Keys { text: true, .. } => "旧版文字输入",
        Action::Keys { .. } => "旧版键盘事件",
        Action::Mouse { .. } => "鼠标事件",
        Action::ImageClick { .. } => "识图点击",
        _ => "旧版事件",
    }
}
fn action_summary(action: &Action) -> String {
    match action {
        Action::KeySequence { keys, mode, .. } => format!(
            "{} · {}",
            match mode {
                KeyMode::Tap => "点按",
                KeyMode::Hold => "按住",
                KeyMode::Down => "按下",
                KeyMode::Up => "松开",
            },
            keys.iter()
                .map(|key| crate::hotkey::key_display_name(*key))
                .take(20)
                .collect::<Vec<_>>()
                .join(" → ")
        ),
        Action::Keys { value, text, .. } => format!(
            "{}「{}」",
            if *text { "输入" } else { "按键" },
            value
                .replace(['\r', '\n'], " ")
                .chars()
                .take(70)
                .collect::<String>()
        ),
        Action::Mouse { x, y, kind, .. } => format!(
            "{} ({x}, {y})",
            match kind {
                MouseKind::LeftClick => "左键点击",
                MouseKind::RightClick => "右键点击",
                MouseKind::Move => "仅移动",
            }
        ),
        Action::ImageClick {
            templates,
            threshold,
            ..
        } => format!(
            "{} 张图片 · 阈值 {:.1}% · 点击中心",
            templates.len(),
            *threshold as f64 / 10.0
        ),
        _ => "保留原执行方式".into(),
    }
}
fn schedule_summary(task: &Task) -> String {
    match task.repeat_count {
        1 => "仅运行 1 次".into(),
        0 => format!("持续循环 · 间隔 {:.2} 秒", task.interval_ms as f64 / 1000.0),
        n => format!(
            "运行 {n} 次 · 间隔 {:.2} 秒",
            task.interval_ms as f64 / 1000.0
        ),
    }
}
fn validate_step(step: &Step) -> Result<()> {
    let mut step = step.clone();
    step.enabled = true;
    Workflow {
        steps: vec![step.clone()],
    }
    .validate()?;
    if let Action::ImageClick { templates, .. } = &step.action {
        for picture in templates {
            vision::Template::new(&picture.decode()?)?;
        }
    }
    Ok(())
}
fn validate_task(task: &Task) -> Result<()> {
    ensure!(!task.name.trim().is_empty(), "请填写任务名称");
    task.workflow().validate()?;
    task.workflow().validate_key_flow()?;
    for (index, step) in task.steps.iter().enumerate().filter(|(_, s)| s.enabled) {
        if matches!(
            step.action,
            Action::ImageClick { .. }
                | Action::Keys { .. }
                | Action::KeySequence { .. }
                | Action::Mouse { .. }
        ) {
            validate_step(step).with_context(|| format!("第 {} 步", index + 1))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod key_recording_tests {
    use super::*;

    #[test]
    fn entering_step_editor_cancels_task_shortcut_even_with_draft_taken() {
        let capture = WindowKeyCapture::default();
        capture.arm_shortcut_for_test(555);
        let mut editor = Editor::default();
        editor.key_capture = Some(capture.clone());
        assert!(editor.draft.is_none());
        editor.open_step(
            Step::new(Action::Mouse {
                x: 0,
                y: 0,
                kind: MouseKind::Move,
                click: Default::default(),
            }),
            None,
        );
        assert!(!capture.external_active(555));
    }

    #[test]
    fn a_release_step_can_be_edited_before_its_task_has_a_prior_press() {
        let release = Step::new(Action::KeySequence {
            keys: vec![0x11],
            interval_ms: 10,
            mode: KeyMode::Up,
            hold_ms: 1000,
        });
        validate_step(&release).unwrap();
        let mut task = Task {
            name: "释放步骤".into(),
            steps: vec![release],
            ..Default::default()
        };
        assert!(validate_task(&task).is_err());
        task.steps.insert(
            0,
            Step::new(Action::KeySequence {
                keys: vec![0x11],
                interval_ms: 10,
                mode: KeyMode::Down,
                hold_ms: 1000,
            }),
        );
        validate_task(&task).unwrap();
    }

    #[test]
    fn suspension_cancels_temporary_work_and_preserves_the_task_and_step_drafts() {
        let capture = WindowKeyCapture::default();
        let mut editor = Editor::default();
        editor.key_capture = Some(capture.clone());
        editor.open_task(
            Task {
                name: "未保存任务".into(),
                ..Default::default()
            },
            None,
        );
        editor.open_step(
            Step::new(Action::KeySequence {
                keys: vec![0x41],
                interval_ms: 10,
                mode: KeyMode::Tap,
                hold_ms: 1000,
            }),
            None,
        );
        let task = editor.draft.as_ref().unwrap().task.clone();
        let step = editor.step.as_ref().unwrap().step.clone();
        let tag = editor.capture_tag();
        editor.capture_index = Some(0);
        capture.inject_external_result(tag, 0x42);
        let (_, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        editor.job = Some(Job {
            receiver,
            cancel: cancel.clone(),
            generation: editor.generation,
            started: Instant::now(),
            point: false,
        });

        editor.suspend();

        assert_eq!(editor.draft.as_ref().unwrap().task, task);
        assert_eq!(editor.step.as_ref().unwrap().step, step);
        assert!(editor.busy());
        assert!(editor.job.is_none());
        assert!(cancel.load(Ordering::Acquire));
        assert_eq!(editor.capture_index, None);
        assert_eq!(capture.take_external(tag), None);
    }

    #[test]
    fn only_tap_steps_accept_repeated_keys() {
        for mode in [KeyMode::Tap, KeyMode::Hold, KeyMode::Down, KeyMode::Up] {
            let step = Step::new(Action::KeySequence {
                keys: vec![0x41, 0x41],
                interval_ms: 10,
                mode,
                hold_ms: 1000,
            });
            assert_eq!(validate_step(&step).is_ok(), mode == KeyMode::Tap);
        }
    }

    #[test]
    fn recorded_keys_apply_to_the_selected_item_and_preserve_repeated_physical_keys() {
        let capture = WindowKeyCapture::default();
        let mut editor = Editor::default();
        editor.generation = 1;
        editor.key_capture = Some(capture.clone());
        let ctx = EguiContext::default();
        let mut keys = vec![0x41];
        let render = |editor: &mut Editor, keys: &mut Vec<u16>| {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| editor.recorded_keys(ui, keys));
            });
        };

        editor.capture_index = Some(keys.len());
        capture.inject_external_result(editor.capture_tag(), 0x41);
        render(&mut editor, &mut keys);
        assert_eq!(keys, [0x41, 0x41]);

        editor.capture_index = Some(0);
        capture.inject_external_result(editor.capture_tag(), 0x63);
        render(&mut editor, &mut keys);
        assert_eq!(keys, [0x63, 0x41]);
        assert_eq!(editor.capture_index, None);

        let saved = Action::KeySequence {
            keys,
            interval_ms: 25,
            mode: KeyMode::Hold,
            hold_ms: 500,
        };
        let encoded = serde_json::to_string(&saved).unwrap();
        let restored: Action = serde_json::from_str(&encoded).unwrap();
        assert_eq!(saved, restored);
        assert_eq!(action_summary(&restored), "按住 · 小键盘3 → A键");
    }

    #[test]
    fn a_closed_or_different_step_does_not_consume_another_steps_capture() {
        let capture = WindowKeyCapture::default();
        let mut editor = Editor::default();
        editor.generation = 3;
        editor.key_capture = Some(capture.clone());
        editor.capture_index = Some(0);
        let old_tag = editor.capture_tag();
        capture.inject_external_result(old_tag, 0x42);
        editor.close_step();
        assert_eq!(capture.take_external(old_tag), None);

        editor.generation += 1;
        editor.capture_index = Some(0);
        capture.inject_external_result(old_tag, 0x43);
        let ctx = EguiContext::default();
        let mut keys = vec![0x41];
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| editor.recorded_keys(ui, &mut keys));
        });
        assert_eq!(keys, [0x41]);
        assert_eq!(capture.take_external(old_tag), Some(0x43));
    }
}
