//! Shared Screen Watch preparation, pixels and bounded execution for both features.
use anyhow::Result;
use screen_watch_detector::{
    config::WatchConfig,
    detect::{DetectError, PreparedDetector, RgbFrame},
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

pub(crate) fn prepare(
    images: impl IntoIterator<Item = (u64, RgbFrame)>,
    threshold: u16,
) -> Result<Option<Arc<PreparedDetector>>> {
    anyhow::ensure!(
        (500..=1000).contains(&threshold),
        "匹配阈值必须在 50% 到 100% 之间"
    );
    let mut frames = BTreeMap::new();
    let mut targets = Vec::new();
    for (id, frame) in images {
        let id = id.to_string();
        frames.insert(std::path::PathBuf::from(&id), frame);
        targets.push(serde_json::json!({"kind":"template", "name":id, "id":id,
            "path":id, "threshold":threshold as f32 / 1000.0, "scales":1.0}));
    }
    if targets.is_empty() {
        return Ok(None);
    }
    let config: WatchConfig =
        serde_json::from_value(serde_json::json!({"template_workers":2, "targets":targets}))?;
    Ok(Some(Arc::new(PreparedDetector::from_config_with_loader(
        &config,
        "",
        |path| {
            frames
                .remove(path)
                .ok_or_else(|| DetectError::TemplateDecode {
                    path: path.into(),
                    message: "template missing".into(),
                })
        },
    )?)))
}

pub(crate) fn rgb_frame(image: image::RgbaImage) -> screen_watch_detector::detect::RgbFrame {
    let rgb = image::DynamicImage::ImageRgba8(image).into_rgb8();
    screen_watch_detector::detect::RgbFrame {
        width: rgb.width(),
        height: rgb.height(),
        pixels: rgb.into_raw(),
    }
}
pub(crate) static MATCH_BUSY: once_cell::sync::Lazy<Arc<AtomicBool>> =
    once_cell::sync::Lazy::new(|| Arc::new(AtomicBool::new(false)));
struct MatchLease(Arc<AtomicBool>);
impl Drop for MatchLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
struct CancelMatch(Arc<AtomicBool>);
impl Drop for CancelMatch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
pub(crate) fn run_detection<T: Send + 'static>(
    gate: Arc<AtomicBool>,
    work: impl FnOnce() -> T + Send + 'static,
    check: &mut impl FnMut() -> Result<()>,
) -> Result<T> {
    loop {
        check()?;
        if gate
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let lease = MatchLease(gate);
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel = CancelMatch(cancelled.clone());
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    thread::Builder::new()
        .name("image-match".into())
        .spawn(move || {
            let _lease = lease;
            screen_watch_detector::detect::enter_background_work_mode();
            let result = screen_watch_detector::detect::with_cancellation(cancelled, work);
            let _ = tx.send(result);
        })?;
    loop {
        check()?;
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(result) => {
                check()?;
                return Ok(result);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("识图线程已退出"),
        }
    }
}

/// Derive maximal visible rectangles before matching. Splitting into overlapping
/// bands preserves templates crossing an arbitrary partition boundary.
fn visible_regions(frame: &image::RgbaImage) -> Result<Vec<[u32; 4]>> {
    let mut covered = Vec::<[u32; 4]>::new();
    let mut active = BTreeMap::<(u32, u32), usize>::new();
    for y in 0..frame.height() {
        let mut next = BTreeMap::new();
        let mut x = 0;
        while x < frame.width() {
            if frame.get_pixel(x, y)[3] != 0 {
                x += 1;
                continue;
            }
            let start = x;
            while x < frame.width() && frame.get_pixel(x, y)[3] == 0 {
                x += 1;
            }
            let index = if let Some(index) = active.get(&(start, x)) {
                covered[*index][3] = y + 1;
                *index
            } else {
                covered.push([start, y, x, y + 1]);
                covered.len() - 1
            };
            next.insert((start, x), index);
        }
        active = next;
    }
    let mut regions = vec![[0, 0, frame.width(), frame.height()]];
    for [l, t, r, b] in covered {
        let mut split = Vec::new();
        for [x, y, right, bottom] in regions {
            if l >= right || r <= x || t >= bottom || b <= y {
                split.push([x, y, right, bottom]);
                continue;
            }
            if l > x {
                split.push([x, y, l.min(right), bottom]);
            }
            if r < right {
                split.push([r.max(x), y, right, bottom]);
            }
            if t > y {
                split.push([x, y, right, t.min(bottom)]);
            }
            if b < bottom {
                split.push([x, b.max(y), right, bottom]);
            }
        }
        split.sort_unstable();
        split.dedup();
        regions = split
            .iter()
            .copied()
            .enumerate()
            .filter(|(i, a)| {
                !split.iter().enumerate().any(|(j, b)| {
                    i != &j && b[0] <= a[0] && b[1] <= a[1] && b[2] >= a[2] && b[3] >= a[3]
                })
            })
            .map(|(_, r)| r)
            .collect();
        anyhow::ensure!(regions.len() <= 128, "目标被过多窗口遮挡，请保持识图区可见");
    }
    Ok(regions)
}

pub(crate) fn scan_visible(
    prepared: &PreparedDetector,
    frame: &image::RgbaImage,
    click: bool,
    previous: &[screen_watch_detector::detect::Match],
) -> Result<Vec<(screen_watch_detector::detect::Match, bool)>> {
    let mut hits = if click || previous.is_empty() {
        Vec::new()
    } else {
        prepared
            .run_at_previous(&rgb_frame(frame.clone()), previous)
            .into_iter()
            .filter(|hit| {
                let [x, y, right, bottom] = hit.box_xyxy;
                (y..bottom).all(|y| (x..right).all(|x| frame.get_pixel(x, y)[3] != 0))
            })
            .map(|hit| (hit, false))
            .collect::<Vec<_>>()
    };
    if !click && hits.len() == prepared.template_count() {
        return Ok(hits);
    }
    for [left, top, right, bottom] in visible_regions(frame)? {
        let rgb = rgb_frame(
            image::imageops::crop_imm(frame, left, top, right - left, bottom - top).to_image(),
        );
        let found = if click {
            prepared.run_for_click(&rgb)
        } else {
            let matched: Vec<_> = hits.iter().map(|(h, _)| h.target_id.as_str()).collect();
            prepared
                .run_excluding(&rgb, &matched)
                .into_iter()
                .map(|h| (h, false))
                .collect()
        };
        for (mut hit, ambiguous) in found {
            hit.box_xyxy[0] += left;
            hit.box_xyxy[2] += left;
            hit.box_xyxy[1] += top;
            hit.box_xyxy[3] += top;
            if !hits
                .iter()
                .any(|(h, _): &(screen_watch_detector::detect::Match, bool)| {
                    h.target_id == hit.target_id && h.box_xyxy == hit.box_xyxy
                })
            {
                hits.push((hit, ambiguous));
            } else if ambiguous {
                for (h, a) in &mut hits {
                    if h.target_id == hit.target_id && h.box_xyxy == hit.box_xyxy {
                        *a = true;
                    }
                }
            }
        }
        if !click && hits.len() == prepared.template_count() {
            break;
        }
    }
    Ok(hits)
}

/// One overwritten diagnostic frame per feature, at most once a minute. Never
/// keep a sequence of screenshots; these show the actual input to the matcher.
pub(crate) fn record_miss(frame: &image::RgbaImage, workflow: bool) {
    #[cfg(not(test))]
    {
        static LAST: std::sync::Mutex<[Option<std::time::Instant>; 2]> =
            std::sync::Mutex::new([None, None]);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let index = usize::from(workflow);
        let now = std::time::Instant::now();
        if last[index].is_some_and(|t| now.duration_since(t) < Duration::from_secs(60)) {
            return;
        }
        last[index] = Some(now);
        let directory = crate::config::app_directory().join("logs");
        let _ = std::fs::create_dir_all(&directory);
        let name = if workflow {
            "workflow-last-miss.png"
        } else {
            "monitor-last-miss.png"
        };
        let path = directory.join(name);
        match frame.save(&path) {
            Ok(()) => crate::logging::log_event(
                "image_miss",
                &format!(
                    "source={} frame={}x{} capture={}",
                    if workflow { "workflow" } else { "monitor" },
                    frame.width(),
                    frame.height(),
                    path.display()
                ),
            ),
            Err(error) => crate::logging::log_error("image_miss_save", &error),
        }
    }
    #[cfg(test)]
    let _ = (frame, workflow);
}
