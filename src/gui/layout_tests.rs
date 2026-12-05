use super::*;
use egui::{pos2, vec2, Rect};

const PROFILE: &str = "Test profile";

fn row_key(index: usize) -> u16 {
    u16::from(b'A') + index as u16
}

fn fixture() -> AutoKeyApp {
    let mut config = Config::default();
    for (index, key) in config.keys.iter_mut().enumerate() {
        key.vk_code = row_key(index);
        key.key_name = crate::hotkey::key_display_name(key.vk_code);
        key.base_delay = MAX_DELAY_MS;
        key.random_range = MAX_DELAY_MS;
        key.rapid_fire = index % 2 == 0;
    }

    AutoKeyApp {
        config: Arc::new(RwLock::new(config)),
        preferences: Arc::new(RwLock::new(AppPreferences {
            selected_config: PROFILE.to_owned(),
            ..AppPreferences::default()
        })),
        command_tx: std::sync::mpsc::channel().0,
        is_running: Arc::new(AtomicBool::new(false)),
        key_running: Arc::new(RwLock::new(vec![false; KEY_SLOT_COUNT])),
        active_profile: Arc::new(RwLock::new(None)),
        bound_window: Arc::new(WindowBinding::default()),
        status: Arc::new(RwLock::new("Ready".to_owned())),
        _activation_wake: ActivationWake {
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
        },
        profile_name_edit: String::new(),
        show_window_selector: false,
        available_windows: Vec::new(),
        key_capture: WindowKeyCapture::default(),
        combo_edit: None,
        close_save: None,
        close_confirmed: false,
        placement_checked: false,
        tray: None,
        last_icon_state: None,
        last_icon_attempt: None,
        last_autosave: Instant::now(),
        profiles: ProfileHandle::for_layout_test(PROFILE),
        profile_revision: 0,
        taskbar: TaskbarDecoration::new(),
        autostart_hide_at: None,
        exit_requested: Arc::new(AtomicBool::new(false)),
        _tray_exit_watcher: TrayExitWatcher {
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
        },
    }
}

#[derive(Debug)]
struct PaintedText<'a> {
    contents: &'a str,
    rect: Rect,
    clip_rect: Rect,
    elided: bool,
}

fn collect_text<'a>(shape: &'a egui::Shape, clip_rect: Rect, texts: &mut Vec<PaintedText<'a>>) {
    match shape {
        egui::Shape::Vec(shapes) => {
            for shape in shapes {
                collect_text(shape, clip_rect, texts);
            }
        }
        egui::Shape::Text(text) => texts.push(PaintedText {
            contents: text.galley.text(),
            rect: shape.visual_bounding_rect(),
            clip_rect,
            elided: text.galley.elided,
        }),
        _ => {}
    }
}

fn assert_visible(text: &PaintedText<'_>, region: Rect, size: egui::Vec2) {
    let visible = region.intersect(text.clip_rect).expand(0.5);
    assert!(
        !text.elided && text.rect.is_positive() && visible.contains_rect(text.rect),
        "{size}: {:?} is not fully visible in {visible:?}",
        text
    );
}

struct Layout {
    ctx: egui::Context,
    app: AutoKeyApp,
    size: egui::Vec2,
    scale: f32,
}

impl Layout {
    fn new(size: egui::Vec2, scale: f32) -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        if CHINESE_FONT_CANDIDATES
            .iter()
            .any(|path| std::path::Path::new(path).is_file())
        {
            install_chinese_font_fallback(&ctx);
        }
        setup_visuals(&ctx);
        Self {
            ctx,
            app: fixture(),
            size,
            scale,
        }
    }

    fn frame(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), self.size)),
            events,
            ..Default::default()
        };
        input
            .viewports
            .get_mut(&input.viewport_id)
            .unwrap()
            .native_pixels_per_point = Some(self.scale);
        self.ctx.run(input, |ctx| {
            self.app.render_header(ctx);
            self.app.render_status_bar(ctx);
            self.app.render_settings(ctx);
            self.app.render_key_table(ctx);
        })
    }

    fn stable_frame(&mut self) -> egui::FullOutput {
        // egui needs an initial pass to estimate its grid and popup sizes.
        self.frame(Vec::new());
        self.frame(Vec::new());
        self.frame(Vec::new())
    }

    fn click(&mut self, pos: egui::Pos2) -> egui::FullOutput {
        // These events only reach the test's in-memory egui context.
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        self.frame(vec![egui::Event::PointerMoved(pos)]);
        self.frame(vec![button(true)]);
        self.frame(vec![button(false)]);
        self.stable_frame()
    }
}

