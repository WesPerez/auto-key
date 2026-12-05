use super::*;
use crate::input::tests::HiddenWindow;
use std::collections::BTreeMap;
use std::sync::mpsc::channel;
use windows::Win32::UI::WindowsAndMessaging::{WM_KEYDOWN, WM_KEYUP};

const MAIN: u16 = b'S' as u16;
const A: u16 = b'A' as u16;
const D: u16 = b'D' as u16;
const G: u16 = b'G' as u16;
const OTHER: &[u8] = b"1234567890BCEFHJKLM";
const SAMPLE: Duration = Duration::from_secs(6);
const PROFILE_DELAYS: [u32; 10] = [
    300, 500, 1000, 10_000, 10_000, 10_000, 50_000, 50_000, 50_000, 50_000,
];

#[derive(Default)]
struct KeyEvents {
    down: Vec<Duration>,
    repeat: usize,
    up: usize,
}

fn measure(
    manual: bool,
    independent: bool,
    g_minimum: u32,
    others: &[u8],
) -> BTreeMap<u16, KeyEvents> {
    let config = Config {
        independent_loop: independent,
        global_random_delay: 0,
        timing_variation_level: 0,
        ..Config::default()
    };
    let mut keys: Vec<_> = others
        .iter()
        .copied()
        .enumerate()
        .map(|(index, vk)| RunKey {
            index: index + 1,
            config: KeyConfig {
                enabled: true,
                vk_code: vk.into(),
                base_delay: 85 + 10 * u32::try_from(index % 7).unwrap(),
                random_range: 20,
                ..KeyConfig::default()
            },
        })
        .collect();
    if !manual {
        keys.insert(
            0,
            RunKey {
                index: 0,
                config: KeyConfig {
                    enabled: true,
                    rapid_fire: true,
                    vk_code: MAIN,
                    base_delay: 120,
                    random_range: 40,
                    combo_prefix: vec![A, D, G],
                    combo_min_interval_ms: (g_minimum > 0)
                        .then_some((G, g_minimum))
                        .into_iter()
                        .collect(),
                    ..KeyConfig::default()
                },
            },
        );
    }
    let mut events = BTreeMap::<u16, KeyEvents>::new();
    let (outcome, messages) = sample_schedule(&config, &keys, SAMPLE, manual);
    assert_eq!(outcome.control, Control::Stop);
    assert!(outcome.failure.is_none(), "{outcome:?}");
    for message in messages {
        let event = events.entry(message.vk).or_default();
        if message.down {
            event.down.push(message.at);
            event.repeat += usize::from(message.repeat);
        } else {
            event.up += 1;
        }
    }

    events
}

fn print_result(mode: &str, events: &BTreeMap<u16, KeyEvents>, others: &[u8], continuous: bool) {
    let s = &events[&MAIN];
    let mut gaps: Vec<_> = s.down.windows(2).map(|pair| pair[1] - pair[0]).collect();
    gaps.sort_unstable();
    let ms = |duration: Duration| duration.as_secs_f64() * 1_000.0;
    let p50 = gaps.get(gaps.len() / 2).copied().unwrap_or_default();
    let p95 = gaps.get(gaps.len() * 95 / 100).copied().unwrap_or_default();
    let max = gaps.last().copied().unwrap_or_default();
    let ordinary: Vec<_> = others
        .iter()
        .filter_map(|&vk| events.get(&u16::from(vk)))
        .map(|event| event.down.len())
        .collect();
    println!(
        "{mode} in {SAMPLE:?}: S first {:.2} ms, {} down ({} repeat), {} up, gaps p50 {:.2} p95 {:.2} max {:.2} ms; {} ordinary keys, {} ordinary downs",
        ms(s.down[0]),
        s.down.len(),
        s.repeat,
        s.up,
        ms(p50),
        ms(p95),
        ms(max),
        ordinary.len(),
        ordinary.iter().sum::<usize>(),
    );
    assert_eq!(ordinary.len(), others.len());
    assert_eq!(s.repeat + s.up, s.down.len());
    if continuous {
        assert_eq!(s.up, 1);
        assert!(
            s.down.len() > 180,
            "unexpected gaps in the sustained main key"
        );
    } else {
        assert!(s.up > 1 && s.repeat > 70, "missing sequential holds");
    }
    assert_eq!(events[&G].down.len(), 1);
}

