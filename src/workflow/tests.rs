use super::*;

#[test]
fn alt_q_release_precedes_f5_f4_and_image_capture_without_desktop_input() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::*};
    let root = HiddenWindow::create(HWND::default());
    let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
    let (_tx, rx) = std::sync::mpsc::channel();
    let mut gate = shortcut::ReleaseGate::default();
    let at = Instant::now();
    gate.arm(
        1001,
        42,
        shortcut::Shortcut {
            key: 0x51,
            modifiers: 1,
        },
        at,
    );
    assert!(gate.poll(at, |vk| vk == 0xA4, |_, _, _| true).is_empty());
    assert!(root.key_message().is_none());
    assert!(gate
        .poll(at + Duration::from_millis(100), |_| false, |_, _, _| true)
        .is_empty());
    let ready = gate.poll(at + Duration::from_millis(140), |_| false, |_, _, _| true);
    assert_eq!(ready.len(), 1);
    assert!(ready[0].2);
    let frame = RgbaImage::from_fn(8, 8, |x, y| {
        image::Rgba([(x * 30) as u8, (y * 30) as u8, 0, 255])
    });
    let workflow = Workflow {
        steps: vec![
            Step {
                enabled: true,
                delay_ms: 0,
                action: Action::KeySequence {
                    keys: vec![0x74, 0x73],
                    interval_ms: 10,
                    mode: KeyMode::Hold,
                    hold_ms: 50,
                },
            },
            Step::new(Action::Find {
                templates: vec![Picture::from_image("test".into(), &frame).unwrap()],
                threshold: 950,
                timeout_ms: 1000,
                poll_ms: 100,
                region: None,
            }),
        ],
    };
    let mut frames = 0;
    let outcome = execute_with_capture(
        &workflow,
        &rx,
        &binding,
        binding.snapshot().unwrap(),
        &Arc::new(OutputGate::default()),
        &RwLock::new(String::new()),
        42,
        |_, _| {
            frames += 1;
            let events: Vec<_> = std::iter::from_fn(|| root.key_message())
                .map(|m| (m.message, m.wParam.0))
                .collect();
            assert_eq!(
                events,
                [
                    (WM_KEYDOWN, 0x74),
                    (WM_KEYDOWN, 0x73),
                    (WM_KEYUP, 0x73),
                    (WM_KEYUP, 0x74)
                ]
            );
            Ok(frame.clone())
        },
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert_eq!(frames, 1);
}

