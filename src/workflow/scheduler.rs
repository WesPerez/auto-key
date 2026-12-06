use super::*;
use crate::config::{AppPreferences, Config};
use parking_lot::Mutex;
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::RecvTimeoutError;

#[derive(Clone, Default)]
pub struct TaskStatus {
    pub profile: String,
    pub active: bool,
    pub next_due: Option<Instant>,
    pub runs: u64,
    pub message: String,
}
pub static RUNTIME: once_cell::sync::Lazy<RwLock<BTreeMap<u64, TaskStatus>>> =
    once_cell::sync::Lazy::new(|| RwLock::new(BTreeMap::new()));
#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

struct Scheduled {
    task: Task,
    due: Instant,
    remaining: Option<u32>,
}
#[derive(Default)]
struct Queue {
    tasks: Vec<Scheduled>,
}
impl Queue {
    fn add(&mut self, task: Task, once: bool) -> Result<bool> {
        if self.tasks.iter().any(|t| t.task.id == task.id) {
            return Ok(false);
        }
        ensure!(self.tasks.len() < 32, "最多同时启动 32 个任务");
        ensure!(
            (100..=86_400_000).contains(&task.interval_ms),
            "任务间隔须在 0.1 秒到 24 小时之间"
        );
        ensure!(
            task.repeat_count <= 1_000_000,
            "运行次数最多为 1000000 次，0 表示持续循环"
        );
        ensure!(task.start_delay_ms <= 86_400_000, "启动延迟最多为 24 小时");
        task.workflow().validate()?;
        task.workflow().validate_key_flow()?;
        let remaining = if once {
            Some(1)
        } else {
            std::num::NonZeroU32::new(task.repeat_count).map(|n| n.get())
        };
        let due = Instant::now() + Duration::from_millis(u64::from(task.start_delay_ms));
        self.tasks.push(Scheduled {
            task,
            due,
            remaining,
        });
        Ok(true)
    }
    fn next(&self) -> Option<usize> {
        self.tasks
            .iter()
            .enumerate()
            .min_by_key(|(_, t)| t.due)
            .map(|(i, _)| i)
    }
    fn stop(&mut self, id: u64) {
        self.tasks.retain(|t| t.task.id != id);
    }
    fn finish(&mut self, id: u64, now: Instant) {
        if let Some(t) = self.tasks.iter_mut().find(|t| t.task.id == id) {
            if t.remaining == Some(1) {
                self.stop(id);
            } else {
                if let Some(remaining) = &mut t.remaining {
                    *remaining -= 1;
                }
                t.due = now + Duration::from_millis(u64::from(t.task.interval_ms));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    initial: AppCommand,
    commands: &Receiver<AppCommand>,
    config: &Arc<RwLock<Config>>,
    preferences: &Arc<RwLock<AppPreferences>>,
    edit_gate: &Arc<Mutex<()>>,
    binding: &Arc<WindowBinding>,
    output: &Arc<OutputGate>,
    status: &RwLock<String>,
) -> bool {
    let Some(snapshot) = binding.snapshot() else {
        *status.write() = "请先绑定目标窗口".into();
        return false;
    };
    let profile = preferences.read().selected_config.clone();
    let mut queue = Queue::default();
    let mut pending = VecDeque::from([initial]);
    let mut exit = false;
    loop {
        while let Some(command) = pending.pop_front() {
            match command {
                AppCommand::Exit => {
                    exit = true;
                    queue.tasks.clear();
                }
                AppCommand::Stop | AppCommand::StopWorkflow | AppCommand::ToggleWorkflow => {
                    queue.tasks.clear();
                    pending.clear();
                }
                AppCommand::StopTask(id) => {
                    if preferences.read().selected_config != profile {
                        continue;
                    }
                    queue.stop(id);
                    if let Some(view) = RUNTIME.write().get_mut(&id) {
                        view.active = false;
                        view.next_due = None;
                        view.message = "已停止".into();
                    }
                }
                AppCommand::StartWorkflow
                | AppCommand::StartTask(_)
                | AppCommand::RunTaskOnce(_)
                | AppCommand::RunWorkflowStep(..) => {
                    let book = {
                        let _edit = edit_gate.lock();
                        if preferences.read().selected_config != profile {
                            *status.write() = "请先停止原配置的任务，再启动当前配置".into();
                            continue;
                        }
                        config.read().workflow.clone()
                    };
                    for mut task in book.tasks {
                        let selected = match command {
                            AppCommand::StartWorkflow => task.enabled,
                            AppCommand::StartTask(id)
                            | AppCommand::RunTaskOnce(id)
                            | AppCommand::RunWorkflowStep(id, _) => task.id == id,
                            _ => false,
                        };
                        if !selected {
                            continue;
                        }
                        if let AppCommand::RunWorkflowStep(_, index) = command {
                            let Some(step) = task.steps.get(index).cloned() else {
                                continue;
                            };
                            task.steps = vec![step];
                            task.steps[0].enabled = true;
                        }
                        let id = task.id;
                        let _log_context = crate::logging::task_step(id, 0);
                        let schedule_details = format!(
                            "repeats={} interval_ms={} start_delay_ms={} steps={}",
                            task.repeat_count,
                            task.interval_ms,
                            task.start_delay_ms,
                            task.steps.iter().filter(|s| s.enabled).count()
                        );
                        let name = task.name.clone();
                        let once = matches!(
                            command,
                            AppCommand::RunTaskOnce(_) | AppCommand::RunWorkflowStep(..)
                        );
                        match queue.add(task, once) {
                            Ok(true) => {
                                let mut views = RUNTIME.write();
                                let view = views.entry(id).or_default();
                                *view = TaskStatus::default();
                                view.profile = profile.clone();
                                view.active = true;
                                view.next_due =
                                    queue.tasks.iter().find(|t| t.task.id == id).map(|t| t.due);
                                view.message = "等待第 1 轮".into();
                                crate::logging::log_event(
                                    "workflow_task",
                                    &format!(
                                        "task_id={id} event=scheduled mode={} {schedule_details}",
                                        if once { "once" } else { "configured" }
                                    ),
                                );
                            }
                            Ok(false) => {}
                            Err(e) => {
                                RUNTIME.write().insert(
                                    id,
                                    TaskStatus {
                                        profile: profile.clone(),
                                        message: e.to_string(),
                                        ..Default::default()
                                    },
                                );
                                *status.write() = format!("{name}：{e}");
                            }
                        }
                    }
                }
                AppCommand::BindingChanged
                | AppCommand::Start
                | AppCommand::StopAutomatic
                | AppCommand::ToggleRunning => {}
            }
            if exit {
                break;
            }
        }
        if exit || queue.tasks.is_empty() {
            break;
        }
        if !binding.is_current(&snapshot) {
            *status.write() = "绑定改变，所有编排任务已停止".into();
            break;
        }
        let index = queue.next().unwrap();
        let now = Instant::now();
        if queue.tasks[index].due > now {
            match commands
                .recv_timeout((queue.tasks[index].due - now).min(Duration::from_millis(100)))
            {
                Ok(command) => pending.push_back(command),
                Err(RecvTimeoutError::Disconnected) => {
                    exit = true;
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            continue;
        }
        let task = queue.tasks[index].task.clone();
        let id = task.id;
        let _log_context = crate::logging::task_step(id, 0);
        if let Some(view) = RUNTIME.write().get_mut(&id) {
            view.message = format!("正在执行第 {} 轮", view.runs + 1);
            view.next_due = None;
        }
        let run_number = RUNTIME.read().get(&id).map_or(1, |s| s.runs + 1);
        crate::logging::log_event(
            "workflow_task",
            &format!("task_id={id} event=run_started round={run_number}"),
        );
        let outcome = execute_task(
            &task.workflow(),
            commands,
            binding,
            snapshot.clone(),
            output,
            status,
            id,
        );
        // A repeated click on the running task's start button must not enqueue
        // another run after this one-shot task has just completed.
        let mut pending_commands = Vec::new();
        for command in outcome.pending {
            if command == AppCommand::StartWorkflow {
                // Expand against the queue before finishing the current run:
                // all-start may add other tasks, but must not restart this one.
                let _edit = edit_gate.lock();
                if preferences.read().selected_config == profile {
                    pending_commands.extend(
                        config
                            .read()
                            .workflow
                            .tasks
                            .iter()
                            .filter(|task| {
                                task.enabled && !queue.tasks.iter().any(|t| t.task.id == task.id)
                            })
                            .map(|task| AppCommand::StartTask(task.id)),
                    );
                }
            } else if !matches!(command,
                AppCommand::StartTask(queued) | AppCommand::RunTaskOnce(queued) | AppCommand::RunWorkflowStep(queued, _) if queued == id)
            {
                pending_commands.push(command);
            }
        }
        if outcome.result.is_ok() {
            queue.finish(id, Instant::now());
        } else {
            queue.stop(id);
        }
        let active = queue.tasks.iter().any(|t| t.task.id == id);
        let pointer_output = task.steps.iter().any(|step| {
            step.enabled
                && matches!(
                    step.action,
                    Action::ImageClick { .. } | Action::Mouse { .. } | Action::Click { .. }
                )
        });
        let message = match &outcome.result {
            Ok(()) if pointer_output && active => {
                format!("第 {run_number} 轮已发送，应用响应未确认，等待下一轮")
            }
            Ok(()) if pointer_output => format!("已发送 {run_number} 轮，应用响应未确认"),
            Ok(()) if active => format!("第 {run_number} 轮完成，等待下一轮"),
            Ok(()) => format!("已完成，共 {run_number} 轮"),
            Err(e) => format!("第 {run_number} 轮停止：{e:#}"),
        };
        *status.write() = format!("{} · {message}", task.name);
        crate::logging::log_event(
            "workflow_task",
            &format!(
                "task_id={id} event=run_finished round={run_number} success={} active={active}",
                outcome.result.is_ok()
            ),
        );
        {
            let mut views = RUNTIME.write();
            let view = views.entry(id).or_default();
            if outcome.result.is_ok() {
                view.runs += 1;
            }
            view.active = active;
            view.next_due = queue.tasks.iter().find(|t| t.task.id == id).map(|t| t.due);
            view.message = message;
        }
        pending.extend(pending_commands);
        if outcome.exit {
            exit = true;
            break;
        }
        if outcome.stop_all {
            break;
        }
    }
    for view in RUNTIME.write().values_mut() {
        if view.active {
            view.active = false;
            view.next_due = None;
            view.message = "已停止".into();
        }
    }
    exit
}

#[cfg(test)]
mod tests {
    use super::*;
    fn task(id: u64, interval_ms: u32) -> Task {
        Task {
            id,
            interval_ms,
            repeat_count: 0,
            steps: vec![Step::new(Action::Keys {
                value: "A".into(),
                text: true,
                interval_ms: 0,
            })],
            ..Default::default()
        }
    }
    #[test]
    fn default_once_finite_repeat_and_forced_once_have_exact_limits() {
        let mut q = Queue::default();
        let mut single = task(1, 1000);
        single.repeat_count = Task::default().repeat_count;
        q.add(single, false).unwrap();
        q.finish(1, Instant::now());
        assert!(
            q.tasks.is_empty(),
            "default task must finish after exactly one round"
        );

        let mut finite = task(2, 1000);
        finite.repeat_count = 3;
        q.add(finite.clone(), false).unwrap();
        q.finish(2, Instant::now());
        assert_eq!(q.tasks[0].remaining, Some(2));
        q.finish(2, Instant::now());
        assert_eq!(q.tasks[0].remaining, Some(1));
        q.finish(2, Instant::now());
        assert!(q.tasks.is_empty());

        for task in [finite, task(3, 1000)] {
            let id = task.id;
            q.add(task, true).unwrap();
            q.finish(id, Instant::now());
            assert!(
                q.tasks.is_empty(),
                "run-once must override finite or infinite configuration"
            );
        }
        q.add(task(4, 1000), false).unwrap();
        for _ in 0..10 {
            q.finish(4, Instant::now());
        }
        assert_eq!(q.tasks[0].remaining, None);
    }

    #[test]
    fn startup_delay_and_duplicate_start_preserve_the_deadline() {
        let mut q = Queue::default();
        let mut delayed = task(1, 1000);
        delayed.start_delay_ms = 3000;
        let before = Instant::now();
        q.add(delayed.clone(), false).unwrap();
        let due = q.tasks[0].due;
        assert!(due >= before + Duration::from_secs(3));
        assert!(!q.add(delayed, true).unwrap());
        assert_eq!(q.tasks.len(), 1);
        assert_eq!(q.tasks[0].due, due);
        assert_eq!(q.tasks[0].remaining, None);
    }
    #[test]
    fn independent_deadlines_stop_and_once_do_not_accumulate_backlog() {
        let mut q = Queue::default();
        q.add(task(1, 1000), false).unwrap();
        q.add(task(2, 5000), false).unwrap();
        let second = q.tasks[1].due;
        let completed = Instant::now() + Duration::from_secs(12);
        q.finish(1, completed);
        assert_eq!(q.tasks[0].due, completed + Duration::from_secs(1));
        assert_eq!(q.tasks[1].due, second);
        assert_eq!(q.next(), Some(1));
        q.stop(1);
        assert_eq!(q.tasks.len(), 1);
        q.add(task(3, 2000), true).unwrap();
        q.finish(3, completed);
        assert_eq!(q.tasks.len(), 1);
    }

    #[test]
    fn failing_task_does_not_stop_periodic_sibling_and_stop_is_independent() {
        let _test_lock = TEST_LOCK.lock();
        use crate::input::tests::HiddenWindow;
        use windows::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
        let root = HiddenWindow::create(HWND::default());
        let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
        let good = task(fastrand::u64(1..), 100);
        let good_id = good.id;
        let bad = Task {
            id: fastrand::u64(1..),
            steps: vec![Step::new(Action::Mouse {
                x: 30000,
                y: 30000,
                kind: MouseKind::LeftClick,
                click: ClickOptions::background_test(),
            })],
            ..Default::default()
        };
        let bad_id = bad.id;
        let config = Arc::new(RwLock::new(Config {
            workflow: TaskBook {
                tasks: vec![bad, good],
            },
            ..Default::default()
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        let stopper = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if RUNTIME.read().get(&good_id).is_some_and(|s| s.runs >= 2) {
                    tx.send(AppCommand::StopTask(good_id)).unwrap();
                    return tx;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            tx.send(AppCommand::Exit).unwrap();
            tx
        });
        let exited = run(
            AppCommand::StartWorkflow,
            &rx,
            &config,
            &Arc::new(RwLock::new(AppPreferences::default())),
            &Arc::new(Mutex::new(())),
            &binding,
            &Arc::new(OutputGate::default()),
            &RwLock::new(String::new()),
        );
        let _sender = stopper.join().unwrap();
        assert!(!exited, "periodic sibling failed to complete twice");
        let mut views = RUNTIME.write();
        let good = views.remove(&good_id).unwrap();
        let bad = views.remove(&bad_id).unwrap();
        assert!(good.runs >= 2 && !good.active);
        assert_eq!(bad.runs, 0);
        assert!(!bad.active && bad.message.contains("客户区"));
        let mut message = MSG::default();
        for _ in 0..2 {
            assert!(unsafe {
                PeekMessageW(&mut message, root.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool()
            });
        }
    }

    #[test]
    fn default_task_runs_once_despite_queued_duplicate_start_and_restarts_reset_counter() {
        let _test_lock = TEST_LOCK.lock();
        use crate::input::tests::HiddenWindow;
        use windows::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
        let root = HiddenWindow::create(HWND::default());
        let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
        let mut one = task(fastrand::u64(1..), 100);
        one.repeat_count = 1;
        one.steps[0].delay_ms = 0;
        let id = one.id;
        let config = Arc::new(RwLock::new(Config {
            workflow: TaskBook { tasks: vec![one] },
            ..Default::default()
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(AppCommand::StartTask(id)).unwrap();
        tx.send(AppCommand::RunTaskOnce(id)).unwrap();
        tx.send(AppCommand::StartWorkflow).unwrap();
        for initial in [AppCommand::StartTask(id), AppCommand::StartWorkflow] {
            assert!(!run(
                initial,
                &rx,
                &config,
                &Arc::new(RwLock::new(AppPreferences::default())),
                &Arc::new(Mutex::new(())),
                &binding,
                &Arc::new(OutputGate::default()),
                &RwLock::new(String::new())
            ));
            let view = RUNTIME.read().get(&id).unwrap().clone();
            assert_eq!(view.runs, 1);
            assert!(!view.active && view.next_due.is_none());
            assert_eq!(view.message, "已完成，共 1 轮");
            let mut message = MSG::default();
            assert!(unsafe {
                PeekMessageW(&mut message, root.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool()
            });
            assert_eq!(message.wParam.0, usize::from(b'A'));
            assert!(!unsafe {
                PeekMessageW(&mut message, root.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool()
            });
        }
        RUNTIME.write().remove(&id);
    }

    #[test]
    fn stop_during_start_delay_prevents_all_output() {
        let _test_lock = TEST_LOCK.lock();
        use crate::input::tests::HiddenWindow;
        use windows::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
        let root = HiddenWindow::create(HWND::default());
        let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
        let mut delayed = task(fastrand::u64(1..), 100);
        delayed.start_delay_ms = 3000;
        let id = delayed.id;
        let config = Arc::new(RwLock::new(Config {
            workflow: TaskBook {
                tasks: vec![delayed],
            },
            ..Default::default()
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(AppCommand::StopTask(id)).unwrap();
        let started = Instant::now();
        assert!(!run(
            AppCommand::StartTask(id),
            &rx,
            &config,
            &Arc::new(RwLock::new(AppPreferences::default())),
            &Arc::new(Mutex::new(())),
            &binding,
            &Arc::new(OutputGate::default()),
            &RwLock::new(String::new())
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        let view = RUNTIME.write().remove(&id).unwrap();
        assert_eq!(view.runs, 0);
        assert!(!view.active);
        let mut message = MSG::default();
        assert!(!unsafe {
            PeekMessageW(&mut message, root.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool()
        });
    }

    #[test]
    fn scheduler_emits_exact_finite_rounds_and_once_overrides_infinite() {
        let _test_lock = TEST_LOCK.lock();
        use crate::input::tests::HiddenWindow;
        use windows::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
        for (configured, force_once, expected) in [(3, false, 3), (0, true, 1)] {
            let root = HiddenWindow::create(HWND::default());
            let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
            let mut finite = task(fastrand::u64(1..), 100);
            finite.repeat_count = configured;
            finite.steps[0].delay_ms = 0;
            let id = finite.id;
            let config = Arc::new(RwLock::new(Config {
                workflow: TaskBook {
                    tasks: vec![finite],
                },
                ..Default::default()
            }));
            let (_tx, rx) = std::sync::mpsc::channel();
            let initial = if force_once {
                AppCommand::RunTaskOnce(id)
            } else {
                AppCommand::StartTask(id)
            };
            assert!(!run(
                initial,
                &rx,
                &config,
                &Arc::new(RwLock::new(AppPreferences::default())),
                &Arc::new(Mutex::new(())),
                &binding,
                &Arc::new(OutputGate::default()),
                &RwLock::new(String::new())
            ));
            let view = RUNTIME.write().remove(&id).unwrap();
            assert_eq!(view.runs, expected);
            assert!(!view.active);
            let mut message = MSG::default();
            for _ in 0..expected {
                assert!(unsafe {
                    PeekMessageW(&mut message, root.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool()
                });
                assert_eq!(message.wParam.0, usize::from(b'A'));
            }
            assert!(!unsafe {
                PeekMessageW(&mut message, root.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool()
            });
        }
    }

    #[test]
    fn all_start_during_one_shot_adds_sibling_without_repeating_current_task() {
        let _test_lock = TEST_LOCK.lock();
        use crate::input::tests::HiddenWindow;
        use windows::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
        let root = HiddenWindow::create(HWND::default());
        let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
        let make_task = |value: &str| Task {
            repeat_count: 1,
            steps: vec![Step {
                enabled: true,
                delay_ms: 0,
                action: Action::Keys {
                    value: value.into(),
                    text: true,
                    interval_ms: 0,
                },
            }],
            ..Default::default()
        };
        let first = make_task("A");
        let second = make_task("B");
        let first_id = first.id;
        let second_id = second.id;
        let config = Arc::new(RwLock::new(Config {
            workflow: TaskBook {
                tasks: vec![first, second],
            },
            ..Default::default()
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(AppCommand::StartWorkflow).unwrap();
        assert!(!run(
            AppCommand::StartTask(first_id),
            &rx,
            &config,
            &Arc::new(RwLock::new(AppPreferences::default())),
            &Arc::new(Mutex::new(())),
            &binding,
            &Arc::new(OutputGate::default()),
            &RwLock::new(String::new())
        ));
        for id in [first_id, second_id] {
            assert_eq!(RUNTIME.write().remove(&id).unwrap().runs, 1);
        }
        let mut message = MSG::default();
        for expected in [b'A', b'B'] {
            assert!(unsafe {
                PeekMessageW(&mut message, root.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool()
            });
            assert_eq!(message.wParam.0, usize::from(expected));
        }
        assert!(!unsafe {
            PeekMessageW(&mut message, root.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool()
        });
    }
}