#[test]
#[ignore = "wall-clock probe, run by itself in a test process"]
fn measure_s_under_ordinary_key_load() {
    assert_eq!(OTHER.len() + 1, KEY_SLOT_COUNT);
    print_result(
        "manual S held with automatic independent rows (20 ms reference)",
        &measure(true, true, 20_000, OTHER),
        OTHER,
        true,
    );
    print_result(
        "automatic combo with automatic independent rows",
        &measure(false, true, 20_000, OTHER),
        OTHER,
        true,
    );
    print_result(
        "automatic combo and sequential rows",
        &measure(false, false, 20_000, OTHER),
        OTHER,
        false,
    );
    let stress_keys: Vec<u8> = (0x30..=0x39)
        .chain(0x41..=0x5A)
        .chain(0x60..=0x87)
        .filter(|&vk| !b"ADGS".contains(&vk))
        .take(69)
        .collect();
    assert_eq!(stress_keys.len(), 69);
    print_result(
        "automatic combo with 69 synthetic independent rows",
        &measure(false, true, 20_000, &stress_keys),
        &stress_keys,
        true,
    );
}

#[derive(Debug)]
struct AutoCase<'a> {
    prefix: &'a [u16],
    combo_enabled: bool,
    rapid_fire: bool,
    master_enabled: bool,
    g_minimum: u32,
}

#[derive(Debug)]
struct KeyMessage {
    vk: u16,
    at: Duration,
    down: bool,
    repeat: bool,
}

fn sample_schedule(
    config: &Config,
    keys: &[RunKey],
    duration: Duration,
    manual: bool,
) -> (RunOutcome, Vec<KeyMessage>) {
    let root = HiddenWindow::create(Default::default());
    let child = HiddenWindow::create(root.0);
    let binding = Arc::new(window::WindowBinding::for_hidden_window(root.0, child.0));
    let snapshot = binding.snapshot().unwrap();
    let receiver = input::ChordReceiver::focused(snapshot.target()).unwrap();
    let target = RunBinding {
        receiver: input::AutomaticReceiver::for_run(snapshot.target()),
        snapshot,
        binding,
        output: Arc::new(OutputGate::default()),
    };
    humanizer::set_timing_variation_level(config.timing_variation_level);
    humanizer::reset();
    let _resolution = ActiveTimerResolution::acquire();
    let (commands, queue) = channel();
    let states = RwLock::new(vec![false; KEY_SLOT_COUNT]);
    let start = Instant::now();
    let mut messages = Vec::new();
    let mut drain = || {
        while let Some(msg) = child.key_message() {
            assert_eq!(msg.hwnd, child.0);
            if matches!(msg.message, WM_KEYDOWN | WM_KEYUP) {
                let down = msg.message == WM_KEYDOWN;
                messages.push(KeyMessage {
                    vk: msg.wParam.0 as u16,
                    at: start.elapsed(),
                    down,
                    repeat: down && msg.lParam.0 & (1 << 30) != 0,
                });
            }
        }
    };
    let outcome = thread::scope(|scope| {
        let commands = commands;
        let worker = scope.spawn(move || {
            run_schedule(&queue, config, keys, &states, &target, || {
                Duration::from_millis(humanizer::next_press_duration().into())
            })
        });
        if manual {
            for key in [A, D, G, MAIN] {
                receiver.down(key).unwrap();
            }
        }
        let repeat_interval = Duration::from_millis(config.rapid_interval_ms.into());
        let mut repeat_at = repeat_interval;
        while start.elapsed() < duration {
            let elapsed = start.elapsed();
            if manual && elapsed >= repeat_at {
                for key in [A, D, MAIN] {
                    assert!(receiver.repeat(key).unwrap());
                }
                repeat_at = elapsed + repeat_interval;
            }
            drain();
            thread::sleep(Duration::from_millis(1));
        }
        if manual {
            for key in [MAIN, G, D, A] {
                receiver.up(key).unwrap();
            }
        }
        let _ = commands.send(AppCommand::Stop);
        let outcome = worker.join().unwrap();
        drain();
        assert!(
            root.key_message().is_none(),
            "automatic and manual keys must reach the focused child"
        );
        outcome
    });
    (outcome, messages)
}