#[test]
fn clicks_default_to_100ms_move_wait_and_migrate_old_selectors_to_automatic() {
    let old: ClickOptions =
        serde_json::from_str(r#"{"method":"Synchronous","target":"Root","hold_ms":40}"#).unwrap();
    assert_eq!(old.method, ClickMethod::Auto);
    assert_eq!(old.target, MouseTarget::Child);
    assert_eq!(old.move_wait_ms, 100);
    let mouse: Action =
        serde_json::from_str(r#"{"Mouse":{"x":10,"y":20,"kind":"LeftClick"}}"#).unwrap();
    assert!(matches!(mouse, Action::Mouse { click, .. } if click.move_wait_ms==100));
    let image: Action = serde_json::from_str(r#"{"ImageClick":{"templates":[],"threshold":950,"timeout_ms":0,"poll_ms":100,"region":null}}"#).unwrap();
    assert!(matches!(image, Action::ImageClick { click, .. } if click.move_wait_ms==100));
    let configured = ClickOptions {
        move_wait_ms: 250,
        ..old
    };
    let saved = serde_json::to_string(&configured).unwrap();
    assert!(!saved.contains("method") && !saved.contains("target"));
    assert_eq!(
        serde_json::from_str::<ClickOptions>(&saved).unwrap(),
        configured
    );
}

#[test]
fn recorded_keys_use_down_up_and_hold_for_requested_duration() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::*};
    let root = HiddenWindow::create(HWND::default());
    let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
    let (_tx, rx) = std::sync::mpsc::channel();
    let step = |keys, mode, hold_ms| Step {
        enabled: true,
        delay_ms: 0,
        action: Action::KeySequence {
            keys,
            mode,
            hold_ms,
            interval_ms: 0,
        },
    };
    let started = Instant::now();
    let outcome = execute_task(
        &Workflow {
            steps: vec![
                step(vec![0x41, 0x42], KeyMode::Tap, 1000),
                step(vec![0x43], KeyMode::Hold, 70),
                step(vec![0x44], KeyMode::Down, 1000),
                step(vec![0x45], KeyMode::Tap, 1000),
                step(vec![0x44], KeyMode::Up, 1000),
                step(vec![0x46], KeyMode::Down, 1000),
            ],
        },
        &rx,
        &binding,
        binding.snapshot().unwrap(),
        &Arc::new(OutputGate::default()),
        &RwLock::new(String::new()),
        0,
    );
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert!(started.elapsed() >= Duration::from_millis(70));
    let events: Vec<_> = std::iter::from_fn(|| root.key_message())
        .map(|m| (m.message, m.wParam.0))
        .collect();
    assert_eq!(
        events,
        vec![
            (WM_KEYDOWN, 0x41),
            (WM_KEYUP, 0x41),
            (WM_KEYDOWN, 0x42),
            (WM_KEYUP, 0x42),
            (WM_KEYDOWN, 0x43),
            (WM_KEYUP, 0x43),
            (WM_KEYDOWN, 0x44),
            (WM_KEYDOWN, 0x45),
            (WM_KEYUP, 0x45),
            (WM_KEYUP, 0x44),
            (WM_KEYDOWN, 0x46),
            (WM_KEYUP, 0x46)
        ]
    );
    let mut msg = MSG::default();
    assert!(!unsafe { PeekMessageW(&mut msg, root.0, WM_CHAR, WM_CHAR, PM_REMOVE) }.as_bool());
}

#[test]
fn cancelling_key_hold_releases_key_without_waiting_full_duration() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::*};
    let root = HiddenWindow::create(HWND::default());
    let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        tx.send(AppCommand::StopWorkflow).unwrap();
    });
    let start = Instant::now();
    let outcome = execute_task(
        &Workflow {
            steps: vec![Step::new(Action::KeySequence {
                keys: vec![0x41],
                mode: KeyMode::Hold,
                hold_ms: 10_000,
                interval_ms: 0,
            })],
        },
        &rx,
        &binding,
        binding.snapshot().unwrap(),
        &Arc::new(OutputGate::default()),
        &RwLock::new(String::new()),
        0,
    );
    stop.join().unwrap();
    assert!(outcome.result.is_err());
    assert!(start.elapsed() < Duration::from_secs(2));
    let events: Vec<_> = std::iter::from_fn(|| root.key_message())
        .map(|m| m.message)
        .collect();
    assert_eq!(events, vec![WM_KEYDOWN, WM_KEYUP]);
}

#[test]
fn failure_after_key_down_still_releases_original_recipient() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::*};
    let root = HiddenWindow::create(HWND::default());
    let child = HiddenWindow::create(root.0);
    let binding = Arc::new(WindowBinding::for_hidden_window(root.0, child.0));
    let (_tx, rx) = std::sync::mpsc::channel();
    let make = |mode| {
        Step::new(Action::KeySequence {
            keys: vec![0x41],
            mode,
            hold_ms: 1000,
            interval_ms: 0,
        })
    };
    let outcome = execute_task(
        &Workflow {
            steps: vec![
                make(KeyMode::Down),
                Step::new(Action::Mouse {
                    x: 1000,
                    y: 1000,
                    kind: MouseKind::LeftClick,
                    click: ClickOptions::background_test(),
                }),
            ],
        },
        &rx,
        &binding,
        binding.snapshot().unwrap(),
        &Arc::new(OutputGate::default()),
        &RwLock::new(String::new()),
        0,
    );
    assert!(outcome.result.is_err());
    assert_eq!(child.key_message().unwrap().message, WM_KEYDOWN);
    assert_eq!(child.key_message().unwrap().message, WM_KEYUP);
    assert!(root.key_message().is_none());
}

#[test]
fn key_flow_rejects_partial_invalid_sequences_before_any_output() {
    let step = |keys, mode| {
        Step::new(Action::KeySequence {
            keys,
            mode,
            hold_ms: 1000,
            interval_ms: 0,
        })
    };
    for mode in [KeyMode::Hold, KeyMode::Down, KeyMode::Up] {
        assert!(Workflow {
            steps: vec![step(vec![65, 65], mode)]
        }
        .validate()
        .is_err());
    }
    assert!(Workflow {
        steps: vec![step(vec![65, 65], KeyMode::Tap)]
    }
    .validate()
    .is_ok());
    assert!(Workflow {
        steps: vec![step(vec![65], KeyMode::Up)]
    }
    .validate_key_flow()
    .is_err());
    assert!(Workflow {
        steps: vec![step(vec![65], KeyMode::Down), step(vec![65], KeyMode::Tap)]
    }
    .validate_key_flow()
    .is_err());
    assert!(Workflow {
        steps: vec![
            step(vec![65], KeyMode::Down),
            step(vec![65], KeyMode::Up),
            step(vec![65], KeyMode::Tap)
        ]
    }
    .validate_key_flow()
    .is_ok());
}

