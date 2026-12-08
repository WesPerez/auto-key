use super::*;
use crate::workflow::vision::Template;
use image::{Rgba, RgbaImage};
fn picture(seed: u8) -> Picture {
    Picture::from_image(
        format!("模板{seed}"),
        &RgbaImage::from_fn(12, 9, |x, y| {
            let v = ((x * 31 + y * 79 + x * y * u32::from(seed)) % 256) as u8;
            Rgba([v, v, v, 255])
        }),
    )
    .unwrap()
}
#[test]
fn faint_pasted_image_survives_reload_and_matches_in_both_features() {
    let image = RgbaImage::from_fn(31, 23, |x, y| {
        let v = 240 + ((x * 17 + y * 13 + x * y) % 3) as u8;
        Rgba([v, v, v, 255])
    });
    let workflow = Template::new(&image).unwrap();
    let picture = Picture::for_monitor("faint".into(), &image).unwrap();
    let mut settings = Settings::default();
    let id = settings.add(picture).unwrap();
    let restored = serde_json::from_slice(&serde_json::to_vec(&settings).unwrap()).unwrap();
    let mut detector = Detector::prepare(&restored).unwrap();
    let mut frame = RgbaImage::from_pixel(80, 60, Rgba([20, 20, 20, 255]));
    assert!(detector
        .scan(frame.clone(), || Ok(()))
        .unwrap()
        .0
        .is_empty());
    image::imageops::replace(&mut frame, &image, 27, 17);
    assert_eq!(
        workflow
            .find(&frame, restored.threshold, || Ok(()))
            .unwrap()
            .unwrap()
            .center(),
        (42, 28)
    );
    let gray = frame.clone();
    assert_eq!(
        detector.scan(gray.clone(), || Ok(())).unwrap(),
        (vec![id], false)
    );
    assert_eq!(detector.scan(gray, || Ok(())).unwrap(), (vec![id], true));
    assert!(Picture::for_monitor(
        "blank".into(),
        &RgbaImage::from_pixel(20, 20, Rgba([240; 4]))
    )
    .is_ok());
}
#[test]
fn shared_matcher_accepts_duplicate_locations_and_reuses_unchanged_frames() {
    let first = picture(3);
    let second = picture(19);
    let mut settings = Settings::default();
    let first_id = settings.add(first.clone()).unwrap();
    let second_id = settings.add(second.clone()).unwrap();
    settings.threshold = 999;
    let mut frame = RgbaImage::from_pixel(120, 70, Rgba([255, 255, 255, 255]));
    image::imageops::replace(&mut frame, &first.decode().unwrap(), 1, 4);
    image::imageops::replace(&mut frame, &first.decode().unwrap(), 40, 30);
    image::imageops::replace(&mut frame, &second.decode().unwrap(), 90, 50);
    assert!(
        Template::new(&first.decode().unwrap())
            .unwrap()
            .find(&frame, 999, || Ok(()))
            .unwrap()
            .unwrap()
            .ambiguous
    );
    let mut detector = Detector::prepare(&settings).unwrap();
    let gray = frame.clone();
    let (hits, cached) = detector.scan(gray.clone(), || Ok(())).unwrap();
    assert_eq!(hits, [first_id, second_id]);
    assert!(!cached);
    let mut checks = 0;
    assert_eq!(
        detector
            .scan(gray, || {
                checks += 1;
                Ok(())
            })
            .unwrap(),
        (hits.clone(), true)
    );
    assert_eq!(checks, 1);
    let blank = RgbaImage::from_pixel(120, 70, Rgba([255; 4]));
    assert_eq!(
        detector.scan(blank.clone(), || Ok(())).unwrap(),
        (vec![], false)
    );
    assert!(detector.scan(blank, || anyhow::bail!("cancelled")).is_err());
}
#[test]
fn template_settings_roundtrip_reorder_deduplicate_and_validate_without_keys() {
    let mut config = Config::default();
    let first = config.image_monitor.add(picture(1)).unwrap();
    let second = config.image_monitor.add(picture(2)).unwrap();
    assert_eq!(config.image_monitor.add(picture(1)).unwrap(), first);
    config.image_monitor.move_target(0, 2);
    assert_eq!(
        config
            .image_monitor
            .targets
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        [second, first]
    );
    assert!(config.validation_error().is_none());
    let saved = serde_json::to_vec(&config).unwrap();
    assert_eq!(config, serde_json::from_slice(&saved).unwrap());
    for target in &mut config.image_monitor.targets {
        target.enabled = false;
    }
    assert!(config.validation_error().is_some());
    assert!(serde_json::from_str::<Config>("{}")
        .unwrap()
        .image_monitor
        .targets
        .is_empty());
}
#[test]
fn monitor_stop_cancels_inflight_work_and_does_not_leave_a_polling_thread() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::Foundation::HWND;
    let root = HiddenWindow::create(HWND::default());
    let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
    let mut settings = Settings::default();
    settings.add(picture(1)).unwrap();
    let config = Arc::new(RwLock::new(Config {
        image_monitor: settings.clone(),
        ..Default::default()
    }));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let session = Session::start_with_capture(
        settings,
        "默认".into(),
        config,
        Arc::new(RwLock::new(Default::default())),
        Arc::new(Mutex::new(())),
        binding.clone(),
        binding.snapshot().unwrap(),
        move |_, _, check| {
            let _ = tx.try_send(());
            loop {
                check()?;
                thread::sleep(Duration::from_millis(5));
            }
        },
    )
    .unwrap();
    rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let started = Instant::now();
    drop(session);
    assert!(started.elapsed() < Duration::from_millis(250));
    assert!(root.key_message().is_none());
}
#[test]
fn alarm_wave_and_adaptive_wait_are_bounded_without_playing_audio() {
    let silent = beep_wave(0, 180);
    let audible = beep_wave(80, 180);
    assert_eq!(&silent[..4], b"RIFF");
    assert_eq!(silent.len(), 44 + 22050 * 180 / 1000 * 2);
    assert!(silent[44..].iter().all(|b| *b == 0));
    assert!(audible[44..].iter().any(|b| *b != 0));
    assert_eq!(beep_wave(80, 30).len(), 44 + 22050 * 30 / 1000 * 2);
    assert_eq!(
        scan_delay(500, Duration::from_millis(100), false),
        Duration::from_millis(400)
    );
    assert_eq!(
        scan_delay(250, Duration::from_millis(360), false),
        Duration::from_millis(250)
    );
    assert!(scan_delay(250, Duration::ZERO, true) >= Duration::from_secs(2));
    let stop = Stop::default();
    stop.stop();
    let started = Instant::now();
    stop.wait(Duration::from_secs(100));
    assert!(started.elapsed() < Duration::from_millis(100));
}