#[test]
#[ignore = "isolated real-time comparison on a hidden child window"]
fn screenshot_combo_holds_s_while_tapping_prefix_and_other_keys() {
    for (base_delay, g_delay, space_delay) in [(20, 500, 30_000), (100, 300, 3_000)] {
        let config = Config {
            independent_loop: true,
            rapid_interval_ms: 20,
            ..Config::default()
        };
        let mut rows = vec![KeyConfig {
            enabled: true,
            rapid_fire: true,
            vk_code: MAIN,
            base_delay,
            random_range: 10,
            combo_prefix: vec![A, D],
            ..KeyConfig::default()
        }];
        for (vk, delay) in [
            (G, g_delay),
            (0x70, 3000),
            (0x20, space_delay),
            (0x4b, 59555),
            (0x22, 10000),
            (0x23, 10000),
            (0x24, 10000),
            (0x72, 5000),
            (0x71, 5000),
            (0x34, 5000),
            (0x73, 5000),
        ] {
            rows.push(KeyConfig {
                enabled: true,
                vk_code: vk,
                base_delay: delay,
                random_range: 100,
                ..KeyConfig::default()
            });
        }
        let keys: Vec<_> = rows
            .into_iter()
            .enumerate()
            .map(|(index, config)| RunKey { index, config })
            .collect();
        let (outcome, messages) = sample_schedule(&config, &keys, Duration::from_secs(3), false);
        assert!(outcome.failure.is_none(), "{outcome:?}");
        for key in &keys[1..] {
            assert!(messages
                .iter()
                .any(|m| m.vk == key.config.vk_code && m.down));
        }
        let initial: Vec<_> = messages
            .iter()
            .filter(|m| [A, D, MAIN].contains(&m.vk) && m.down)
            .take(3)
            .map(|m| (m.vk, m.repeat))
            .collect();
        assert_eq!(
            initial,
            [A, D, MAIN].map(|vk| (vk, false)),
            "{base_delay} ms"
        );
        for vk in [A, D] {
            let edges: Vec<_> = messages.iter().filter(|m| m.vk == vk).collect();
            assert!(edges.len() > 6, "{base_delay} ms, VK {vk}");
            for pair in edges.chunks_exact(2) {
                assert!(pair[0].down && !pair[0].repeat && !pair[1].down);
                assert!(pair[1].at - pair[0].at < Duration::from_millis(250));
            }
            assert_eq!(edges.len() % 2, 0, "{base_delay} ms, VK {vk}");
        }
        let s: Vec<_> = messages.iter().filter(|m| m.vk == MAIN).collect();
        let (release, downs) = s.split_last().unwrap();
        assert!(!release.down && downs.len() > 100);
        assert!(downs[0].down && !downs[0].repeat);
        assert!(downs[1..].iter().all(|m| m.down && m.repeat));
        let mut gaps: Vec<_> = downs.windows(2).map(|w| w[1].at - w[0].at).collect();
        gaps.sort_unstable();
        println!(
            "S row {base_delay} ms: {} downs, one release, gaps p50 {:?}, p95 {:?}, max {:?}",
            downs.len(),
            gaps[gaps.len() / 2],
            gaps[gaps.len() * 95 / 100],
            gaps.last().unwrap()
        );
        assert!(gaps[gaps.len() * 95 / 100] < Duration::from_millis(30));
    }
}