#[test]
fn native_hidden_edit_preserves_fourth_line_then_click_first_line_input_order() {
    use windows::{
        core::w,
        Win32::{
            Foundation::*,
            UI::{HiDpi::*, WindowsAndMessaging::*},
        },
    };
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || unsafe {
        let dpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let root = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("hidden order test"),
            WS_POPUP,
            0,
            0,
            600,
            260,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("EDIT"),
            w!("first line\r\nsecond line\r\nthird line\r\n"),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x0004),
            0,
            0,
            290,
            240,
            root,
            None,
            None,
            None,
        )
        .unwrap();
        let second = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE,
            300,
            0,
            280,
            240,
            root,
            None,
            None,
            None,
        )
        .unwrap();
        let length = GetWindowTextLengthW(edit) as usize;
        SendMessageW(edit, 0x00B1, WPARAM(length), LPARAM(length as isize)); // caret at fourth line
        let point = SendMessageW(edit, 0x00D6, WPARAM(2), LPARAM(0)).0 as u32;
        ready_tx
            .send((
                root.0 as isize,
                edit.0 as isize,
                (point & 0xffff) as i32,
                (point >> 16) as i32 + 4,
                second.0 as isize,
            ))
            .unwrap();
        let mut msg = MSG::default();
        while stop_rx.try_recv().is_err() {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!IsWindowVisible(root).as_bool());
        DestroyWindow(root).unwrap();
        SetThreadDpiAwarenessContext(dpi);
    });
    let (root, edit, x, y, second) = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let result = std::panic::catch_unwind(|| {
        let binding = Arc::new(WindowBinding::for_hidden_window(
            HWND(root as *mut _),
            HWND(edit as *mut _),
        ));
        let (_tx, rx) = std::sync::mpsc::channel();
        let keys = || Step {
            enabled: true,
            delay_ms: 0,
            action: Action::Keys {
                value: "ABCDEFG".into(),
                text: true,
                interval_ms: 0,
            },
        };
        let outcome = execute_task(
            &Workflow {
                steps: vec![
                    keys(),
                    Step {
                        enabled: true,
                        delay_ms: 0,
                        action: Action::Mouse {
                            click: ClickOptions::background_test(),
                            x,
                            y,
                            kind: MouseKind::LeftClick,
                        },
                    },
                    keys(),
                ],
            },
            &rx,
            &binding,
            binding.snapshot().unwrap(),
            &Arc::new(OutputGate::default()),
            &RwLock::new(String::new()),
            0,
        );
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut text = String::new();
        while Instant::now() < deadline {
            let mut buf = [0u16; 256];
            let len = unsafe { GetWindowTextW(HWND(edit as *mut _), &mut buf) };
            text = String::from_utf16_lossy(&buf[..len as usize]);
            if text.matches("ABCDEFG").count() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let lines: Vec<_> = text.split("\r\n").collect();
        assert_eq!(lines.len(), 4, "{text:?}");
        assert!(lines[0].contains("ABCDEFG"), "{text:?}");
        assert_eq!(lines[3], "ABCDEFG");
        assert_eq!(text.matches("ABCDEFG").count(), 2);
        // A click on another input control routes subsequent keyboard events to it,
        // even when the real thread focus remains on the original control.
        unsafe {
            SetWindowTextW(HWND(edit as *mut _), w!("")).unwrap();
        }
        let outcome = execute_task(
            &Workflow {
                steps: vec![
                    keys(),
                    Step {
                        enabled: true,
                        delay_ms: 0,
                        action: Action::Mouse {
                            click: ClickOptions::background_test(),
                            x: 320,
                            y: 10,
                            kind: MouseKind::LeftClick,
                        },
                    },
                    keys(),
                ],
            },
            &rx,
            &binding,
            binding.snapshot().unwrap(),
            &Arc::new(OutputGate::default()),
            &RwLock::new(String::new()),
            0,
        );
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
        let deadline = Instant::now() + Duration::from_secs(2);
        let read = |hwnd| {
            let mut buf = [0u16; 128];
            let len = unsafe { GetWindowTextW(HWND(hwnd as *mut _), &mut buf) };
            String::from_utf16_lossy(&buf[..len as usize])
        };
        while Instant::now() < deadline && read(second) != "ABCDEFG" {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(read(edit), "ABCDEFG");
        assert_eq!(read(second), "ABCDEFG");
    });
    let _ = stop_tx.send(());
    thread.join().unwrap();
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[test]
fn task_repeat_defaults_are_once_for_new_and_legacy_configs() {
    assert_eq!(Task::default().repeat_count, 1);
    assert_eq!(Task::default().start_delay_ms, 0);
    let book: TaskBook =
        serde_json::from_str(r#"{"tasks":[{"id":1,"interval_ms":1000}]}"#).unwrap();
    assert_eq!(book.tasks[0].repeat_count, 1);
    assert_eq!(book.tasks[0].start_delay_ms, 0);
    let mut task = book.tasks[0].clone();
    task.repeat_count = 3;
    task.start_delay_ms = 250;
    let restored: Task = serde_json::from_slice(&serde_json::to_vec(&task).unwrap()).unwrap();
    assert_eq!(restored, task);
}

#[test]
fn legacy_migration_merges_only_explicit_enabled_left_clicks() {
    for (find_enabled, click_enabled, right, delay, merge) in [
        (true, true, false, 0, true),
        (true, true, false, 100, false),
        (true, false, false, 0, false),
        (true, true, true, 0, false),
        (false, true, false, 0, false),
    ] {
        let old = Workflow {
            steps: vec![
                Step {
                    enabled: find_enabled,
                    delay_ms: delay,
                    action: Action::Find {
                        templates: vec![],
                        threshold: 950,
                        timeout_ms: 1000,
                        poll_ms: 100,
                        region: None,
                    },
                },
                Step {
                    enabled: click_enabled,
                    delay_ms: 250,
                    action: Action::Click {
                        matched: true,
                        x: 0,
                        y: 0,
                        right,
                    },
                },
            ],
        };
        let book: TaskBook = serde_json::from_value(serde_json::to_value(&old).unwrap()).unwrap();
        let task = &book.tasks[0];
        if merge {
            assert_eq!(task.steps.len(), 1);
            assert_eq!(task.steps[0].delay_ms, 250);
            assert!(matches!(task.steps[0].action, Action::ImageClick { .. }));
        } else {
            assert_eq!(task.steps, old.steps);
        }
    }
    let old = Workflow {
        steps: vec![Step::new(Action::Find {
            templates: vec![],
            threshold: 950,
            timeout_ms: 1000,
            poll_ms: 100,
            region: None,
        })],
    };
    let book: TaskBook = serde_json::from_value(serde_json::to_value(&old).unwrap()).unwrap();
    assert_eq!(book.tasks[0].steps, old.steps);
    let book: TaskBook = serde_json::from_str(r#"{"tasks":[{"id":1},{"id":1},{"id":0}]}"#).unwrap();
    let ids: std::collections::BTreeSet<_> = book.tasks.iter().map(|t| t.id).collect();
    assert_eq!(ids.len(), 3);
    assert!(!ids.contains(&0));
}

#[test]
fn executing_task_defers_other_task_commands_and_stops_independently() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::Foundation::HWND;
    let root = HiddenWindow::create(HWND::default());
    let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
    let (tx, rx) = std::sync::mpsc::channel();
    let expected = [
        AppCommand::StartTask(2),
        AppCommand::StopTask(2),
        AppCommand::RunTaskOnce(3),
        AppCommand::RunWorkflowStep(4, 0),
        AppCommand::StartWorkflow,
    ];
    for command in expected {
        tx.send(command).unwrap();
    }
    tx.send(AppCommand::StopTask(1)).unwrap();
    let outcome = execute_task(
        &Workflow {
            steps: vec![Step::new(Action::Keys {
                value: "A".into(),
                text: true,
                interval_ms: 0,
            })],
        },
        &rx,
        &binding,
        binding.snapshot().unwrap(),
        &Arc::new(OutputGate::default()),
        &RwLock::new(String::new()),
        1,
    );
    assert_eq!(outcome.pending, expected);
    assert!(outcome.result.is_err());
    assert!(!outcome.stop_all && !outcome.exit);
}

#[test]
fn config_roundtrip_keeps_templates_and_old_configs_work() {
    let legacy: crate::config::Config = serde_json::from_str("{}").unwrap();
    assert!(legacy.workflow.tasks.is_empty());
    let image = RgbaImage::from_fn(7, 9, |x, y| {
        image::Rgba([(x * 30) as u8, (y * 20) as u8, 0, 255])
    });
    let workflow = Workflow {
        steps: vec![
            Step::new(Action::Find {
                templates: vec![Picture::from_image("E".into(), &image).unwrap()],
                threshold: 950,
                timeout_ms: 3000,
                poll_ms: 150,
                region: None,
            }),
            Step::new(Action::Click {
                matched: true,
                x: 0,
                y: 0,
                right: false,
            }),
        ],
    };
    workflow.validate().unwrap();
    let restored: Workflow =
        serde_json::from_slice(&serde_json::to_vec(&workflow).unwrap()).unwrap();
    assert_eq!(workflow, restored);
}

#[test]
fn keyboard_then_image_click_uses_one_frame_and_posts_exact_center_to_hidden_window() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::UI::HiDpi::*;
    use windows::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
    struct RestoreDpi(DPI_AWARENESS_CONTEXT);
    impl Drop for RestoreDpi {
        fn drop(&mut self) {
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
    let _dpi = RestoreDpi(unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    });
    let root = HiddenWindow::create(HWND::default());
    let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
    let (_tx, rx) = std::sync::mpsc::channel();
    let size = platform::client_size(binding.snapshot().unwrap().target()).unwrap();
    let mut frame = RgbaImage::from_pixel(size.0, size.1, image::Rgba([255, 255, 255, 255]));
    // Seven distinct five-pixel glyphs; E and EF preserve their exact pixels.
    for index in 0..7u32 {
        for y in 0..9u32 {
            for x in 0..4u32 {
                if x == 0 || y == 0 || (index * 7 + y * 3 + x * 5) % 11 < 4 {
                    frame.put_pixel(index * 5 + x, 12 + y, image::Rgba([0, 0, 0, 255]));
                }
            }
        }
    }
    for (name, width) in [("E", 4), ("EF", 9)] {
        let picture = image::imageops::crop_imm(&frame, 20, 12, width, 9).to_image();
        let workflow = Workflow {
            steps: vec![
                Step {
                    enabled: true,
                    delay_ms: 0,
                    action: Action::Keys {
                        value: "ABCDEFG".into(),
                        text: true,
                        interval_ms: 0,
                    },
                },
                Step {
                    enabled: true,
                    delay_ms: 0,
                    action: Action::ImageClick {
                        click: ClickOptions::background_test(),
                        templates: vec![Picture::from_image(name.into(), &picture).unwrap()],
                        threshold: 999,
                        timeout_ms: 0,
                        poll_ms: 50,
                        region: None,
                    },
                },
            ],
        };
        let mut captures = 0;
        let outcome = platform::accessibility::with_busy_provider(|| {
            execute_with_capture(
                &workflow,
                &rx,
                &binding,
                binding.snapshot().unwrap(),
                &Arc::new(OutputGate::default()),
                &RwLock::new(String::new()),
                1,
                |_, check| {
                    check()?;
                    captures += 1;
                    let mut text = String::new();
                    let mut message = MSG::default();
                    while unsafe {
                        PeekMessageW(&mut message, root.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool()
                    } {
                        text.push(char::from_u32(message.wParam.0 as u32).unwrap());
                    }
                    assert_eq!(text, "ABCDEFG");
                    Ok(frame.clone())
                },
            )
        });
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
        assert_eq!(captures, 1, "image event must click without recapturing");
        for expected in [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP] {
            let mut message = MSG::default();
            assert!(unsafe {
                PeekMessageW(&mut message, root.0, WM_MOUSEFIRST, WM_MOUSELAST, PM_REMOVE).as_bool()
            });
            assert_eq!(message.message, expected);
            assert_eq!(message.lParam.0, ((16 << 16) | (20 + width / 2)) as isize);
        }
        let image_only = Workflow {
            steps: vec![workflow.steps[1].clone()],
        };
        let status = RwLock::new(String::new());
        let failure = execute_with_capture(
            &image_only,
            &rx,
            &binding,
            binding.snapshot().unwrap(),
            &Arc::new(OutputGate::default()),
            &status,
            2,
            |_, _| {
                Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                    0x800700AAu32 as i32,
                ))
                .into())
            },
        );
        let error = failure.result.unwrap_err();
        assert!(format!("{error:#}").contains("识图截图阶段失败"));
        assert!(
            status.read().contains("800700AA"),
            "original HRESULT must reach the visible error"
        );
        let mut message = MSG::default();
        assert!(
            !unsafe {
                PeekMessageW(&mut message, root.0, WM_MOUSEFIRST, WM_MOUSELAST, PM_REMOVE).as_bool()
            },
            "failed capture must never queue a click"
        );
        assert!(!unsafe { IsWindowVisible(root.0).as_bool() });
    }
}

#[test]
fn stale_match_cannot_be_used_after_input_or_click() {
    let workflow = Workflow {
        steps: vec![Step::new(Action::Click {
            matched: true,
            x: 0,
            y: 0,
            right: false,
        })],
    };
    assert!(workflow.validate().is_err());
    assert_eq!(
        parse_keys("A B ENTER F24 LEFT").unwrap(),
        vec![65, 66, 13, 135, 37]
    );
    assert!(parse_keys("ABCDEFG").is_err());
}

#[test]
fn exclusive_workflow_blocks_generated_input_and_releases_on_drop() {
    let gate = Arc::new(OutputGate::default());
    let lease = gate.begin_workflow().unwrap();
    assert!(!gate.auto_down(65, || panic!("overlap")).unwrap());
    assert!(!gate.reserve_chord(&[65, 66], true));
    gate.manual(65, true);
    assert!(!gate.repeat(65, || panic!("overlap")).unwrap());
    gate.manual(65, false);
    drop(lease);
    assert!(gate.auto_down(65, || Ok(())).unwrap());
    assert!(gate.begin_workflow().is_err());
    gate.auto_up(65, || Ok(())).unwrap();
    assert!(gate.begin_workflow().is_ok());
}

#[test]
fn stop_during_text_input_and_binding_loss_prevent_later_output() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
    for change_binding in [false, true] {
        let root = HiddenWindow::create(HWND::default());
        let child = HiddenWindow::create(root.0);
        let binding = Arc::new(WindowBinding::for_hidden_window(root.0, child.0));
        let snapshot = binding.snapshot().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let output = Arc::new(OutputGate::default());
        let status = RwLock::new(String::new());
        let stopper = binding.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            if change_binding {
                stopper.clear();
            } else {
                tx.send(AppCommand::Stop).unwrap();
            }
            tx
        });
        let started = Instant::now();
        execute(
            &Workflow {
                steps: vec![Step::new(Action::Keys {
                    value: "ABCDEFG".into(),
                    text: true,
                    interval_ms: 500,
                })],
            },
            &rx,
            &binding,
            snapshot,
            &output,
            &status,
        );
        let _sender = thread.join().unwrap();
        assert!(started.elapsed() < Duration::from_millis(300));
        let mut msg = MSG::default();
        assert!(unsafe { PeekMessageW(&mut msg, child.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool() });
        assert_eq!(msg.wParam.0, usize::from(b'A'));
        assert!(!unsafe { PeekMessageW(&mut msg, child.0, WM_CHAR, WM_CHAR, PM_REMOVE).as_bool() });
        assert!(output.begin_workflow().is_ok());
    }
}