#[test]
fn alert_round_counts_once_and_waits_for_sound_plus_gap() {
    let mut settings = Settings {
        sound_ms: 3000,
        cooldown_ms: 1000,
        ..Default::default()
    };
    let start = Instant::now();
    assert!(AlertRound::new(&[], start, &settings).is_none());
    let round = AlertRound::new(&[2, 1, 2], start, &settings).unwrap();
    assert_eq!(round.hits, [1, 2]);
    assert_eq!(round.sound_until, start + Duration::from_secs(3));
    assert_eq!(round.resume_at(start), start + Duration::from_secs(4));
    let next = AlertRound::new(&[1, 2], round.resume_at(start), &settings).unwrap();
    assert_eq!(
        next.resume_at(next.sound_until),
        start + Duration::from_secs(8)
    );
    // Parameter edits apply to the next round, not a sound already in progress.
    settings.sound_ms = 100;
    settings.cooldown_ms = 250;
    assert_eq!(round.resume_at(start), start + Duration::from_secs(4));
    assert_eq!(
        round.resume_at(start + Duration::from_millis(3100)),
        start + Duration::from_millis(4100)
    );
    let changed = AlertRound::new(&[2], start + Duration::from_secs(4), &settings).unwrap();
    assert_eq!(
        changed.resume_at(changed.sound_until),
        start + Duration::from_millis(4350)
    );
}