#[test]
#[ignore = "isolated real-time comparison on a hidden child window"]
fn slow_repeat_rows_release_after_one_second_without_blocking_other_rows() {
    const SLOW: [(u16, u32); 2] = [(0x74, 50_000), (0x75, 60_000)];
    const ORDINARY: [(u16, u32); 4] = [(0x70, 300), (0x71, 350), (0x72, 400), (0x73, 450)];
    let config = Config {
        independent_loop: true,
        global_random_delay: 0,
        timing_variation_level: 0,
        rapid_interval_ms: 20,
        ..Config::default()
    };
    let keys: Vec<_> = [(MAIN, 100)]
        .into_iter()
        .chain(SLOW)
        .chain(ORDINARY)
        .enumerate()
        .map(|(index, (vk_code, base_delay))| RunKey {
            index,
            config: KeyConfig {
                enabled: true,
                rapid_fire: index < 3,
                vk_code,
                base_delay,
                random_range: 0,
                combo_enabled: false,
                combo_prefix: if vk_code == MAIN {
                    vec![A, D]
                } else {
                    Vec::new()
                },
                ..KeyConfig::default()
            },
        })
        .collect();
    let sample = Duration::from_millis(1700);
    let (outcome, messages) = sample_schedule(&config, &keys, sample, false);
    assert_eq!(outcome.control, Control::Stop);
    assert!(outcome.failure.is_none(), "{outcome:?}");
    assert!(!messages.iter().any(|m| [A, D].contains(&m.vk)));

    let s: Vec<_> = messages.iter().filter(|m| m.vk == MAIN).collect();
    let (stop, downs) = s.split_last().unwrap();
    assert!(!stop.down && stop.at >= sample && downs.len() > 70);
    assert!(downs[0].down && !downs[0].repeat);
    assert!(downs[1..].iter().all(|m| m.down && m.repeat));
    let mut gaps: Vec<_> = downs.windows(2).map(|w| w[1].at - w[0].at).collect();
    gaps.sort_unstable();
    assert!(gaps[gaps.len() * 95 / 100] < Duration::from_millis(30));

    for (vk, base_delay) in SLOW {
        let edges: Vec<_> = messages.iter().filter(|m| m.vk == vk).collect();
        let (release, downs) = edges.split_last().unwrap();
        assert!(!release.down && downs.len() > 35);
        assert!(downs[0].down && !downs[0].repeat);
        assert!(downs[1..].iter().all(|m| m.down && m.repeat));
        let held_for = release.at - downs[0].at;
        assert!(
            (Duration::from_millis(990)..Duration::from_millis(1250)).contains(&held_for),
            "{base_delay} ms row held for {held_for:?}"
        );
        for (vk, _) in ORDINARY {
            let presses: Vec<_> = messages.iter().filter(|m| m.vk == vk && m.down).collect();
            assert!(
                presses
                    .iter()
                    .any(|m| m.at > downs[0].at && m.at < release.at)
                    && presses.iter().any(|m| m.at > release.at),
                "VK {vk} did not fire both during and after the {base_delay} ms row: {presses:?}"
            );
        }
        println!(
            "{base_delay} ms row: held for {held_for:?}, {} downs",
            downs.len()
        );
    }
}

#[test]
#[ignore = "isolated real-time comparison on a hidden child window"]
fn exactly_one_second_triggers_renew_the_hold_in_both_loop_modes() {
    for independent_loop in [true, false] {
        let config = Config {
            independent_loop,
            global_random_delay: 0,
            timing_variation_level: 0,
            rapid_interval_ms: 20,
            ..Config::default()
        };
        let keys = [RunKey {
            index: 0,
            config: KeyConfig {
                enabled: true,
                rapid_fire: true,
                vk_code: MAIN,
                base_delay: 1000,
                random_range: 0,
                ..KeyConfig::default()
            },
        }];
        let (outcome, messages) =
            sample_schedule(&config, &keys, Duration::from_millis(2250), false);
        assert!(outcome.failure.is_none(), "{outcome:?}");
        let ups: Vec<_> = messages.iter().filter(|m| !m.down).collect();
        assert_eq!(ups.len(), 1, "independent_loop={independent_loop}: {ups:?}");
        assert!(ups[0].at >= Duration::from_millis(2250));
        assert_eq!(messages.iter().filter(|m| m.down && !m.repeat).count(), 1);
    }
}

#[test]
#[ignore = "isolated real-time comparison on a hidden child window"]
fn repeat_main_cooldown_is_not_extended_by_its_own_repeat_messages() {
    let config = Config {
        independent_loop: true,
        global_random_delay: 0,
        timing_variation_level: 0,
        rapid_interval_ms: 20,
        ..Config::default()
    };
    let keys = [RunKey {
        index: 0,
        config: KeyConfig {
            enabled: true,
            rapid_fire: true,
            vk_code: MAIN,
            base_delay: 100,
            random_range: 0,
            combo_prefix: vec![A, D],
            combo_min_interval_ms: BTreeMap::from([(MAIN, 1_400)]),
            ..KeyConfig::default()
        },
    }];
    let (outcome, messages) = sample_schedule(&config, &keys, Duration::from_millis(2_100), false);
    assert_eq!(outcome.control, Control::Stop);
    assert!(outcome.failure.is_none(), "{outcome:?}");
    let s_down: Vec<_> = messages
        .iter()
        .filter(|m| m.vk == MAIN && m.down && !m.repeat)
        .collect();
    let s_up: Vec<_> = messages
        .iter()
        .filter(|m| m.vk == MAIN && !m.down)
        .collect();
    assert_eq!(s_down.len(), 2, "{s_down:?}");
    assert_eq!(s_up.len(), 2, "{s_up:?}");
    let first_hold = s_up[0].at - s_down[0].at;
    let gap = s_down[1].at - s_down[0].at;
    assert!((Duration::from_millis(990)..Duration::from_millis(1250)).contains(&first_hold));
    assert!((Duration::from_millis(1390)..Duration::from_millis(1650)).contains(&gap));
    println!("1400 ms main cooldown: first hold {first_hold:?}, next trigger {gap:?}");
}