fn painted_text(output: &egui::FullOutput) -> Vec<PaintedText<'_>> {
    let mut texts = Vec::new();
    for clipped in &output.shapes {
        collect_text(&clipped.shape, clipped.clip_rect, &mut texts);
    }
    texts
}

fn check_layout(size: egui::Vec2, scale: f32) -> bool {
    let output = Layout::new(size, scale).stable_frame();
    let texts = painted_text(&output);
    let find = |contents: &str| {
        let mut matches = texts.iter().filter(|text| text.contents == contents);
        let first = matches
            .next()
            .unwrap_or_else(|| panic!("{size}: missing text {contents:?}"));
        assert!(matches.next().is_none(), "{size}: duplicate {contents:?}");
        first
    };
    let screen = Rect::from_min_size(pos2(0.0, 0.0), size);
    let status = find("Ready");
    let content = Rect::from_min_max(screen.min, pos2(screen.right(), status.rect.top()));
    let header = find("#").rect;
    let find_row_number = |index: usize| {
        let contents = index.to_string();
        let mut matches = texts
            .iter()
            .filter(|text| text.contents == contents && text.rect.top() > header.bottom());
        let first = matches
            .next()
            .unwrap_or_else(|| panic!("{size}: missing row {index}"));
        assert!(matches.next().is_none(), "{size}: duplicate row {index}");
        first
    };
    let first = find_row_number(1).rect;
    let indicators = texts
        .iter()
        .filter(|text| text.contents == "○")
        .collect::<Vec<_>>();
    assert_eq!(indicators.len(), KEY_SLOT_COUNT, "{size}");

    let max_delay = MAX_DELAY_MS.to_string();
    let delays = texts
        .iter()
        .filter(|text| text.contents == max_delay)
        .collect::<Vec<_>>();
    assert_eq!(delays.len(), KEY_SLOT_COUNT * 2, "{size}");

    let nodes = &output
        .platform_output
        .accesskit_update
        .as_ref()
        .unwrap()
        .nodes;
    let mut boxes = nodes
        .iter()
        .map(|(_, node)| node)
        .filter(|node| node.role() == egui::accesskit::Role::CheckBox)
        .filter_map(|node| {
            let bounds = node.bounds()?;
            Some((
                Rect::from_min_max(
                    pos2(bounds.x0 as f32, bounds.y0 as f32),
                    pos2(bounds.x1 as f32, bounds.y1 as f32),
                ),
                node.toggled() == Some(egui::accesskit::Toggled::True),
            ))
        })
        .filter(|(rect, _)| rect.center().y >= first.top())
        .collect::<Vec<_>>();
    assert_eq!(boxes.len(), KEY_SLOT_COUNT * 3, "{size}");
    boxes.sort_by(|a, b| a.0.left().total_cmp(&b.0.left()));

    let mut row_bounds = Rect::NOTHING;
    let mut previous_bottom = f32::NEG_INFINITY;
    for index in 0..KEY_SLOT_COUNT {
        let number = find_row_number(index + 1);
        let key = find(&crate::hotkey::key_display_name(row_key(index)));
        assert!(
            (number.rect.center().x - first.center().x).abs() <= 8.0,
            "{size}: row {} is in a different column",
            index + 1
        );
        let in_row = |rect: Rect| {
            content.contains(rect.center()) && (rect.center().y - key.rect.center().y).abs() < 2.0
        };
        let mut row_delays = delays
            .iter()
            .copied()
            .filter(|value| in_row(value.rect))
            .collect::<Vec<_>>();
        assert_eq!(row_delays.len(), 2, "{size}: row {}", index + 1);
        row_delays.sort_by(|a, b| a.rect.left().total_cmp(&b.rect.left()));

        let [indicator] = indicators
            .iter()
            .copied()
            .filter(|text| in_row(text.rect))
            .collect::<Vec<_>>()[..]
        else {
            panic!("{size}: row {} state indicator", index + 1);
        };
        let mut previous_right = 0.0;
        let mut row = Rect::NOTHING;
        for text in [number, key, row_delays[0], row_delays[1]] {
            assert_visible(text, content, size);
            assert!(text.rect.left() > previous_right, "{size}: {text:?}");
            previous_right = text.rect.right();
            row = row.union(text.rect);
        }
        let mut row_boxes = boxes.iter().filter(|(rect, _)| in_row(*rect));
        for expected in [false, index % 2 == 0, index < 4] {
            let (rect, checked) = row_boxes.next().expect("missing row checkbox");
            assert_eq!(*checked, expected, "{size}: row {} checkbox", index + 1);
            assert!(
                content.contains_rect(*rect) && rect.left() > previous_right,
                "{size}: row {} checkbox {rect:?}",
                index + 1
            );
            previous_right = rect.right();
            row = row.union(*rect);
        }
        assert!(row_boxes.next().is_none(), "{size}: row {}", index + 1);
        assert_visible(indicator, content, size);
        assert!(
            indicator.rect.left() > previous_right,
            "{size}: {indicator:?}"
        );
        row = row.union(indicator.rect);
        assert!(
            row.top() > previous_bottom,
            "{size}: overlap in row {}",
            index + 1
        );
        previous_bottom = row.bottom();
        row_bounds = row_bounds.union(row);
    }

    assert!(
        row_bounds.left() < size.x * 0.08 && row_bounds.right() > size.x * 0.9,
        "{size}: table should fill the width, got {row_bounds:?}"
    );
    let selector = find(PROFILE);
    let hint = texts
        .iter()
        .find(|text| text.contents.contains("Ctrl+Z") && text.contents.contains("Alt"))
        .expect("missing Ctrl+Z / Alt shortcut hint");
    let settings = Rect::from_min_max(screen.min, pos2(screen.right(), row_bounds.top()));
    let run_title = find("运行设置");
    let target_title = find("发送目标");
    let profile_title = find("配置档");
    let action = find("启动");
    let repeat_hotkey = find("Ctrl+Shift+Z");
    assert!(
        run_title.rect.right() < target_title.rect.left()
            && target_title.rect.right() < profile_title.rect.left(),
        "{size}: settings groups should be side by side above the table"
    );
    for text in [
        selector,
        hint,
        run_title,
        target_title,
        profile_title,
        action,
        repeat_hotkey,
    ] {
        assert_visible(text, settings, size);
    }
    assert!(
        !action.rect.intersects(hint.rect) && !action.rect.intersects(selector.rect),
        "{size}: start button overlaps the profile controls"
    );

    let full_settings = texts.iter().any(|text| text.contents == "独立循环模式");
    if full_settings {
        for label in [
            "独立循环模式",
            "最大循环次数:",
            "全局随机延迟:",
            "连发间隔:",
            "时序变化级别:",
            "选择窗口…",
            "保存",
            "加载",
            "删除",
        ] {
            assert_visible(find(label), settings, size);
        }
    }
    println!(
        "{size}, scale {scale}: single column, rows {row_bounds:?}, full settings {full_settings}, selector {:?}, shortcut {:?}",
        selector.rect, hint.rect
    );
    full_settings
}