#[test]
fn alert_round_suspends_capture_even_when_muted_and_stops_during_gap() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::Foundation::HWND;
    // All pixels and events stay in this hidden fixture; audio is disabled in tests.
    let root = HiddenWindow::create(HWND::default());
    let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
    let mut settings = Settings {
        sound: false,
        sound_ms: 300,
        cooldown_ms: 300,
        ..Default::default()
    };
    let template = picture(7);
    settings.add(template.clone()).unwrap();
    let frame = template.decode_monitor().unwrap();
    let config = Arc::new(RwLock::new(Config {
        image_monitor: settings.clone(),
        ..Default::default()
    }));
    let (tx, rx) = std::sync::mpsc::channel();
    let session = Session::start_with_capture(
        settings,
        "默认".into(),
        config,
        Arc::new(RwLock::new(Default::default())),
        Arc::new(Mutex::new(())),
        binding.clone(),
        binding.snapshot().unwrap(),
        move |_, _, _| {
            tx.send(Instant::now()).unwrap();
            Ok(frame.clone())
        },
    )
    .unwrap();
    let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        rx.recv_timeout(Duration::from_millis(450)).is_err(),
        "captured during sound/gap"
    );
    let second = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(second.duration_since(first) >= Duration::from_millis(600));
    assert!(rx.recv_timeout(Duration::from_millis(450)).is_err());
    let stopped = Instant::now();
    drop(session);
    assert!(stopped.elapsed() < Duration::from_millis(250));
    assert!(root.key_message().is_none());
}

#[test]
fn same_frame_checks_all_templates_and_cache_invalidates_on_pixel_change() {
    let mut settings = Settings::default();
    let ids: Vec<_> = [3, 9, 21]
        .into_iter()
        .map(|seed| settings.add(picture(seed)).unwrap())
        .collect();
    let mut frame = RgbaImage::from_pixel(90, 60, Rgba([255; 4]));
    image::imageops::replace(
        &mut frame,
        &settings.targets[2].picture.decode_monitor().unwrap(),
        60,
        35,
    );
    let mut detector = Detector::prepare(&settings).unwrap();
    let (hits, cached) = detector.scan(frame.clone(), || Ok(())).unwrap();
    assert!(!cached);
    assert!(hits.contains(&ids[2]));
    assert!(detector.scan(frame.clone(), || Ok(())).unwrap().1);
    frame.put_pixel(0, 0, Rgba([0, 0, 0, 255]));
    assert!(!detector.scan(frame.clone(), || Ok(())).unwrap().1);
    settings.targets[2].enabled = false;
    let mut changed = Detector::prepare(&settings).unwrap();
    assert!(!changed.scan(frame, || Ok(())).unwrap().0.contains(&ids[2]));
}

#[test]
fn stopping_a_slow_match_discards_result_and_prevents_overlapping_restarts() {
    let gate = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let worker_release = release.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let worker_gate = gate.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = thread::spawn(move || {
        run_detection(
            worker_gate,
            move || {
                tx.send(()).unwrap();
                while !worker_release.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(5));
                }
                42
            },
            &mut || {
                ensure!(!worker_stop.load(Ordering::Acquire), "stopped");
                Ok(())
            },
        )
    });
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    stop.store(true, Ordering::Release);
    let start = Instant::now();
    assert!(thread.join().unwrap().is_err());
    assert!(start.elapsed() < Duration::from_millis(250));
    assert!(gate.load(Ordering::Acquire));
    assert!(run_detection(
        gate.clone(),
        || panic!("must not overlap"),
        &mut || anyhow::bail!("restart cancelled")
    )
    .is_err());
    release.store(true, Ordering::Release);
    assert_eq!(run_detection(gate, || 7, &mut || Ok(())).unwrap(), 7);
}

#[test]
fn monitor_import_enforces_total_pixels_before_accepting_new_template() {
    let mut settings = Settings::default();
    settings
        .add(
            Picture::for_monitor(
                "one".into(),
                &RgbaImage::from_pixel(1000, 1000, Rgba([80; 4])),
            )
            .unwrap(),
        )
        .unwrap();
    let next = Picture::for_monitor(
        "two".into(),
        &RgbaImage::from_pixel(1001, 1000, Rgba([90; 4])),
    )
    .unwrap();
    assert!(settings
        .add(next)
        .unwrap_err()
        .to_string()
        .contains("200 万"));
    assert_eq!(settings.targets.len(), 1);
}