fn check_automatic_case(case: &AutoCase<'_>, duration: Duration) {
    let config = Config {
        independent_loop: true,
        global_random_delay: 0,
        timing_variation_level: 0,
        rapid_interval_ms: 20,
        ..Config::default()
    };
    let keys: Vec<_> = std::iter::once(KeyConfig {
        enabled: true,
        vk_code: MAIN,
        base_delay: 100,
        random_range: 0,
        combo_enabled: case.combo_enabled,
        rapid_fire: case.rapid_fire,
        combo_prefix: case.prefix.to_vec(),
        combo_min_interval_ms: (case.g_minimum > 0)
            .then_some((G, case.g_minimum))
            .into_iter()
            .collect(),
        ..KeyConfig::default()
    })
    .chain(
        OTHER
            .iter()
            .zip(PROFILE_DELAYS)
            .map(|(&vk, base_delay)| KeyConfig {
                enabled: true,
                vk_code: vk.into(),
                base_delay,
                random_range: 0,
                ..KeyConfig::default()
            }),
    )
    .enumerate()
    .map(|(index, config)| RunKey { index, config })
    .collect();
    let previous_master = crate::resident::master_enabled();
    if previous_master != case.master_enabled {
        crate::resident::toggle_master();
    }
    let (outcome, messages) = sample_schedule(&config, &keys, duration, false);
    if previous_master != case.master_enabled {
        crate::resident::toggle_master();
    }
    assert_eq!(outcome.control, Control::Stop);
    assert!(outcome.failure.is_none(), "{case:?}: {outcome:?}");
    let s_down: Vec<_> = messages.iter().filter(|m| m.vk == MAIN && m.down).collect();
    let s_up = messages.iter().filter(|m| m.vk == MAIN && !m.down).count();
    let downs: Vec<_> = messages
        .iter()
        .filter(|m| m.down && !m.repeat && [A, D, G, MAIN].contains(&m.vk))
        .collect();
    let sustained = case.master_enabled && case.rapid_fire;
    let prefix = if case.master_enabled && case.combo_enabled {
        case.prefix
    } else {
        &[]
    };
    let first_downs: Vec<_> = downs.iter().take(prefix.len() + 1).map(|m| m.vk).collect();
    assert_eq!(
        first_downs,
        prefix.iter().copied().chain([MAIN]).collect::<Vec<_>>(),
        "{case:?}"
    );
    let mut gaps: Vec<_> = s_down
        .windows(2)
        .map(|pair| pair[1].at - pair[0].at)
        .collect();
    gaps.sort_unstable();
    let repeated = s_down.iter().filter(|m| m.repeat).count();
    let ordinary: Vec<_> = OTHER[..PROFILE_DELAYS.len()]
        .iter()
        .map(|&vk| {
            messages
                .iter()
                .filter(|m| m.vk == u16::from(vk) && m.down)
                .count()
        })
        .collect();
    let g_downs: Vec<_> = downs.iter().filter(|m| m.vk == G).map(|m| m.at).collect();
    let median = gaps.get(gaps.len() / 2).copied().unwrap_or_default();
    let upper = gaps.get(gaps.len() * 95 / 100).copied().unwrap_or_default();
    println!(
        "{case:?} over {duration:?}: S {} down ({repeated} repeat), {s_up} up, gap p50 {median:?} p95 {upper:?}; first {first_downs:?}, G {g_downs:?}; ordinary {ordinary:?}",
        s_down.len()
    );
    assert!(gaps.len() >= 3, "{case:?}: too few S events");
    if sustained {
        assert_eq!(repeated + 1, s_down.len(), "{case:?}");
        assert_eq!(s_up, 1, "{case:?}");
        assert!(
            median >= Duration::from_millis(17) && median <= Duration::from_millis(27),
            "{case:?}: {median:?}"
        );
    } else {
        assert_eq!(repeated, 0, "{case:?}");
        assert_eq!(s_down.len(), s_up, "{case:?}");
        assert!(
            median >= Duration::from_millis(80) && median <= Duration::from_millis(126),
            "{case:?}: {median:?}"
        );
    }
    for vk in [A, D, G] {
        let down_count = downs.iter().filter(|m| m.vk == vk).count();
        let up_count = messages.iter().filter(|m| m.vk == vk && !m.down).count();
        assert_eq!(down_count, up_count, "{case:?}: key {vk}");
        assert!(
            !messages.iter().any(|m| m.vk == vk && m.repeat),
            "{case:?}: key {vk}"
        );
        assert_eq!(down_count > 0, prefix.contains(&vk), "{case:?}: key {vk}");
        if prefix.contains(&vk) && (vk != G || case.g_minimum == 0) {
            let ticks = duration.as_millis().div_ceil(100) as usize;
            assert!(
                down_count.abs_diff(ticks) <= 1,
                "{case:?}: key {vk} sent {down_count} times, expected about {ticks}"
            );
        }
    }
    if case.g_minimum > 0 {
        assert_eq!(g_downs.len(), 2, "{case:?}: {g_downs:?}");
        let gap = g_downs[1] - g_downs[0];
        assert!(
            (Duration::from_millis(9980)..Duration::from_millis(10_250)).contains(&gap),
            "{case:?}: G gap {gap:?}"
        );
        assert!(
            upper
                <= if sustained {
                    Duration::from_millis(38)
                } else {
                    Duration::from_millis(130)
                },
            "{case:?}: S p95 {upper:?}"
        );
    }
    for (count, delay) in ordinary.into_iter().zip(PROFILE_DELAYS) {
        let expected = duration.as_millis().div_ceil(u128::from(delay)) as usize;
        assert!(
            count > 0 && count.abs_diff(expected) <= 1,
            "{case:?}: row {delay} ms sent {count} times, expected about {expected}"
        );
    }
}