#[test]
fn all_slots_and_profile_controls_fit_without_scrolling() {
    let defaults = AppPreferences::default();
    assert!(!check_layout(
        vec2(defaults.window_width, defaults.window_height),
        1.0
    ));
    let tall_height = 1000.0;
    assert!(check_layout(vec2(1440.0, tall_height), 1.0));
    let mut compact_height = MIN_WINDOW_HEIGHT;
    let mut regular_height = tall_height;
    assert!(!check_layout(vec2(MIN_WINDOW_WIDTH, compact_height), 1.0));
    for height in [589.0, 590.0] {
        assert!(!check_layout(vec2(MIN_WINDOW_WIDTH, height), 1.0));
    }
    assert!(check_layout(vec2(MIN_WINDOW_WIDTH, regular_height), 1.0));
    while regular_height - compact_height > 1.0 {
        let height = ((compact_height + regular_height) / 2.0).floor();
        if check_layout(vec2(MIN_WINDOW_WIDTH, height), 1.0) {
            regular_height = height;
        } else {
            compact_height = height;
        }
    }
}

#[test]
fn minimum_window_fits_at_typical_windows_dpi_scales() {
    for scale in [1.25, 1.5, 2.0] {
        assert!(!check_layout(
            vec2(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT),
            scale
        ));
    }
}