/// Real GDI text, native edit child, GDI/PrintWindow and posted mouse messages.
/// Explicit opt-in; creates a visible non-activating fixture. Do not run during background-only work.
#[test]
#[ignore = "requires explicit permission for a visible native capture fixture"]
fn native_text_capture_match_click() {
    use std::sync::mpsc;
    use windows::{
        core::w,
        Win32::{
            Foundation::*,
            Graphics::Gdi::*,
            UI::{HiDpi::*, WindowsAndMessaging::*},
        },
    };
    let (ready_tx, ready_rx) = mpsc::channel();
    let (stop_tx, stop_rx) = mpsc::channel();
    let target_thread = std::thread::spawn(move || unsafe {
        let old_dpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let root = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("AutoKey isolated workflow verification"),
            WS_POPUP | WS_BORDER,
            80,
            80,
            640,
            220,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x0004),
            10,
            10,
            610,
            180,
            root,
            None,
            None,
            None,
        )
        .unwrap();
        SendMessageW(
            edit,
            WM_SETFONT,
            WPARAM(GetStockObject(SYSTEM_FIXED_FONT).0 as usize),
            LPARAM(1),
        );
        let _ = ShowWindow(root, SW_SHOWNOACTIVATE);
        let _ = UpdateWindow(root);
        ready_tx.send((root.0 as isize, edit.0 as isize)).unwrap();
        let mut msg = MSG::default();
        while stop_rx.try_recv().is_err() {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        DestroyWindow(root).unwrap();
        SetThreadDpiAwarenessContext(old_dpi);
    });
    let (root, edit) = ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let old_dpi =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let result = std::panic::catch_unwind(|| {
        let binding = Arc::new(WindowBinding::for_hidden_window(
            HWND(root as *mut _),
            HWND(edit as *mut _),
        ));
        let snapshot = binding.snapshot().unwrap();
        let (_commands, rx) = mpsc::channel();
        let output = Arc::new(OutputGate::default());
        let status = RwLock::new(String::new());
        let input = Step::new(Action::Keys {
            value: "ABCDEFG".into(),
            text: true,
            interval_ms: 2,
        });
        assert!(!execute(
            &Workflow {
                steps: vec![input.clone()]
            },
            &rx,
            &binding,
            snapshot.clone(),
            &output,
            &status
        ));
        assert!(status.read().contains("已完成"), "{}", status.read());
        let mut value = [0u16; 32];
        unsafe {
            GetWindowTextW(HWND(edit as *mut _), &mut value);
        }
        assert!(String::from_utf16_lossy(&value).starts_with("ABCDEFG"));
        std::thread::sleep(Duration::from_millis(150));
        let start = Instant::now();
        let frame = platform::capture(&binding, &snapshot, || Ok(())).unwrap();
        let capture_ms = start.elapsed().as_secs_f64() * 1000.0;
        let out = std::env::temp_dir().join("autokey-workflow-evidence");
        std::fs::create_dir_all(&out).unwrap();
        frame.save(out.join("native-ABCDEFG.png")).unwrap();
        // Query the edit's actual character positions instead of assuming font/DPI.
        let char_point = |index: usize| unsafe {
            let value =
                SendMessageW(HWND(edit as *mut _), 0x00D6, WPARAM(index), LPARAM(0)).0 as u32;
            let mut p = POINT {
                x: (value & 0xffff) as i32,
                y: (value >> 16) as i32,
            };
            assert!(ClientToScreen(HWND(edit as *mut _), &mut p).as_bool());
            assert!(ScreenToClient(HWND(root as *mut _), &mut p).as_bool());
            p
        };
        let mut templates = Vec::new();
        for (name, index, count) in [("E", 4, 1), ("EF", 4, 2), ("BCD", 1, 3)] {
            let left = char_point(index);
            let right = char_point(index + count);
            let width = (right.x - left.x) as u32;
            let image = image::imageops::crop_imm(&frame, left.x as u32, left.y as u32, width, 16)
                .to_image();
            let picture = Picture::from_image(name.into(), &image).unwrap();
            image
                .save(out.join(format!("template-{name}.png")))
                .unwrap();
            let prepared = vision::Template::new(&image).unwrap();
            let started = Instant::now();
            let hit = prepared.find(&frame, 950, || Ok(())).unwrap().unwrap();
            eprintln!("native {name}: capture={capture_ms:.2}ms match={:.2}ms score={:.6} hit=({}, {}) expected=({}, {}) ambiguous={}",started.elapsed().as_secs_f64()*1000.0,hit.score,hit.x,hit.y,left.x,left.y,hit.ambiguous);
            assert!(!hit.ambiguous, "{name}");
            assert_eq!((hit.x, hit.y), (left.x as u32, left.y as u32));
            templates.push(picture);
        }
        // Each complete run starts from an empty Edit and clicks the matched E/EF center.
        for picture in templates.iter().take(2) {
            unsafe {
                SetWindowTextW(HWND(edit as *mut _), w!("")).unwrap();
            }
            let workflow = Workflow {
                steps: vec![
                    input.clone(),
                    Step::new(Action::ImageClick {
                        click: ClickOptions::background_test(),
                        templates: vec![picture.clone()],
                        threshold: 950,
                        timeout_ms: 5000,
                        poll_ms: 100,
                        region: None,
                    }),
                ],
            };
            execute(&workflow, &rx, &binding, snapshot.clone(), &output, &status);
            assert!(status.read().contains("已完成"), "{}", status.read());
            let selection = unsafe {
                SendMessageW(HWND(edit as *mut _), 0x00B0, WPARAM(0), LPARAM(0)).0 as u32
            };
            eprintln!(
                "native {} chain: {}; caret={}",
                picture.name,
                status.read(),
                selection & 0xffff
            );
            assert!(
                (4..=6).contains(&(selection & 0xffff)),
                "click did not reach Edit: {selection}"
            );
        }
        // Same template at two positions must fail closed.
        unsafe {
            SetWindowTextW(HWND(edit as *mut _), w!("ABCDEFG ABCDEFG")).unwrap();
        }
        std::thread::sleep(Duration::from_millis(100));
        let duplicate = platform::capture(&binding, &snapshot, || Ok(())).unwrap();
        duplicate.save(out.join("native-duplicate.png")).unwrap();
        let hit = vision::Template::new(&templates[0].decode().unwrap())
            .unwrap()
            .find(&duplicate, 950, || Ok(()))
            .unwrap()
            .unwrap();
        assert!(hit.ambiguous, "duplicate hit={hit:?}");
        // A restricted search disambiguates repeated text; coordinates stay client-relative.
        let prepared = vec![vision::Template::new(&templates[0].decode().unwrap()).unwrap()];
        let roi = Region {
            x: 45,
            y: 8,
            width: 20,
            height: 25,
        };
        let roi_hit = locate(
            &duplicate,
            &vision::Matcher::prepare(&prepared, 950).unwrap(),
            Some(roi),
            || Ok(()),
        )
        .unwrap()
        .unwrap();
        assert!(!roi_hit.ambiguous);
        assert_eq!((roi_hit.x, roi_hit.y), (50, 10));
        // Dense desktop-size scan, with real glyph template and no sampling/grid alignment shortcut.
        let mut large = RgbaImage::from_pixel(1920, 1080, image::Rgba([245, 245, 245, 255]));
        image::imageops::replace(&mut large, &templates[1].decode().unwrap(), 1387, 727);
        let prepared = vision::Template::new(&templates[1].decode().unwrap()).unwrap();
        let started = Instant::now();
        let hit = prepared.find(&large, 950, || Ok(())).unwrap().unwrap();
        eprintln!(
            "native 1920x1080 scan: {:.2}ms; additional rolling sums={} bytes",
            started.elapsed().as_secs_f64() * 1000.0,
            1920 * 16
        );
        assert_eq!((hit.x, hit.y), (1387, 727));
        assert!(!hit.ambiguous);

        eprintln!(
            "native chain and duplicate rejection passed; evidence={}",
            out.display()
        );
    });
    let _ = stop_tx.send(());
    target_thread.join().unwrap();
    unsafe {
        SetThreadDpiAwarenessContext(old_dpi);
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn image_wait_retries_capture_and_stale_frame_without_replaying_keys() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::Foundation::HWND;
    let root = HiddenWindow::create(HWND::default());
    let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
    let template = RgbaImage::from_fn(9, 9, |x, y| {
        image::Rgba([
            (x * 21) as u8,
            (y * 23) as u8,
            ((x * y * 7) % 256) as u8,
            255,
        ])
    });
    let workflow = Workflow {
        steps: vec![
            Step {
                enabled: true,
                delay_ms: 0,
                action: Action::KeySequence {
                    keys: vec![0x74],
                    mode: KeyMode::Tap,
                    hold_ms: 0,
                    interval_ms: 0,
                },
            },
            Step {
                enabled: true,
                delay_ms: 0,
                action: Action::Find {
                    templates: vec![Picture::from_image("target".into(), &template).unwrap()],
                    threshold: 900,
                    timeout_ms: 2000,
                    poll_ms: 50,
                    region: None,
                },
            },
        ],
    };
    let (_tx, rx) = std::sync::mpsc::channel();
    let mut captures = 0;
    let started = Instant::now();
    let result = execute_with_capture(
        &workflow,
        &rx,
        &binding,
        binding.snapshot().unwrap(),
        &Arc::new(OutputGate::default()),
        &RwLock::new(String::new()),
        4242,
        |_, check| {
            check()?;
            captures += 1;
            assert!(started.elapsed() >= Duration::from_millis(100));
            match captures {
                1 => anyhow::bail!("transient capture"),
                2 => Ok(RgbaImage::from_pixel(40, 40, image::Rgba([200; 4]))),
                _ => Ok(template.clone()),
            }
        },
    );
    assert!(result.result.is_ok(), "{:?}", result.result);
    assert_eq!(captures, 3);
    assert_eq!(root.key_message().unwrap().wParam.0, 0x74);
    assert_eq!(root.key_message().unwrap().wParam.0, 0x74);
    assert!(root.key_message().is_none());
}