#[test]
#[ignore = "wall-clock probe, run by itself in a test process"]
fn measure_combo_switch_and_cadence_matrix() {
    for prefix in [&[][..], &[A, D][..], &[A, D, G][..]] {
        for combo_enabled in [false, true] {
            for rapid_fire in [false, true] {
                for master_enabled in [false, true] {
                    check_automatic_case(
                        &AutoCase {
                            prefix,
                            combo_enabled,
                            rapid_fire,
                            master_enabled,
                            g_minimum: 0,
                        },
                        Duration::from_millis(650),
                    );
                }
            }
        }
    }
    for rapid_fire in [false, true] {
        check_automatic_case(
            &AutoCase {
                prefix: &[A, D, G],
                combo_enabled: true,
                rapid_fire,
                master_enabled: true,
                g_minimum: 10_000,
            },
            Duration::from_millis(10_450),
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum SharedS {
    None,
    DuplicateRow,
    EarlierDuplicateRow,
    DuplicateRapidRow,
    RequiredPrefix,
    OptionalPrefix,
}

#[test]
#[ignore = "wall-clock probe, run by itself in a test process"]
fn measure_s_cadence_when_other_rows_fire() {
    const Z: u16 = b'Z' as u16;
    let config = Config {
        independent_loop: true,
        global_random_delay: 0,
        timing_variation_level: 0,
        rapid_interval_ms: 20,
        ..Config::default()
    };
    let sample = Duration::from_secs(3);
    let mut failures = Vec::new();

    for (rapid, load, shared) in [
        (false, false, SharedS::None),
        (false, true, SharedS::None),
        (true, true, SharedS::None),
        (true, true, SharedS::DuplicateRow),
        (true, true, SharedS::EarlierDuplicateRow),
        (true, true, SharedS::DuplicateRapidRow),
        (true, true, SharedS::RequiredPrefix),
        (true, true, SharedS::OptionalPrefix),
    ] {
        let mut rows = vec![KeyConfig {
            enabled: true,
            vk_code: MAIN,
            base_delay: 100,
            random_range: 0,
            rapid_fire: rapid,
            combo_prefix: if rapid { vec![A, D, G] } else { Vec::new() },
            combo_min_interval_ms: if rapid {
                BTreeMap::from([(G, 10_000)])
            } else {
                BTreeMap::new()
            },
            ..KeyConfig::default()
        }];
        if load {
            rows.extend(
                OTHER
                    .iter()
                    .zip(PROFILE_DELAYS)
                    .map(|(&vk, base_delay)| KeyConfig {
                        enabled: true,
                        vk_code: vk.into(),
                        base_delay,
                        random_range: 0,
                        ..KeyConfig::default()
                    }),
            );
        }
        if !matches!(shared, SharedS::None) {
            let mut other = KeyConfig {
                enabled: true,
                vk_code: Z,
                base_delay: 500,
                random_range: 0,
                ..KeyConfig::default()
            };
            match shared {
                SharedS::DuplicateRow | SharedS::EarlierDuplicateRow => other.vk_code = MAIN,
                SharedS::DuplicateRapidRow => {
                    other.vk_code = MAIN;
                    other.rapid_fire = true;
                    other.combo_prefix.push(Z);
                }
                SharedS::RequiredPrefix => other.combo_prefix.push(MAIN),
                SharedS::OptionalPrefix => {
                    other.combo_prefix.push(MAIN);
                    other.combo_min_interval_ms.insert(MAIN, 10_000);
                }
                SharedS::None => unreachable!(),
            }
            if matches!(shared, SharedS::EarlierDuplicateRow) {
                rows.insert(0, other);
            } else {
                rows.push(other);
            }
        }
        let keys: Vec<_> = rows
            .into_iter()
            .enumerate()
            .map(|(index, config)| RunKey { index, config })
            .collect();
        let (outcome, messages) = sample_schedule(&config, &keys, sample, false);
        assert_eq!(outcome.control, Control::Stop);
        assert!(outcome.failure.is_none(), "{outcome:?}");

        let s_downs: Vec<_> = messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.vk == MAIN && message.down)
            .map(|(index, _)| index)
            .collect();
        let mut gaps: Vec<_> = s_downs
            .windows(2)
            .map(|pair| {
                let edges = &messages[pair[0] + 1..pair[1]];
                (messages[pair[1]].at - messages[pair[0]].at, edges)
            })
            .collect();
        gaps.sort_unstable_by_key(|entry| entry.0);
        let p95 = gaps[gaps.len() * 95 / 100].0;
        let (max, max_edges) = gaps.last().unwrap();
        let max_with_other = gaps
            .iter()
            .rev()
            .find(|(_, edges)| edges.iter().any(|event| event.vk != MAIN))
            .map(|entry| entry.0);
        let repeats = s_downs.iter().filter(|&&i| messages[i].repeat).count();
        let s_ups = messages.iter().filter(|m| m.vk == MAIN && !m.down).count();
        let z_downs = messages.iter().filter(|m| m.vk == Z && m.down).count();
        println!(
            "rapid={rapid}, load={load}, shared={shared:?}: S downs {} ({} repeats), ups {s_ups}, p95 {p95:?}, max {max:?}, max across another key edge {max_with_other:?}; Z downs {z_downs}; edges at max {max_edges:?}",
            s_downs.len(),
            repeats,
        );

        if rapid {
            if s_ups != 1
                || repeats + 1 != s_downs.len()
                || messages.iter().rfind(|m| m.vk == MAIN).unwrap().down
            {
                failures.push(format!("{shared:?}: S did not remain held until stop"));
            }
            if p95 > Duration::from_millis(27) || *max > Duration::from_millis(70) {
                failures.push(format!("{shared:?}: unexpected S gaps {p95:?}/{max:?}"));
            }
            if repeats > sample.as_millis() as usize / 17 {
                failures.push(format!("{shared:?}: more than one repeat stream"));
            }
        } else if repeats != 0 || s_ups != s_downs.len() || p95 > Duration::from_millis(125) {
            failures.push(format!("plain S, load={load}: unexpected events or gaps"));
        }
        if load {
            for &vk in &OTHER[..PROFILE_DELAYS.len()] {
                assert!(messages.iter().any(|m| m.vk == u16::from(vk) && m.down));
            }
        }
        if matches!(
            shared,
            SharedS::RequiredPrefix | SharedS::OptionalPrefix | SharedS::DuplicateRapidRow
        ) && z_downs < 5
        {
            failures.push(format!("{shared:?}: Z emitted only {z_downs} times"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