#[test]
fn ocr_file_loader_and_monitor_adapter_return_identical_scores_boxes_and_order() {
    use screen_watch_detector::{config::WatchConfig, detect::PreparedDetector};
    let directory = std::env::temp_dir().join(format!(
        "autokey-detector-parity-{}-{}",
        std::process::id(),
        fastrand::u64(..)
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let icon = image::load_from_memory(include_bytes!("../../tests/fixtures/paste-icon.png"))
        .unwrap()
        .to_rgba8();
    let wide = RgbaImage::from_fn(552, 171, |x, y| {
        Rgba([
            ((x * 29 + y * 17) % 256) as u8,
            ((x * 7 + y * 3) % 256) as u8,
            ((x * y + 19) % 256) as u8,
            255,
        ])
    });
    let faint = RgbaImage::from_fn(31, 23, |x, y| {
        let v = 240 + ((x * 17 + y * 13 + x * y) % 3) as u8;
        Rgba([v, v, v, 255])
    });
    let flat = RgbaImage::from_pixel(12, 12, Rgba([100, 140, 180, 255]));
    let mut settings = Settings::default();
    let mut targets = Vec::new();
    for (i, im) in [icon, wide, faint, flat].iter().enumerate() {
        let picture = Picture::for_monitor(format!("sample{i}"), im).unwrap();
        let id = settings.add(picture.clone()).unwrap();
        std::fs::write(directory.join(format!("{id}.png")), picture.png.as_slice()).unwrap();
        targets.push(serde_json::json!({"kind":"template","name":id.to_string(),"id":id.to_string(),"path":format!("{id}.png"),"threshold":0.9,"scales":1.0}));
    }
    let config: WatchConfig =
        serde_json::from_value(serde_json::json!({"targets":targets,"template_workers":2}))
            .unwrap();
    let reference = PreparedDetector::from_config(&config, &directory).unwrap();
    let mut adapter = Detector::prepare(&settings).unwrap();
    let mut frame = RgbaImage::from_pixel(800, 500, Rgba([2, 3, 4, 255]));
    for (i, t) in settings.targets.iter().enumerate() {
        image::imageops::replace(
            &mut frame,
            &t.picture.decode_monitor().unwrap(),
            17 + (i % 2) as i64 * 123,
            15 + (i / 2) as i64 * 221,
        );
    }
    for im in [frame, RgbaImage::from_pixel(800, 500, Rgba([2, 3, 4, 255]))] {
        let rgb = rgb_frame(im.clone());
        let expected = reference.run(&rgb);
        assert_eq!(adapter.prepared.as_ref().unwrap().run(&rgb), expected);
        let ids: Vec<u64> = expected
            .iter()
            .map(|m| m.target_id.parse().unwrap())
            .collect();
        assert_eq!(adapter.scan(im, || Ok(())).unwrap().0, ids);
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
#[ignore = "release benchmark; synthetic pixels only, no desktop"]
fn benchmark_migrated_detector_against_previous_matcher() {
    let mut settings = Settings::default();
    for seed in 1..=8 {
        settings.add(picture(seed)).unwrap();
    }
    let mut frame = RgbaImage::from_fn(1920, 1080, |x, y| {
        let v = ((x * 177 + y * 127 + (x * y) % 251) % 256) as u8;
        Rgba([v, v, v, 255])
    });
    for (i, t) in settings.targets.iter().enumerate() {
        image::imageops::replace(
            &mut frame,
            &t.picture.decode_monitor().unwrap(),
            101 + i as i64 * 177,
            77 + i as i64 * 101,
        );
    }
    let start = Instant::now();
    let mut detector = Detector::prepare(&settings).unwrap();
    let preparation = start.elapsed();
    let rgb = frame;
    let start = Instant::now();
    let (hits, _) = detector.scan(rgb.clone(), || Ok(())).unwrap();
    let scan = start.elapsed();
    assert_eq!(hits.len(), 8);
    let start = Instant::now();
    for _ in 0..50 {
        assert!(detector.scan(rgb.clone(), || Ok(())).unwrap().1);
    }
    println!("same-input 1920x1080 templates=8 new_ms={:.3} prepare_ms={:.3} cached_avg_ms={:.3} rgb_cache_bytes={} next_delay_ms={}",
        scan.as_secs_f64()*1000.0,preparation.as_secs_f64()*1000.0,start.elapsed().as_secs_f64()*20.0,rgb.len(),scan_delay(250,scan,false).as_millis());
}

#[test]
fn workflow_and_monitor_agree_for_color_faint_and_partially_covered_frames() {
    for image in [
        RgbaImage::from_fn(19, 17, |x, y| {
            Rgba([
                ((x * 37 + y * 7) % 256) as u8,
                ((x * y * 13) % 256) as u8,
                ((y * 41 + x * 3) % 256) as u8,
                255,
            ])
        }),
        RgbaImage::from_fn(31, 23, |x, y| {
            let v = 240 + ((x * 17 + y * 13 + x * y) % 3) as u8;
            Rgba([v, v, v, 255])
        }),
    ] {
        let mut settings = Settings::default();
        let id = settings
            .add(Picture::for_monitor("parity".into(), &image).unwrap())
            .unwrap();
        let click = Template::new(&image).unwrap();
        let mut monitor = Detector::prepare(&settings).unwrap();
        let mut frame = RgbaImage::from_pixel(160, 90, Rgba([70, 80, 90, 255]));
        image::imageops::replace(&mut frame, &image, 91, 43);
        // A floating panel in the opposite corner must not disable recognition.
        for y in 0..30 {
            for x in 0..40 {
                frame.put_pixel(x, y, Rgba([0, 0, 0, 0]));
            }
        }
        assert_eq!(monitor.scan(frame.clone(), || Ok(())).unwrap().0, vec![id]);
        let hit = click
            .find(&frame, settings.threshold, || Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!((hit.x, hit.y), (91, 43));
        assert!(!hit.ambiguous);
        // The same pixels under another app must never be actionable.
        for y in 43..43 + image.height() {
            for x in 91..91 + image.width() {
                frame.get_pixel_mut(x, y)[3] = 0;
            }
        }
        assert!(monitor.scan(frame.clone(), || Ok(())).unwrap().0.is_empty());
        assert!(click
            .find(&frame, settings.threshold, || Ok(()))
            .unwrap()
            .is_none());
    }
}

#[test]
fn masked_best_copy_does_not_hide_another_visible_match() {
    let picture = picture(13);
    let template = picture.decode().unwrap();
    let mut settings = Settings::default();
    let id = settings.add(picture).unwrap();
    let mut frame = RgbaImage::from_pixel(160, 90, Rgba([20, 30, 40, 255]));
    image::imageops::replace(&mut frame, &template, 7, 5);
    image::imageops::replace(&mut frame, &template, 107, 56);
    for y in 0..25 {
        for x in 0..30 {
            frame.get_pixel_mut(x, y)[3] = 0;
        }
    }
    let mut detector = Detector::prepare(&settings).unwrap();
    assert_eq!(detector.scan(frame.clone(), || Ok(())).unwrap().0, vec![id]);
    let hit = Template::new(&template)
        .unwrap()
        .find(&frame, 900, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!((hit.x, hit.y), (107, 56));
    assert!(!hit.ambiguous);
}

#[test]
fn noisy_target_uses_shared_reliable_search_and_keeps_tracking_current_pixels() {
    let image = RgbaImage::from_fn(64, 64, |x, y| {
        Rgba([
            30 + ((x * 37 + y * 11 + 71 * 17) % 190) as u8,
            20 + ((x * 13 + y * 41 + 71 * 29) % 200) as u8,
            40 + ((x * 23 + y * 29 + 71 * 31) % 180) as u8,
            255,
        ])
    });
    let mut changed = image.clone();
    for y in [0, 16, 32, 48, 63] {
        for x in [0, 16, 32, 48, 63] {
            for value in &mut changed.get_pixel_mut(x, y).0[..3] {
                *value = 255 - *value;
            }
        }
    }
    let mut settings = Settings {
        threshold: 980,
        ..Default::default()
    };
    let id = settings
        .add(Picture::for_monitor("noisy".into(), &image).unwrap())
        .unwrap();
    let mut detector = Detector::prepare(&settings).unwrap();
    let click = Template::new(&image).unwrap();
    let mut frame = RgbaImage::from_pixel(320, 180, Rgba([30, 45, 70, 255]));
    image::imageops::replace(&mut frame, &changed, 197, 97);
    for tick in 0..4 {
        frame.put_pixel(1, 1, Rgba([tick, 50, 70, 255]));
        assert_eq!(detector.scan(frame.clone(), || Ok(())).unwrap().0, vec![id]);
    }
    let hit = click.find(&frame, 980, || Ok(())).unwrap().unwrap();
    assert_eq!((hit.x, hit.y), (197, 97));
    assert!(hit.score > 0.98 && !hit.ambiguous);
}

#[test]
fn stationary_target_revalidates_current_pixels_while_background_changes() {
    let picture = picture(17);
    let target = picture.decode().unwrap();
    let mut settings = Settings::default();
    let id = settings.add(picture).unwrap();
    let mut frame = RgbaImage::from_pixel(180, 120, Rgba([35, 50, 70, 255]));
    image::imageops::replace(&mut frame, &target, 129, 79);
    let mut detector = Detector::prepare(&settings).unwrap();
    assert_eq!(detector.scan(frame.clone(), || Ok(())).unwrap().0, vec![id]);
    for tick in 1..12 {
        // A blinking/ticking area elsewhere prevents whole-frame cache hits.
        frame.put_pixel(tick, 2, Rgba([tick as u8, 230, 42, 255]));
        assert_eq!(
            detector.scan(frame.clone(), || Ok(())).unwrap(),
            (vec![id], false)
        );
    }
    for y in 79..79 + target.height() {
        for x in 129..129 + target.width() {
            frame.put_pixel(x, y, Rgba([35, 50, 70, 255]));
        }
    }
    assert!(
        detector.scan(frame, || Ok(())).unwrap().0.is_empty(),
        "must never replay a stale hit"
    );
}

#[test]
#[ignore = "isolated wall-clock timing; other tests share the workflow output gate"]
fn three_second_alert_one_second_gap_resumes_near_four_seconds_on_changing_frame() {
    use crate::input::tests::HiddenWindow;
    use windows::Win32::Foundation::HWND;
    let root = HiddenWindow::create(HWND::default());
    let binding = Arc::new(WindowBinding::for_hidden_window(root.0, root.0));
    let target = picture(23);
    let image = target.decode().unwrap();
    let mut settings = Settings {
        sound: false,
        sound_ms: 3000,
        cooldown_ms: 1000,
        ..Default::default()
    };
    settings.add(target).unwrap();
    let config = Arc::new(RwLock::new(Config {
        image_monitor: settings.clone(),
        ..Default::default()
    }));
    let (tx, rx) = std::sync::mpsc::channel();
    let mut tick = 0;
    let session = Session::start_with_capture(
        settings,
        "默认".into(),
        config,
        Arc::new(RwLock::new(Default::default())),
        Arc::new(Mutex::new(())),
        binding.clone(),
        binding.snapshot().unwrap(),
        move |_, _, check| {
            check()?;
            tick += 1;
            let mut frame = RgbaImage::from_pixel(120, 70, Rgba([tick, 80, 100, 255]));
            image::imageops::replace(&mut frame, &image, 73, 41);
            tx.send(Instant::now()).unwrap();
            Ok(frame)
        },
    )
    .unwrap();
    let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let second = rx.recv_timeout(Duration::from_secs(6)).unwrap();
    let third = rx.recv_timeout(Duration::from_secs(6)).unwrap();
    for gap in [second.duration_since(first), third.duration_since(second)] {
        assert!(
            gap >= Duration::from_secs(4) && gap < Duration::from_millis(5500),
            "cycle was {gap:?}"
        );
    }
    drop(session);
    assert!(root.key_message().is_none());
}
