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
    let root = HiddenWindow::create(Default::default());
    let binding = Arc::new(window::WindowBinding::for_hidden_window(root.0, root.0));
    let snapshot = binding.snapshot().unwrap();
    let receiver = input::ChordReceiver::focused(snapshot.target()).unwrap();
    let target = RunBinding {
        output: Arc::new(OutputGate::default()),
        binding,
        snapshot,
    };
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
    humanizer::set_timing_variation_level(config.timing_variation_level);
    humanizer::reset();
    let _resolution = ActiveTimerResolution::acquire();
    let (commands, queue) = channel();
    let states = RwLock::new(vec![false; KEY_SLOT_COUNT]);
    let mut events = BTreeMap::<u16, KeyEvents>::new();
    let start = Instant::now();
    let mut drain = || {
        while let Some(message) = root.key_message() {
            let event = events.entry(message.wParam.0 as u16).or_default();
            match message.message {
                WM_KEYDOWN => {
                    event.down.push(start.elapsed());
                    event.repeat += usize::from(message.lParam.0 & (1 << 30) != 0);
                }
                WM_KEYUP => event.up += 1,
                _ => {}
            }
        }
    };

    let repeat_interval = Duration::from_millis(config.rapid_interval_ms.into());
    thread::scope(|scope| {
        let worker = scope.spawn(move || {
            run_schedule(&queue, &config, &keys, &states, &target, || {
                Duration::from_millis(humanizer::next_press_duration() as u64)
            })
        });
        if manual {
            for key in [A, D, G, MAIN] {
                receiver.down(key).unwrap();
            }
        }
        let mut repeat_at = repeat_interval;
        while start.elapsed() < SAMPLE {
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
        commands.send(AppCommand::Stop).unwrap();
        let outcome = worker.join().unwrap();
        assert_eq!(outcome.control, Control::Stop);
        assert!(outcome.failure.is_none(), "{outcome:?}");
        drain();
    });

    events
}

fn print_result(mode: &str, events: &BTreeMap<u16, KeyEvents>, others: &[u8]) {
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
    assert_eq!(s.up, 1);
    assert_eq!(s.repeat + 1, s.down.len());
    assert!(
        s.down.len() > 180,
        "unexpected gaps in the sustained main key"
    );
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
    );
    print_result(
        "automatic combo with automatic independent rows",
        &measure(false, true, 20_000, OTHER),
        OTHER,
    );
    print_result(
        "automatic combo and sequential rows",
        &measure(false, false, 20_000, OTHER),
        OTHER,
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
    );
}