#[test]
fn shared_chinese_font_keeps_glyphs_when_dpi_changes() {
    if !CHINESE_FONT_CANDIDATES
        .iter()
        .any(|path| std::path::Path::new(path).is_file())
    {
        return;
    }
    let mut layout = Layout::new(vec2(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT), 1.0);
    for scale in [1.0, 1.25, 1.5, 2.0, 1.0] {
        layout.scale = scale;
        layout.stable_frame();
        layout.ctx.fonts(|fonts| {
            assert!(fonts.has_glyphs(
                &egui::FontId::proportional(14.0),
                "调度器组合按键开始停止配置"
            ));
        });
    }
}

#[test]
fn header_has_one_button_with_the_current_run_action() {
    let defaults = AppPreferences::default();
    for size in [
        vec2(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT),
        vec2(defaults.window_width, defaults.window_height),
    ] {
        let mut layout = Layout::new(size, 1.0);
        let (commands, received) = std::sync::mpsc::channel();
        layout.app.command_tx = commands;
        let screen = Rect::from_min_size(pos2(0.0, 0.0), size);
        for (running, label, expected) in [
            (false, "启动", AppCommand::Start),
            (true, "停止", AppCommand::Stop),
        ] {
            layout.app.is_running.store(running, Ordering::Release);
            let output = layout.stable_frame();
            let texts = painted_text(&output);
            let run_labels = texts
                .iter()
                .filter(|text| {
                    matches!(
                        text.contents,
                        "启动" | "停止" | "启动自动" | "停止自动" | "自动运行中" | "自动已停止"
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                run_labels.len(),
                1,
                "{size}, running={running}: {run_labels:?}"
            );
            let button = run_labels[0];
            assert_eq!(button.contents, label);
            assert_visible(button, screen, size);
            assert!(button.rect.center().x > size.x * 0.8);

            layout.click(button.rect.center());
            assert_eq!(received.try_recv().ok(), Some(expected));
            assert!(received.try_recv().is_err(), "duplicate action for {label}");
        }
    }
}

#[test]
fn compact_settings_open_and_close_in_place() {
    let defaults = AppPreferences::default();
    for size in [
        vec2(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT),
        vec2(defaults.window_width, defaults.window_height),
    ] {
        let mut layout = Layout::new(size, 1.0);
        let screen = Rect::from_min_size(pos2(0.0, 0.0), size);
        let output = layout.stable_frame();
        let closed = painted_text(&output);
        for (trigger, field) in [
            ("运行设置", "连发间隔:"),
            ("发送目标", "选择窗口…"),
            ("配置档", "保存"),
        ] {
            assert!(closed.iter().all(|text| text.contents != field));
            let button = closed.iter().find(|text| text.contents == trigger).unwrap();
            let output = layout.click(button.rect.center());
            let open = painted_text(&output);
            let field = open
                .iter()
                .find(|text| text.contents == field)
                .unwrap_or_else(|| panic!("{size}: {trigger:?} popup did not show {field:?}"));
            assert_visible(field, screen, size);

            let output = layout.click(pos2(size.x - 3.0, size.y - 3.0));
            assert!(
                painted_text(&output)
                    .iter()
                    .all(|text| text.contents != field.contents),
                "{size}: {trigger:?} popup stayed open after clicking outside"
            );
        }
    }
}

#[test]
fn saves_and_removes_an_ordered_combo_from_its_trigger_row() {
    let size = vec2(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT);
    let mut layout = Layout::new(size, 1.0);
    let row = 18;
    let trigger = row_key(row);
    assert_eq!(trigger, u16::from(b'S'));
    layout.app.config.write().keys[row].rapid_fire = false;

    let find = |output: &egui::FullOutput, label: &str| {
        painted_text(output)
            .iter()
            .find(|text| text.contents == label)
            .unwrap_or_else(|| panic!("missing {label}"))
            .rect
            .center()
    };
    let output = layout.stable_frame();
    let trigger_y = find(&output, "S键").y;
    let settings = painted_text(&output)
        .into_iter()
        .find(|text| text.contents == "设置…" && (text.rect.center().y - trigger_y).abs() < 2.0)
        .unwrap()
        .rect
        .center();
    let opened = layout.click(settings);
    let input = find(&opened, "A D G");
    let focused = layout.click(input);
    assert!(focused.platform_output.ime.is_some());
    layout.frame(vec![egui::Event::Text("A D G".to_owned())]);
    let preview = layout.stable_frame();
    find(&preview, "A → D → G → S");
    find(&preview, "最短间隔（秒）");
    let g = find(&preview, "G");
    let interval = painted_text(&preview)
        .into_iter()
        .find(|text| text.contents == "0" && (text.rect.center().y - g.y).abs() < 3.0)
        .expect("G has its own default interval")
        .rect
        .center();
    layout.click(interval);
    layout.frame(vec![egui::Event::Text("20".to_owned())]);
    let edited = layout.stable_frame();
    layout.click(find(&edited, "保存组合"));
    assert_eq!(
        layout.app.config.read().keys[row].combo_prefix,
        [65, 68, 71]
    );
    assert_eq!(
        layout.app.config.read().keys[row].combo_min_interval_ms,
        BTreeMap::from([(u16::from(b'G'), 20_000)])
    );
    assert!(layout.app.config.read().keys[row].rapid_fire);

    let saved = layout.stable_frame();
    let nodes = &saved
        .platform_output
        .accesskit_update
        .as_ref()
        .unwrap()
        .nodes;
    let toggle = nodes
        .iter()
        .filter_map(|(_, node)| {
            if node.role() != egui::accesskit::Role::CheckBox {
                return None;
            }
            let rect = node.bounds()?;
            let center = pos2(
                (rect.x0 + rect.x1) as f32 / 2.0,
                (rect.y0 + rect.y1) as f32 / 2.0,
            );
            ((center.y - trigger_y).abs() < 2.0).then_some(center)
        })
        .min_by(|a, b| a.x.total_cmp(&b.x))
        .unwrap();
    for enabled in [false, true] {
        layout.click(toggle);
        let config = layout.app.config.read();
        assert_eq!(config.keys[row].combo_enabled, enabled);
        assert_eq!(config.keys[row].combo_prefix, [65, 68, 71]);
        assert_eq!(
            config.keys[row].combo_min_interval_ms.get(&71),
            Some(&20_000)
        );
        assert!(config.keys[row].rapid_fire);
    }
    let reopened = layout.click(find(&saved, "A → D → G → S"));
    find(&reopened, "20");
    let cleared = layout.click(find(&reopened, "清空"));
    layout.click(find(&cleared, "保存组合"));
    assert!(layout.app.config.read().keys[row].combo_prefix.is_empty());
    assert!(layout.app.config.read().keys[row]
        .combo_min_interval_ms
        .is_empty());
    assert!(layout.app.config.read().keys[row].rapid_fire);
}
