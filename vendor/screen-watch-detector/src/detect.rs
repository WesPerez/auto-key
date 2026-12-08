use crate::config::{parse_scales, ConfigError, TargetConfig, WatchConfig};
use rayon::{prelude::*, ThreadPool, ThreadPoolBuilder};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BinaryHeap, HashMap},
    fmt,
    fs::File,
    io::{self, BufReader},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::Instant,
};
use thiserror::Error;

mod bounded;
use bounded::{find_template_above_threshold, BoundedSamples};

thread_local! { static CANCEL: std::cell::RefCell<Option<Arc<AtomicBool>>> = const { std::cell::RefCell::new(None) }; }

/// Scope cancellation to one scan, propagating it explicitly into pool jobs.
pub fn with_cancellation<T>(flag: Arc<AtomicBool>, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<AtomicBool>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CANCEL.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(CANCEL.with(|slot| slot.replace(Some(flag))));
    work()
}
fn cancelled() -> bool {
    CANCEL.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    })
}

/// Keep capture/template work in Windows background mode so foreground apps
/// retain scheduling and I/O priority without reducing scan cadence or changing
/// match thresholds.
#[cfg(windows)]
pub fn enter_background_work_mode() {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThread() -> *mut c_void;
        fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
    }

    const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

#[cfg(not(windows))]
pub fn enter_background_work_mode() {}

const COARSE_AREA: u64 = 1280 * 720;
const QUARTER_AREA: u64 = 1920 * 1080;
const COARSE_CANDIDATES: usize = 3;
const LARGE_TEXTURED_COARSE_CANDIDATES: usize = 3;
const TEXTURED_COARSE_CANDIDATES: usize = 5;
const COARSE_CANDIDATE_POOL_MULTIPLIER: usize = 8;
const LARGE_COARSE_TEMPLATE_AREA: u64 = 1024;
const COARSE_REFINE_MIN_THRESHOLD: f32 = 0.75;
const COARSE_REFINE_SCORE_FLOOR: f32 = 0.55;
const COARSE_REFINE_SCORE_MARGIN: f32 = 0.35;
const SPARSE_REFINE_TEMPLATE_AREA: u64 = 1024;
const SPARSE_REFINE_CANDIDATES: usize = 32;
const REFINE_MARGIN: u32 = 16;
const EXACT_GRAY_MAX_POSITIONS: u64 = 100_000;
const EXACT_INDEX_MAX_BUCKET_POSITIONS: usize = 250_000;
const PERFECT_SCORE_THRESHOLD: f32 = 1.0 - 1e-6;
const MAX_PREPARED_SCALE_BYTES: usize = 32 * 1024 * 1024;
// Separate from the retained-scale budget: a cache miss must not turn a
// user-provided scale into a multi-gigabyte temporary allocation.
const MAX_SCALED_TEMPLATE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum DetectError {
    #[error("invalid detector config: {0}")]
    Config(#[from] ConfigError),
    #[error("cannot read template {path}: {source}")]
    TemplateIo {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot decode template {path}: {message}")]
    TemplateDecode { path: PathBuf, message: String },
    #[error("cannot create template worker pool: {message}")]
    TemplateWorkerPool { message: String },
    #[error("template {path} at scale {scale} exceeds the {max_bytes}-byte scaled-template limit")]
    TemplateScaleTooLarge {
        path: PathBuf,
        scale: f64,
        max_bytes: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

fn scaled_gray_frame_bytes(template: &GrayFrame, scale: f64) -> Option<usize> {
    let (width, height) = scaled_dimensions(template.width, template.height, scale)?;
    usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(std::mem::size_of::<f32>())
}

fn scaled_dimensions(width: u32, height: u32, scale: f64) -> Option<(u32, u32)> {
    if !scale.is_finite() || scale <= 0.0 || width == 0 || height == 0 {
        return None;
    }
    let scaled_width = f64::from(width) * scale;
    let scaled_height = f64::from(height) * scale;
    if scaled_width > f64::from(u32::MAX) || scaled_height > f64::from(u32::MAX) {
        return None;
    }
    Some(((scaled_width as u32).max(1), (scaled_height as u32).max(1)))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Match {
    pub target: String,
    pub target_id: String,
    pub kind: String,
    pub score: f32,
    pub box_xyxy: [u32; 4],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OcrTextRow {
    pub text: String,
    pub score: f32,
    pub box_points: Option<Vec<[f32; 2]>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TemplateMatch {
    pub score: f32,
    pub box_xyxy: [u32; 4],
    pub scale: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SearchBounds {
    left: u32,
    top: u32,
    max_x: u32,
    max_y: u32,
}

#[derive(Debug, Clone, Default)]
struct GrayFrame {
    width: u32,
    height: u32,
    pixels: Vec<f32>,
    // Gray frames are immutable after construction. Keep only fixed-size or
    // sampled template metadata here; image pyramids retain their own budget.
    mean_energy: OnceLock<(f32, f32)>,
    constant: OnceLock<Option<f32>>,
    exact_anchor: OnceLock<Option<ExactGrayAnchor>>,
    exact_samples: OnceLock<Vec<(u32, u32, f32)>>,
    sparse_samples: OnceLock<Option<SparseTemplateSamples>>,
    bounded_samples: OnceLock<Box<BoundedSamples>>,
}

impl PartialEq for GrayFrame {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width && self.height == other.height && self.pixels == other.pixels
    }
}

#[derive(Debug, Clone, PartialEq)]
struct PreparedTemplateScale {
    scale: f64,
    /// Pre-resized grayscale template. `None` means the scan resolves it on
    /// demand: the base template itself for the identity scale, otherwise a
    /// per-scan resize because the prepared-scale memory budget was reached.
    frame: Option<GrayFrame>,
}

fn is_identity_scale(scale: f64) -> bool {
    (scale - 1.0).abs() < f64::EPSILON
}

#[derive(Debug, Clone, PartialEq)]
struct CoarseTemplate {
    phase_x: u32,
    phase_y: u32,
    frame: GrayFrame,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct CandidateLoc {
    score: f32,
    x: u32,
    y: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ExactGrayAnchor {
    x: u32,
    y: u32,
    value: f32,
}

struct ExactGrayIndex {
    positions: [Vec<u32>; 256],
    saturated: [bool; 256],
}

impl Eq for CandidateLoc {}

impl Ord for CandidateLoc {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| other.y.cmp(&self.y))
            .then_with(|| other.x.cmp(&self.x))
    }
}

impl PartialOrd for CandidateLoc {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq)]
struct SparseTemplateSamples {
    samples: Vec<(u32, u32, f32)>,
    mean: f32,
    energy: f32,
}

impl SparseTemplateSamples {
    fn from_template(template: &GrayFrame) -> Option<Self> {
        let xs = sample_positions(template.width);
        let ys = sample_positions(template.height);
        let mut samples = Vec::with_capacity(xs.len() * ys.len());
        for y in ys {
            for x in &xs {
                samples.push((*x, y, template.pixel(*x, y)));
            }
        }
        if samples.is_empty() {
            return None;
        }
        let mean = samples.iter().map(|(_, _, value)| *value).sum::<f32>() / samples.len() as f32;
        let energy = samples
            .iter()
            .map(|(_, _, value)| {
                let delta = *value - mean;
                delta * delta
            })
            .sum();
        if energy <= f32::EPSILON {
            None
        } else {
            Some(Self {
                samples,
                mean,
                energy,
            })
        }
    }

    fn score_at(&self, frame: &GrayFrame, left: u32, top: u32) -> f32 {
        let window_mean = self
            .samples
            .iter()
            .map(|(x, y, _)| frame.pixel(left + *x, top + *y))
            .sum::<f32>()
            / self.samples.len() as f32;
        let mut numerator = 0.0;
        let mut window_energy = 0.0;
        for (x, y, template_value) in &self.samples {
            let window_delta = frame.pixel(left + *x, top + *y) - window_mean;
            let template_delta = *template_value - self.mean;
            numerator += window_delta * template_delta;
            window_energy += window_delta * window_delta;
        }
        if window_energy <= f32::EPSILON {
            return -1.0;
        }
        (numerator / (window_energy.sqrt() * self.energy.sqrt())).clamp(-1.0, 1.0)
    }
}

fn sample_positions(size: u32) -> Vec<u32> {
    if size == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(5);
    for value in [0, size / 4, size / 2, (size * 3) / 4, size - 1] {
        if !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

#[derive(Clone)]
pub struct PreparedDetector {
    targets: Vec<PreparedTarget>,
    template_workers: usize,
    template_pool: Option<Arc<ThreadPool>>,
}

impl fmt::Debug for PreparedDetector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedDetector")
            .field("targets", &self.targets)
            .field("template_workers", &self.template_workers)
            .finish_non_exhaustive()
    }
}

impl PartialEq for PreparedDetector {
    fn eq(&self, other: &Self) -> bool {
        self.targets == other.targets && self.template_workers == other.template_workers
    }
}

#[derive(Debug, Clone, PartialEq)]
enum PreparedTarget {
    Pixel {
        name: String,
        id: Option<String>,
        x: u32,
        y: u32,
        rgb: [u8; 3],
        tolerance: u8,
    },
    Template {
        name: String,
        id: Option<String>,
        threshold: f32,
        scales: Vec<PreparedTemplateScale>,
        template: GrayFrame,
    },
    OcrText {
        name: String,
        id: Option<String>,
        text: String,
        min_score: f32,
        case_sensitive: bool,
    },
}

impl RgbFrame {
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, String> {
        let expected = width as usize * height as usize * 3;
        if pixels.len() != expected {
            return Err(format!(
                "expected {expected} RGB bytes, got {}",
                pixels.len()
            ));
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn from_png_path(path: impl AsRef<Path>) -> Result<Self, DetectError> {
        let path = path.as_ref();
        let file = File::open(path).map_err(|source| DetectError::TemplateIo {
            path: path.to_path_buf(),
            source,
        })?;
        let decoder = png::Decoder::new(BufReader::new(file));
        let mut reader = decoder
            .read_info()
            .map_err(|err| template_decode_error(path, err))?;
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader
            .next_frame(&mut buf)
            .map_err(|err| template_decode_error(path, err))?;
        if info.bit_depth != png::BitDepth::Eight {
            return Err(DetectError::TemplateDecode {
                path: path.to_path_buf(),
                message: format!("unsupported PNG bit depth {:?}", info.bit_depth),
            });
        }
        let bytes = &buf[..info.buffer_size()];
        let pixels = match info.color_type {
            png::ColorType::Rgb => bytes.to_vec(),
            png::ColorType::Rgba => bytes
                .chunks_exact(4)
                .flat_map(|rgba| [rgba[0], rgba[1], rgba[2]])
                .collect(),
            png::ColorType::Grayscale => bytes
                .iter()
                .flat_map(|value| [*value, *value, *value])
                .collect(),
            png::ColorType::GrayscaleAlpha => bytes
                .chunks_exact(2)
                .flat_map(|ga| [ga[0], ga[0], ga[0]])
                .collect(),
            png::ColorType::Indexed => {
                return Err(DetectError::TemplateDecode {
                    path: path.to_path_buf(),
                    message: "indexed PNG templates are not supported yet".to_string(),
                })
            }
        };
        Self::new(info.width, info.height, pixels).map_err(|message| DetectError::TemplateDecode {
            path: path.to_path_buf(),
            message,
        })
    }

    pub fn from_image_path(path: impl AsRef<Path>) -> Result<Self, DetectError> {
        let path = path.as_ref();
        let reader = image::ImageReader::open(path).map_err(|source| DetectError::TemplateIo {
            path: path.to_path_buf(),
            source,
        })?;
        let image = reader
            .with_guessed_format()
            .map_err(|err| DetectError::TemplateDecode {
                path: path.to_path_buf(),
                message: err.to_string(),
            })?
            .decode()
            .map_err(|err| DetectError::TemplateDecode {
                path: path.to_path_buf(),
                message: err.to_string(),
            })?
            .to_rgb8();
        Self::new(image.width(), image.height(), image.into_raw()).map_err(|message| {
            DetectError::TemplateDecode {
                path: path.to_path_buf(),
                message,
            }
        })
    }

    pub fn from_image_bytes(label: impl Into<PathBuf>, bytes: &[u8]) -> Result<Self, DetectError> {
        let path = label.into();
        let image = image::load_from_memory(bytes)
            .map_err(|err| DetectError::TemplateDecode {
                path: path.clone(),
                message: err.to_string(),
            })?
            .to_rgb8();
        Self::new(image.width(), image.height(), image.into_raw())
            .map_err(|message| DetectError::TemplateDecode { path, message })
    }

    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 3]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let index = ((y * self.width + x) * 3) as usize;
        Some([
            self.pixels[index],
            self.pixels[index + 1],
            self.pixels[index + 2],
        ])
    }
}

impl PreparedDetector {
    pub fn from_config(
        config: &WatchConfig,
        base_dir: impl AsRef<Path>,
    ) -> Result<Self, DetectError> {
        Self::from_config_with_loader(config, base_dir, |path| RgbFrame::from_image_path(path))
    }

    /// AutoKey adapter: use the identical preparation/matching path for images
    /// that are already decoded in memory. No scoring or search changes.
    pub fn from_config_with_loader(
        config: &WatchConfig,
        base_dir: impl AsRef<Path>,
        mut load: impl FnMut(&Path) -> Result<RgbFrame, DetectError>,
    ) -> Result<Self, DetectError> {
        config.validate()?;
        let base_dir = base_dir.as_ref();
        let mut targets = Vec::with_capacity(config.targets.len());
        let mut prepared_scale_bytes = 0usize;
        for target in &config.targets {
            let prepared = match target {
                TargetConfig::Pixel {
                    name,
                    x,
                    y,
                    rgb,
                    tolerance,
                    id,
                    ..
                } => PreparedTarget::Pixel {
                    name: name.clone(),
                    id: id.clone(),
                    x: *x,
                    y: *y,
                    rgb: *rgb,
                    tolerance: *tolerance,
                },
                TargetConfig::Template {
                    name,
                    path,
                    threshold,
                    scales,
                    id,
                    ..
                } => {
                    let path = resolve_path(base_dir, path);
                    let template = load(&path)?;
                    let template = GrayFrame::from_rgb(&template);
                    template.prepare_template_data();
                    let parsed_scales = parse_scales(scales)?;
                    for &scale in &parsed_scales {
                        if !is_identity_scale(scale)
                            && scaled_gray_frame_bytes(&template, scale)
                                .is_none_or(|bytes| bytes > MAX_SCALED_TEMPLATE_BYTES)
                        {
                            return Err(DetectError::TemplateScaleTooLarge {
                                path: path.clone(),
                                scale,
                                max_bytes: MAX_SCALED_TEMPLATE_BYTES,
                            });
                        }
                    }
                    let scales = parsed_scales
                        .into_iter()
                        .map(|scale| {
                            if is_identity_scale(scale) {
                                return PreparedTemplateScale { scale, frame: None };
                            }
                            let frame = scaled_gray_frame_bytes(&template, scale)
                                .filter(|bytes| {
                                    prepared_scale_bytes
                                        .checked_add(*bytes)
                                        .is_some_and(|total| total <= MAX_PREPARED_SCALE_BYTES)
                                })
                                .and_then(|bytes| {
                                    let frame = template.resize_by(scale)?;
                                    frame.prepare_template_data();
                                    prepared_scale_bytes =
                                        prepared_scale_bytes.saturating_add(bytes);
                                    Some(frame)
                                });
                            PreparedTemplateScale { scale, frame }
                        })
                        .collect::<Vec<_>>();
                    PreparedTarget::Template {
                        name: name.clone(),
                        id: id.clone(),
                        threshold: *threshold,
                        scales,
                        template,
                    }
                }
                TargetConfig::OcrText {
                    name,
                    text,
                    min_score,
                    case_sensitive,
                    id,
                    ..
                } => PreparedTarget::OcrText {
                    name: name.clone(),
                    id: id.clone(),
                    text: text.clone(),
                    min_score: *min_score,
                    case_sensitive: *case_sensitive,
                },
                TargetConfig::Unknown => PreparedTarget::OcrText {
                    name: String::new(),
                    id: None,
                    text: String::new(),
                    min_score: 0.0,
                    case_sensitive: false,
                },
            };
            targets.push(prepared);
        }
        let template_workers = config.template_worker_limit();
        let template_job_count = targets
            .iter()
            .filter(|target| matches!(target, PreparedTarget::Template { .. }))
            .count();
        let pool_workers = template_worker_count(template_workers, template_job_count);
        let template_pool = (pool_workers > 1)
            .then(|| {
                ThreadPoolBuilder::new()
                    .num_threads(pool_workers)
                    .thread_name(|index| format!("screen-watch-template-{index}"))
                    .start_handler(|_| enter_background_work_mode())
                    .build()
                    .map(Arc::new)
                    .map_err(|err| DetectError::TemplateWorkerPool {
                        message: err.to_string(),
                    })
            })
            .transpose()?;
        Ok(Self {
            targets,
            template_workers,
            template_pool,
        })
    }

    pub fn run(&self, frame: &RgbFrame) -> Vec<Match> {
        self.run_with_optional_ocr_rows(frame, None, &[])
    }

    /// Monitoring needs one current match per template, even across overlapping
    /// visible regions. Do not repeatedly search already validated targets.
    pub fn run_excluding(&self, frame: &RgbFrame, matched: &[&str]) -> Vec<Match> {
        self.run_with_optional_ocr_rows(frame, None, matched)
    }

    /// Revalidate prior locations against CURRENT pixels with the same scoring.
    /// Useful for stationary targets while unrelated animation changes the frame.
    pub fn run_at_previous(&self, frame: &RgbFrame, previous: &[Match]) -> Vec<Match> {
        if previous.is_empty() {
            return Vec::new();
        }
        let gray = GrayFrame::from_rgb(frame);
        let mut hits = Vec::new();
        for target in &self.targets {
            let PreparedTarget::Template {
                name,
                id,
                threshold,
                template,
                scales,
                ..
            } = target
            else {
                continue;
            };
            let Some(old) = previous
                .iter()
                .find(|h| h.target_id == id.as_deref().unwrap_or(name))
            else {
                continue;
            };
            for scale in scales {
                if old.scale != Some(scale.scale) {
                    continue;
                }
                let owned;
                let template = match &scale.frame {
                    Some(frame) => frame,
                    None if is_identity_scale(scale.scale) => template,
                    None => {
                        let Some(frame) = template.resize_by(scale.scale) else {
                            continue;
                        };
                        owned = frame;
                        &owned
                    }
                };
                let [x, y, right, bottom] = old.box_xyxy;
                if right > gray.width
                    || bottom > gray.height
                    || right - x != template.width
                    || bottom - y != template.height
                {
                    continue;
                }
                let score = score_template_at(
                    &gray,
                    template,
                    template.is_flat(),
                    template.mean_and_energy(),
                    x,
                    y,
                    None,
                );
                if score >= *threshold {
                    let mut hit = old.clone();
                    hit.score = score;
                    hits.push(hit);
                    break;
                }
            }
        }
        hits
    }

    pub fn template_count(&self) -> usize {
        self.targets
            .iter()
            .filter(|t| matches!(t, PreparedTarget::Template { .. }))
            .count()
    }

    /// AutoKey click adapter: the primary result is exactly `run`. Only clicks
    /// additionally reject a comparable, spatially separate copy of the target.
    /// Both consumers use the same pixels, prepared templates and scoring.
    pub fn run_for_click(&self, frame: &RgbFrame) -> Vec<(Match, bool)> {
        let hits = self.run(frame);
        if hits.is_empty() {
            return Vec::new();
        }
        let gray = GrayFrame::from_rgb(frame);
        hits.into_iter()
            .map(|hit| {
                let ambiguous = self.targets.iter().any(|target| {
                    let PreparedTarget::Template {
                        name,
                        id,
                        template,
                        scales,
                        ..
                    } = target
                    else {
                        return false;
                    };
                    if id.as_deref().unwrap_or(name) != hit.target_id {
                        return false;
                    }
                    scales.iter().any(|scale| {
                        let owned;
                        let template = match &scale.frame {
                            Some(frame) => frame,
                            None if is_identity_scale(scale.scale) => template,
                            None => {
                                let Some(frame) = template.resize_by(scale.scale) else {
                                    return false;
                                };
                                owned = frame;
                                &owned
                            }
                        };
                        has_separate_peak(&gray, template, &hit)
                    })
                });
                (hit, ambiguous)
            })
            .collect()
    }

    pub fn run_with_ocr_rows(&self, frame: &RgbFrame, ocr_rows: &[OcrTextRow]) -> Vec<Match> {
        self.run_with_optional_ocr_rows(frame, Some(ocr_rows), &[])
    }

    fn run_with_optional_ocr_rows(
        &self,
        frame: &RgbFrame,
        ocr_rows: Option<&[OcrTextRow]>,
        matched: &[&str],
    ) -> Vec<Match> {
        let mut hits = vec![None; self.targets.len()];
        let mut template_jobs = Vec::new();
        for (index, target) in self.targets.iter().enumerate() {
            match target {
                PreparedTarget::Pixel {
                    name,
                    id,
                    x,
                    y,
                    rgb,
                    tolerance,
                } => {
                    hits[index] =
                        detect_pixel(frame, name, id.as_deref(), *x, *y, *rgb, *tolerance);
                }
                PreparedTarget::Template { name, id, .. } => {
                    if !matched.contains(&id.as_deref().unwrap_or(name)) {
                        template_jobs.push((index, target));
                    }
                }
                PreparedTarget::OcrText {
                    name,
                    id,
                    text,
                    min_score,
                    case_sensitive,
                } => {
                    hits[index] = ocr_rows.and_then(|rows| {
                        detect_ocr_text(
                            rows,
                            name,
                            id.as_deref(),
                            text,
                            *min_score,
                            *case_sensitive,
                        )
                    });
                }
            }
        }

        for (index, hit) in run_template_jobs(
            frame,
            &template_jobs,
            self.template_workers,
            self.template_pool.as_deref(),
        ) {
            hits[index] = hit;
        }
        hits.into_iter().flatten().collect()
    }

    pub fn template_worker_limit(&self) -> usize {
        self.template_workers
    }

    pub fn has_expensive_targets(&self) -> bool {
        self.targets.iter().any(|target| {
            matches!(
                target,
                PreparedTarget::Template { .. } | PreparedTarget::OcrText { .. }
            )
        })
    }
}

pub fn detect_targets(frame: &RgbFrame, targets: &[TargetConfig]) -> Vec<Match> {
    targets
        .iter()
        .filter_map(|target| match target {
            TargetConfig::Pixel {
                name,
                x,
                y,
                rgb,
                tolerance,
                id,
                ..
            } => detect_pixel(frame, name, id.as_deref(), *x, *y, *rgb, *tolerance),
            TargetConfig::Template { .. }
            | TargetConfig::OcrText { .. }
            | TargetConfig::Unknown => None,
        })
        .collect()
}

pub fn detect_ocr_text_targets(rows: &[OcrTextRow], targets: &[TargetConfig]) -> Vec<Match> {
    targets
        .iter()
        .filter_map(|target| match target {
            TargetConfig::OcrText {
                name,
                text,
                min_score,
                case_sensitive,
                id,
                ..
            } => detect_ocr_text(rows, name, id.as_deref(), text, *min_score, *case_sensitive),
            TargetConfig::Pixel { .. } | TargetConfig::Template { .. } | TargetConfig::Unknown => {
                None
            }
        })
        .collect()
}

pub fn detect_pixel(
    frame: &RgbFrame,
    name: &str,
    id: Option<&str>,
    x: u32,
    y: u32,
    expected: [u8; 3],
    tolerance: u8,
) -> Option<Match> {
    let actual = frame.pixel(x, y)?;
    let dist = actual
        .into_iter()
        .zip(expected)
        .map(|(actual, expected)| actual.abs_diff(expected))
        .max()
        .unwrap_or(0);
    if dist <= tolerance {
        Some(Match {
            target: name.to_string(),
            target_id: id.unwrap_or(name).to_string(),
            kind: "pixel".to_string(),
            score: 1.0 - f32::from(dist) / 255.0,
            box_xyxy: [
                x.saturating_sub(4),
                y.saturating_sub(4),
                x.saturating_add(4),
                y.saturating_add(4),
            ],
            scale: None,
            text: None,
        })
    } else {
        None
    }
}

pub fn detect_ocr_text(
    rows: &[OcrTextRow],
    name: &str,
    id: Option<&str>,
    needle: &str,
    min_score: f32,
    case_sensitive: bool,
) -> Option<Match> {
    let wanted = if case_sensitive {
        needle.to_string()
    } else {
        needle.to_lowercase()
    };
    for row in rows {
        if row
            .score
            .partial_cmp(&min_score)
            .is_none_or(|order| order.is_lt())
        {
            continue;
        }
        let matched = if case_sensitive {
            row.text.contains(&wanted)
        } else {
            row.text.to_lowercase().contains(&wanted)
        };
        if matched {
            return Some(Match {
                target: name.to_string(),
                target_id: id.unwrap_or(name).to_string(),
                kind: "ocr_text".to_string(),
                score: row.score,
                box_xyxy: row
                    .box_points
                    .as_deref()
                    .and_then(flatten_ocr_box)
                    .unwrap_or([0, 0, 0, 0]),
                scale: None,
                text: Some(row.text.clone()),
            });
        }
    }
    None
}

pub fn detect_template_scaled(
    frame: &RgbFrame,
    name: &str,
    id: Option<&str>,
    template: &RgbFrame,
    threshold: f32,
    scales: &[f64],
) -> Option<Match> {
    let base_template = GrayFrame::from_rgb(template);
    let frame_cache = GrayFrameCache::from_rgb(frame);
    let hit = find_template_scaled_with_cache(
        &frame_cache,
        &base_template,
        scales,
        Some(threshold),
        None,
    )?;
    if hit.score < threshold {
        return None;
    }
    Some(Match {
        target: name.to_string(),
        target_id: id.unwrap_or(name).to_string(),
        kind: "template".to_string(),
        score: hit.score,
        box_xyxy: hit.box_xyxy,
        scale: Some(hit.scale),
        text: None,
    })
}

pub fn find_template_scaled(
    frame: &RgbFrame,
    template: &RgbFrame,
    scales: &[f64],
) -> Option<TemplateMatch> {
    if scales.is_empty() {
        return None;
    }
    let base_template = GrayFrame::from_rgb(template);
    let frame_cache = GrayFrameCache::from_rgb(frame);
    find_template_scaled_with_cache(&frame_cache, &base_template, scales, None, None)
}

fn find_template_scaled_with_cache(
    frame_cache: &GrayFrameCache,
    base_template: &GrayFrame,
    scales: &[f64],
    threshold: Option<f32>,
    exact_index: Option<&ExactGrayIndex>,
) -> Option<TemplateMatch> {
    let mut best: Option<TemplateMatch> = None;
    for scale in scales {
        if !scaled_template_fits(frame_cache.full(), base_template, *scale) {
            continue;
        }
        let owned_template;
        let scaled_template = if is_identity_scale(*scale) {
            base_template
        } else {
            let Some(frame) = base_template.resize_by(*scale) else {
                continue;
            };
            owned_template = frame;
            &owned_template
        };
        if (*scale - 1.0).abs() < f64::EPSILON {
            if let Some(hit) =
                exact_index.and_then(|index| index.find(frame_cache.full(), scaled_template))
            {
                return Some(hit);
            }
        }
        let hit = find_template_best_gray_adaptive(frame_cache, scaled_template, threshold).map(
            |mut hit| {
                hit.scale = (*scale * 1_000_000.0).round() / 1_000_000.0;
                hit
            },
        );
        if let Some(hit) = hit {
            if best
                .as_ref()
                .map(|current| hit.score > current.score)
                .unwrap_or(true)
            {
                best = Some(hit);
            }
        }
    }
    best
}

pub fn find_template_exact(frame: &RgbFrame, template: &RgbFrame) -> Option<[u32; 4]> {
    if template.width == 0
        || template.height == 0
        || template.width > frame.width
        || template.height > frame.height
    {
        return None;
    }

    for y in 0..=(frame.height - template.height) {
        for x in 0..=(frame.width - template.width) {
            if template_matches_at(frame, template, x, y) {
                return Some([x, y, x + template.width, y + template.height]);
            }
        }
    }
    None
}

fn template_matches_at(frame: &RgbFrame, template: &RgbFrame, left: u32, top: u32) -> bool {
    for ty in 0..template.height {
        for tx in 0..template.width {
            if frame.pixel(left + tx, top + ty) != template.pixel(tx, ty) {
                return false;
            }
        }
    }
    true
}

fn flatten_ocr_box(points: &[[f32; 2]]) -> Option<[u32; 4]> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut seen = false;
    for [x, y] in points {
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        seen = true;
        min_x = min_x.min(*x);
        min_y = min_y.min(*y);
        max_x = max_x.max(*x);
        max_y = max_y.max(*y);
    }
    if !seen {
        return None;
    }
    Some([
        min_x.max(0.0) as u32,
        min_y.max(0.0) as u32,
        max_x.max(0.0) as u32,
        max_y.max(0.0) as u32,
    ])
}

fn run_template_jobs(
    frame: &RgbFrame,
    jobs: &[(usize, &PreparedTarget)],
    template_workers: usize,
    template_pool: Option<&ThreadPool>,
) -> Vec<(usize, Option<Match>)> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let frame_cache = GrayFrameCache::from_rgb(frame);
    let exact_index = ExactGrayIndex::for_jobs(frame_cache.full(), jobs);
    let worker_count = template_worker_count(template_workers, jobs.len());
    if worker_count <= 1 {
        return jobs
            .iter()
            .map(|(index, target)| {
                (
                    *index,
                    detect_prepared_template(&frame_cache, exact_index.as_ref(), target),
                )
            })
            .collect();
    }

    let frame_cache = &frame_cache;
    let exact_index = exact_index.as_ref();
    let cancellation = CANCEL.with(|slot| slot.borrow().clone());
    let pool = template_pool.expect("parallel template work requires a worker pool");
    pool.install(|| {
        jobs.par_iter()
            .with_max_len(1)
            .map(|(index, target)| {
                let work = || {
                    (
                        *index,
                        detect_prepared_template(frame_cache, exact_index, target),
                    )
                };
                if let Some(flag) = &cancellation {
                    with_cancellation(flag.clone(), work)
                } else {
                    work()
                }
            })
            .collect()
    })
}

fn template_worker_count(template_workers: usize, template_job_count: usize) -> usize {
    if template_job_count == 0 {
        0
    } else if template_job_count == 1 {
        1
    } else {
        template_workers.max(1).min(template_job_count)
    }
}

fn detect_prepared_template(
    frame_cache: &GrayFrameCache,
    exact_index: Option<&ExactGrayIndex>,
    target: &PreparedTarget,
) -> Option<Match> {
    let PreparedTarget::Template {
        name,
        id,
        threshold,
        scales,
        template,
    } = target
    else {
        return None;
    };
    let trace = std::env::var_os("SCREENWATCH_TEMPLATE_TRACE").is_some();
    let started = trace.then(Instant::now);
    let hit = find_prepared_template_scaled_with_cache(
        frame_cache,
        template,
        scales,
        Some(*threshold),
        exact_index,
    );
    if let Some(started) = started {
        let score = hit.as_ref().map(|item| item.score).unwrap_or(-1.0);
        eprintln!(
            "templateTrace target={} id={} elapsedMs={} score={:.4}",
            name,
            id.as_deref().unwrap_or(name),
            started.elapsed().as_millis(),
            score
        );
    }
    let hit = hit?;
    if hit.score < *threshold {
        return None;
    }
    Some(Match {
        target: name.to_string(),
        target_id: id.as_deref().unwrap_or(name).to_string(),
        kind: "template".to_string(),
        score: hit.score,
        box_xyxy: hit.box_xyxy,
        scale: Some(hit.scale),
        text: None,
    })
}

fn find_prepared_template_scaled_with_cache(
    frame_cache: &GrayFrameCache,
    base_template: &GrayFrame,
    scales: &[PreparedTemplateScale],
    threshold: Option<f32>,
    exact_index: Option<&ExactGrayIndex>,
) -> Option<TemplateMatch> {
    let mut best: Option<TemplateMatch> = None;
    for prepared in scales {
        if !scaled_template_fits(frame_cache.full(), base_template, prepared.scale) {
            continue;
        }
        let owned_template;
        let scaled_template = match &prepared.frame {
            Some(frame) => frame,
            None if is_identity_scale(prepared.scale) => base_template,
            None => {
                let Some(frame) = base_template.resize_by(prepared.scale) else {
                    continue;
                };
                owned_template = frame;
                &owned_template
            }
        };
        if is_identity_scale(prepared.scale) {
            if let Some(hit) =
                exact_index.and_then(|index| index.find(frame_cache.full(), scaled_template))
            {
                return Some(hit);
            }
        }
        let hit = find_template_best_gray_adaptive(frame_cache, scaled_template, threshold).map(
            |mut hit| {
                hit.scale = (prepared.scale * 1_000_000.0).round() / 1_000_000.0;
                hit
            },
        );
        if let Some(hit) = hit {
            if best
                .as_ref()
                .map(|current| hit.score > current.score)
                .unwrap_or(true)
            {
                best = Some(hit);
            }
        }
    }
    best
}

// Click-only uniqueness validation. Rolling sums use O(frame width) memory;
// ordered deviations and a Cauchy bound reject impossible locations early.
// Primary matching/scoring stays in the unmodified Screen Watch run path.
fn has_separate_peak(frame: &GrayFrame, template: &GrayFrame, hit: &Match) -> bool {
    let (tw, th) = (template.width, template.height);
    if tw > frame.width || th > frame.height {
        return false;
    }
    let count = (tw * th) as f64;
    let mean = template.pixels.iter().map(|v| *v as f64).sum::<f64>() / count;
    let mut samples: Vec<_> = template
        .pixels
        .iter()
        .enumerate()
        .map(|(i, v)| (i as u32 % tw, i as u32 / tw, *v as f64 - mean))
        .collect();
    let energy = samples.iter().map(|s| s.2 * s.2).sum::<f64>();
    if energy <= f32::EPSILON as f64 {
        return true;
    }
    samples.sort_unstable_by(|a, b| b.2.abs().total_cmp(&a.2.abs()));
    let mut sum = vec![0.0; frame.width as usize];
    let mut square = vec![0.0; frame.width as usize];
    for y in 0..th {
        for x in 0..frame.width {
            let v = frame.pixel(x, y) as f64;
            sum[x as usize] += v;
            square[x as usize] += v * v;
        }
    }
    let cutoff = (hit.score as f64 - 0.03).max(0.0);
    for y in 0..=frame.height - th {
        if cancelled() {
            return true;
        }
        if y > 0 {
            for x in 0..frame.width {
                let old = frame.pixel(x, y - 1) as f64;
                let new = frame.pixel(x, y + th - 1) as f64;
                sum[x as usize] += new - old;
                square[x as usize] += new * new - old * old;
            }
        }
        let mut total: f64 = sum[..tw as usize].iter().sum();
        let mut sq: f64 = square[..tw as usize].iter().sum();
        for x in 0..=frame.width - tw {
            if x > 0 {
                total += sum[(x + tw - 1) as usize] - sum[(x - 1) as usize];
                sq += square[(x + tw - 1) as usize] - square[(x - 1) as usize];
            }
            if x < hit.box_xyxy[2]
                && x + tw > hit.box_xyxy[0]
                && y < hit.box_xyxy[3]
                && y + th > hit.box_xyxy[1]
            {
                continue;
            }
            let avg = total / count;
            let frame_energy = (sq - total * avg).max(0.0);
            if frame_energy <= f32::EPSILON as f64 {
                continue;
            }
            let denominator = (frame_energy * energy).sqrt();
            let (mut dot, mut left_t, mut left_f) = (0.0, energy, frame_energy);
            let mut rejected = false;
            for (i, &(tx, ty, t)) in samples.iter().enumerate() {
                let f = frame.pixel(x + tx, y + ty) as f64 - avg;
                dot += t * f;
                left_t -= t * t;
                left_f -= f * f;
                if i % 16 == 15
                    && dot + (left_t.max(0.0) * left_f.max(0.0)).sqrt() + 1e-5
                        < cutoff * denominator
                {
                    rejected = true;
                    break;
                }
            }
            if !rejected && dot / denominator > cutoff + 1e-6 {
                return true;
            }
        }
    }
    false
}

fn scaled_template_fits(frame: &GrayFrame, template: &GrayFrame, scale: f64) -> bool {
    let Some((width, height)) = scaled_dimensions(template.width, template.height, scale) else {
        return false;
    };
    width <= frame.width
        && height <= frame.height
        && (is_identity_scale(scale)
            || scaled_gray_frame_bytes(template, scale)
                .is_some_and(|bytes| bytes <= MAX_SCALED_TEMPLATE_BYTES))
}

fn find_template_best_gray_adaptive(
    frame_cache: &GrayFrameCache,
    template: &GrayFrame,
    threshold: Option<f32>,
) -> Option<TemplateMatch> {
    if cancelled() {
        return None;
    }
    let fast = find_template_best_gray_fast(frame_cache, template, threshold);
    if cancelled() {
        return None;
    }
    let Some(threshold) = threshold.filter(|t| t.is_finite()) else {
        return fast;
    };
    if fast
        .as_ref()
        .is_some_and(|hit| hit.score >= threshold.max(0.95))
        || template.is_flat()
    {
        return fast;
    }
    // Coarse and sparse scores rank candidates; neither is an upper bound.
    // A failed fast search must not discard a valid full-resolution location.
    let cutoff = fast
        .as_ref()
        .map_or(threshold, |hit| hit.score.max(threshold));
    find_template_above_threshold(frame_cache, template, cutoff).or(fast)
}

fn find_template_best_gray_fast(
    frame_cache: &GrayFrameCache,
    template: &GrayFrame,
    threshold: Option<f32>,
) -> Option<TemplateMatch> {
    let frame = frame_cache.full();
    if should_try_exact_gray(frame, template) {
        if let Some(hit) =
            find_template_exact_gray_bounded(frame, template, EXACT_GRAY_MAX_POSITIONS)
        {
            return Some(hit);
        }
    }
    let Some((factor, coarse_templates)) = coarse_plan(frame, template) else {
        return find_template_best_gray_in_region_cached(
            frame,
            template,
            0,
            0,
            frame.width,
            frame.height,
            frame_cache.integral_for_factor(1.0),
        );
    };
    let Some(coarse_frame) = frame_cache.frame_for_factor(factor) else {
        return find_template_best_gray_in_region_cached(
            frame,
            template,
            0,
            0,
            frame.width,
            frame.height,
            frame_cache.integral_for_factor(1.0),
        );
    };
    if coarse_templates.is_empty() {
        return find_template_best_gray_in_region_cached(
            frame,
            template,
            0,
            0,
            frame.width,
            frame.height,
            frame_cache.integral_for_factor(1.0),
        );
    }

    let mut best: Option<TemplateMatch> = None;
    let coarse_integral = frame_cache.integral_for_factor(factor);
    let min_refine_score = coarse_refine_min_score(threshold);
    for coarse_template in &coarse_templates {
        if coarse_template.frame.width == 0
            || coarse_template.frame.height == 0
            || coarse_template.frame.width > coarse_frame.width
            || coarse_template.frame.height > coarse_frame.height
        {
            continue;
        }
        let coarse_template_area =
            u64::from(coarse_template.frame.width) * u64::from(coarse_template.frame.height);
        let candidate_limit = if coarse_template.frame.is_flat() {
            COARSE_CANDIDATES
        } else if coarse_template_area >= LARGE_COARSE_TEMPLATE_AREA {
            LARGE_TEXTURED_COARSE_CANDIDATES
        } else {
            TEXTURED_COARSE_CANDIDATES
        };
        for loc in candidate_locs(
            coarse_frame,
            &coarse_template.frame,
            candidate_limit,
            coarse_integral,
        ) {
            if min_refine_score
                .map(|minimum| loc.score < minimum)
                .unwrap_or(false)
            {
                continue;
            }
            if let Some(hit) = refine_template_match(
                frame,
                template,
                (loc.x, loc.y),
                factor,
                coarse_template.phase_x,
                coarse_template.phase_y,
                frame_cache.integral_for_factor(1.0),
            ) {
                if best
                    .as_ref()
                    .map(|current| hit.score > current.score)
                    .unwrap_or(true)
                {
                    best = Some(hit);
                }
            }
        }
    }
    best
}

fn should_try_exact_gray(frame: &GrayFrame, template: &GrayFrame) -> bool {
    if template.width == 0
        || template.height == 0
        || template.width > frame.width
        || template.height > frame.height
        || template.is_flat()
    {
        return false;
    }
    true
}

fn coarse_refine_min_score(threshold: Option<f32>) -> Option<f32> {
    let threshold = threshold?;
    if !threshold.is_finite() || threshold < COARSE_REFINE_MIN_THRESHOLD {
        return None;
    }
    Some(
        (threshold - COARSE_REFINE_SCORE_MARGIN)
            .max(COARSE_REFINE_SCORE_FLOOR)
            .min(threshold),
    )
}

#[cfg(test)]
fn find_template_exact_gray(frame: &GrayFrame, template: &GrayFrame) -> Option<TemplateMatch> {
    find_template_exact_gray_bounded(frame, template, u64::MAX)
}

fn find_template_exact_gray_bounded(
    frame: &GrayFrame,
    template: &GrayFrame,
    max_positions: u64,
) -> Option<TemplateMatch> {
    if template.width == 0
        || template.height == 0
        || template.width > frame.width
        || template.height > frame.height
        || max_positions == 0
    {
        return None;
    }

    let anchor = exact_match_anchor(template)?;
    let samples = exact_match_samples(template);
    let max_x = frame.width - template.width;
    let max_y = frame.height - template.height;
    find_template_exact_gray_in_bounds(
        frame,
        template,
        &anchor,
        samples,
        SearchBounds {
            left: 0,
            top: 0,
            max_x,
            max_y,
        },
        max_positions,
    )
}

fn find_template_exact_gray_in_region(
    frame: &GrayFrame,
    template: &GrayFrame,
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
) -> Option<TemplateMatch> {
    if template.width == 0
        || template.height == 0
        || template.width > frame.width
        || template.height > frame.height
        || right > frame.width
        || bottom > frame.height
        || right < left.saturating_add(template.width)
        || bottom < top.saturating_add(template.height)
    {
        return None;
    }
    let anchor = exact_match_anchor(template)?;
    let samples = exact_match_samples(template);
    let max_x = right - template.width;
    let max_y = bottom - template.height;
    find_template_exact_gray_in_bounds(
        frame,
        template,
        &anchor,
        samples,
        SearchBounds {
            left,
            top,
            max_x,
            max_y,
        },
        u64::MAX,
    )
}

fn find_template_exact_gray_in_bounds(
    frame: &GrayFrame,
    template: &GrayFrame,
    anchor: &ExactGrayAnchor,
    samples: &[(u32, u32, f32)],
    bounds: SearchBounds,
    max_positions: u64,
) -> Option<TemplateMatch> {
    if bounds.max_x < bounds.left || bounds.max_y < bounds.top || max_positions == 0 {
        return None;
    }
    let scan_width = bounds.max_x as usize + 1;
    let mut scanned_positions = 0u64;
    let scan_width = scan_width.saturating_sub(bounds.left as usize);
    for y in bounds.top..=bounds.max_y {
        if cancelled() {
            return None;
        }
        let row_start = ((y + anchor.y) * frame.width + bounds.left + anchor.x) as usize;
        let row = &frame.pixels[row_start..row_start + scan_width];
        'candidate: for (x_offset, value) in row.iter().enumerate() {
            if scanned_positions >= max_positions {
                return None;
            }
            scanned_positions += 1;
            if *value != anchor.value {
                continue;
            }
            let x = bounds.left + x_offset as u32;
            for (sample_x, sample_y, value) in samples {
                if frame.pixel(x + *sample_x, y + *sample_y) != *value {
                    continue 'candidate;
                }
            }
            if gray_template_matches_at(frame, template, x, y) {
                return Some(TemplateMatch {
                    score: 1.0,
                    box_xyxy: [x, y, x + template.width, y + template.height],
                    scale: 1.0,
                });
            }
        }
    }
    None
}

fn exact_match_anchor(template: &GrayFrame) -> Option<ExactGrayAnchor> {
    *template
        .exact_anchor
        .get_or_init(|| compute_exact_match_anchor(template))
}

fn compute_exact_match_anchor(template: &GrayFrame) -> Option<ExactGrayAnchor> {
    if template.width == 0 || template.height == 0 || template.pixels.is_empty() {
        return None;
    }

    let mut counts = HashMap::new();
    for value in &template.pixels {
        *counts.entry(value.to_bits()).or_insert(0usize) += 1;
    }

    let center_x_twice = i64::from(template.width.saturating_sub(1));
    let center_y_twice = i64::from(template.height.saturating_sub(1));
    let mut best: Option<((usize, i64, u32, u32), ExactGrayAnchor)> = None;
    for (index, value) in template.pixels.iter().enumerate() {
        let x = index as u32 % template.width;
        let y = index as u32 / template.width;
        let distance_from_center =
            (i64::from(x) * 2 - center_x_twice).abs() + (i64::from(y) * 2 - center_y_twice).abs();
        let key = (
            *counts.get(&value.to_bits()).unwrap_or(&usize::MAX),
            distance_from_center,
            y,
            x,
        );
        let anchor = ExactGrayAnchor {
            x,
            y,
            value: *value,
        };
        if best
            .as_ref()
            .map(|(best_key, _)| key < *best_key)
            .unwrap_or(true)
        {
            best = Some((key, anchor));
        }
    }
    best.map(|(_, anchor)| anchor)
}

fn exact_match_samples(template: &GrayFrame) -> &[(u32, u32, f32)] {
    template.exact_samples.get_or_init(|| {
        let mut samples = Vec::with_capacity(25);
        for y in sample_positions(template.height) {
            for x in sample_positions(template.width) {
                samples.push((x, y, template.pixel(x, y)));
            }
        }
        samples
    })
}

impl ExactGrayIndex {
    fn for_jobs(frame: &GrayFrame, jobs: &[(usize, &PreparedTarget)]) -> Option<Self> {
        let mut wanted = [false; 256];
        for (_, target) in jobs {
            let PreparedTarget::Template {
                scales, template, ..
            } = target
            else {
                continue;
            };
            if !scales
                .iter()
                .any(|scale| (scale.scale - 1.0).abs() < f64::EPSILON)
                || !should_try_exact_gray(frame, template)
            {
                continue;
            }
            if let Some(anchor) = exact_match_anchor(template) {
                wanted[gray_bucket(anchor.value)] = true;
            }
        }
        if !wanted.iter().any(|value| *value) {
            return None;
        }

        let mut index = Self {
            positions: std::array::from_fn(|_| Vec::new()),
            saturated: [false; 256],
        };
        for (position, value) in frame.pixels.iter().enumerate() {
            if position % 65536 == 0 && cancelled() {
                return None;
            }
            let bucket = gray_bucket(*value);
            if !wanted[bucket] || index.saturated[bucket] {
                continue;
            }
            let positions = &mut index.positions[bucket];
            if positions.len() >= EXACT_INDEX_MAX_BUCKET_POSITIONS {
                positions.clear();
                index.saturated[bucket] = true;
                continue;
            }
            positions.push(position as u32);
        }
        Some(index)
    }

    fn find(&self, frame: &GrayFrame, template: &GrayFrame) -> Option<TemplateMatch> {
        if !should_try_exact_gray(frame, template) {
            return None;
        }
        let anchor = exact_match_anchor(template)?;
        let bucket = gray_bucket(anchor.value);
        if self.saturated[bucket] {
            return None;
        }
        let samples = exact_match_samples(template);
        for position in &self.positions[bucket] {
            let anchor_x = *position % frame.width;
            let anchor_y = *position / frame.width;
            let Some(left) = anchor_x.checked_sub(anchor.x) else {
                continue;
            };
            let Some(top) = anchor_y.checked_sub(anchor.y) else {
                continue;
            };
            if left + template.width > frame.width || top + template.height > frame.height {
                continue;
            }
            if frame.pixels[*position as usize] != anchor.value {
                continue;
            }
            if samples
                .iter()
                .any(|(x, y, value)| frame.pixel(left + *x, top + *y) != *value)
            {
                continue;
            }
            if gray_template_matches_at(frame, template, left, top) {
                return Some(TemplateMatch {
                    score: 1.0,
                    box_xyxy: [left, top, left + template.width, top + template.height],
                    scale: 1.0,
                });
            }
        }
        None
    }
}

fn gray_bucket(value: f32) -> usize {
    value.clamp(0.0, 255.0) as usize
}

fn gray_template_matches_at(frame: &GrayFrame, template: &GrayFrame, left: u32, top: u32) -> bool {
    for ty in 0..template.height {
        let frame_start = ((top + ty) * frame.width + left) as usize;
        let template_start = (ty * template.width) as usize;
        let width = template.width as usize;
        if frame.pixels[frame_start..frame_start + width]
            != template.pixels[template_start..template_start + width]
        {
            return false;
        }
    }
    true
}

fn coarse_plan(frame: &GrayFrame, template: &GrayFrame) -> Option<(f64, Vec<CoarseTemplate>)> {
    let area = u64::from(frame.width) * u64::from(frame.height);
    if area >= QUARTER_AREA {
        if let Some(templates) = coarse_templates_for(template, 0.25) {
            return Some((0.25, templates));
        }
    }
    if area >= COARSE_AREA {
        if let Some(templates) = coarse_templates_for(template, 0.5) {
            return Some((0.5, templates));
        }
    }
    None
}

fn coarse_templates_for(template: &GrayFrame, factor: f64) -> Option<Vec<CoarseTemplate>> {
    let width = ((f64::from(template.width) * factor) as u32).max(1);
    let height = ((f64::from(template.height) * factor) as u32).max(1);
    let min_dim = if (factor - 0.5).abs() < f64::EPSILON {
        3
    } else if (factor - 0.25).abs() < f64::EPSILON {
        4
    } else if (factor - 0.125).abs() < f64::EPSILON {
        8
    } else {
        1
    };
    if width.min(height) < min_dim {
        return None;
    }

    let coarse = template.resize_area_by(factor)?;
    if template.is_flat() || !coarse.is_flat() {
        Some(vec![CoarseTemplate {
            phase_x: 0,
            phase_y: 0,
            frame: coarse,
        }])
    } else {
        None
    }
}

fn candidate_locs(
    frame: &GrayFrame,
    template: &GrayFrame,
    limit: usize,
    cached_integral: Option<&GrayFrameIntegral>,
) -> Vec<CandidateLoc> {
    if limit == 0
        || template.width == 0
        || template.height == 0
        || template.width > frame.width
        || template.height > frame.height
    {
        return Vec::new();
    }

    let radius = (template.width.min(template.height) / 2).max(2);
    let template_flat = template.is_flat();
    let sparse_samples = if template_flat {
        None
    } else {
        template.sparse_samples()
    };
    let template_stats = if sparse_samples.is_none() {
        template.mean_and_energy()
    } else {
        (0.0, 0.0)
    };
    let constant_value = template.constant_value();
    let owned_integral = cached_integral
        .is_none()
        .then(|| GrayFrameIntegral::from_frame(frame));
    let integral = cached_integral.or(owned_integral.as_ref());
    let flat_integral = constant_value.map(|value| {
        (
            integral.expect("candidate scoring integral should exist"),
            value,
        )
    });
    let max_x = frame.width - template.width;
    let max_y = frame.height - template.height;
    let pool_limit = limit
        .saturating_mul(COARSE_CANDIDATE_POOL_MULTIPLIER)
        .max(limit)
        .max(1);
    let mut pool = BinaryHeap::<CandidateLoc>::with_capacity(pool_limit);
    for y in 0..=max_y {
        if cancelled() {
            return Vec::new();
        }
        for x in 0..=max_x {
            let score = if let Some((integral, value)) = &flat_integral {
                integral.flat_difference_score(*value, template.width, template.height, x, y)
            } else if let Some(samples) = &sparse_samples {
                samples.score_at(frame, x, y)
            } else {
                score_template_at(
                    frame,
                    template,
                    template_flat,
                    template_stats,
                    x,
                    y,
                    integral,
                )
            };
            if template_flat && score >= PERFECT_SCORE_THRESHOLD {
                return vec![CandidateLoc { score, x, y }];
            }
            if pool.len() < pool_limit {
                pool.push(CandidateLoc { score, x, y });
                continue;
            }
            if let Some(mut worst) = pool.peek_mut() {
                if score > worst.score {
                    *worst = CandidateLoc { score, x, y };
                }
            }
        }
    }
    let mut pool = pool.into_vec();
    pool.sort_by(|a, b| b.score.total_cmp(&a.score));

    let mut suppressed = Vec::<(u32, u32, u32, u32)>::new();
    let mut locs = Vec::new();
    for CandidateLoc { score, x, y } in pool {
        if suppressed
            .iter()
            .any(|(x1, y1, x2, y2)| x >= *x1 && x < *x2 && y >= *y1 && y < *y2)
        {
            continue;
        }
        locs.push(CandidateLoc { score, x, y });
        if locs.len() >= limit {
            break;
        }
        suppressed.push((
            x.saturating_sub(radius),
            y.saturating_sub(radius),
            (x + radius + 1).min(max_x + 1),
            (y + radius + 1).min(max_y + 1),
        ));
    }
    locs
}

fn refine_template_match(
    frame: &GrayFrame,
    template: &GrayFrame,
    coarse_loc: (u32, u32),
    factor: f64,
    phase_x: u32,
    phase_y: u32,
    cached_integral: Option<&GrayFrameIntegral>,
) -> Option<TemplateMatch> {
    let x = (f64::from(coarse_loc.0) / factor).round() as i64 - i64::from(phase_x);
    let y = (f64::from(coarse_loc.1) / factor).round() as i64 - i64::from(phase_y);
    let coarse_step_margin = ((1.0 / factor).ceil() as u32).saturating_mul(2);
    let margin = REFINE_MARGIN.max(coarse_step_margin);
    let left = (x - i64::from(margin)).max(0) as u32;
    let top = (y - i64::from(margin)).max(0) as u32;
    let right =
        (x + i64::from(template.width) + i64::from(margin)).clamp(0, i64::from(frame.width)) as u32;
    let bottom = (y + i64::from(template.height) + i64::from(margin))
        .clamp(0, i64::from(frame.height)) as u32;
    find_template_best_gray_in_region_cached(
        frame,
        template,
        left,
        top,
        right,
        bottom,
        cached_integral,
    )
}

impl GrayFrame {
    fn from_rgb(frame: &RgbFrame) -> Self {
        let pixels = frame
            .pixels
            .chunks_exact(3)
            .map(|rgb| {
                0.299 * f32::from(rgb[0]) + 0.587 * f32::from(rgb[1]) + 0.114 * f32::from(rgb[2])
            })
            .collect();
        Self {
            width: frame.width,
            height: frame.height,
            pixels,
            ..Self::default()
        }
    }

    fn prepare_template_data(&self) {
        self.mean_and_energy();
        self.constant_value();
        if !self.is_flat() {
            exact_match_anchor(self);
            exact_match_samples(self);
            self.sparse_samples();
        }
    }

    fn sparse_samples(&self) -> Option<&SparseTemplateSamples> {
        self.sparse_samples
            .get_or_init(|| SparseTemplateSamples::from_template(self))
            .as_ref()
    }

    fn pixel(&self, x: u32, y: u32) -> f32 {
        self.pixels[(y * self.width + x) as usize]
    }

    fn resize_by(&self, scale: f64) -> Option<Self> {
        let (width, height) = scaled_dimensions(self.width, self.height, scale)?;
        let pixel_count = usize::try_from(width)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?;
        let bytes = pixel_count.checked_mul(std::mem::size_of::<f32>())?;
        if bytes > MAX_SCALED_TEMPLATE_BYTES {
            return None;
        }
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(pixel_count).ok()?;
        pixels.resize(pixel_count, 0.0);
        for y in 0..height {
            for x in 0..width {
                let src_x = ((f64::from(x) / scale).floor() as u32).min(self.width - 1);
                let src_y = ((f64::from(y) / scale).floor() as u32).min(self.height - 1);
                pixels[(y * width + x) as usize] = self.pixel(src_x, src_y);
            }
        }
        Some(Self {
            width,
            height,
            pixels,
            ..Self::default()
        })
    }

    fn resize_area_by(&self, scale: f64) -> Option<Self> {
        if scale <= 0.0 || self.width == 0 || self.height == 0 {
            return None;
        }
        if scale >= 1.0 {
            return self.resize_by(scale);
        }
        let width = ((f64::from(self.width) * scale) as u32).max(1);
        let height = ((f64::from(self.height) * scale) as u32).max(1);
        let mut pixels = vec![0.0; width as usize * height as usize];
        for y in 0..height {
            let source_top = ((f64::from(y) / scale).floor() as u32).min(self.height - 1);
            let source_bottom =
                (((f64::from(y + 1) / scale).ceil() as u32).max(source_top + 1)).min(self.height);
            for x in 0..width {
                let source_left = ((f64::from(x) / scale).floor() as u32).min(self.width - 1);
                let source_right = (((f64::from(x + 1) / scale).ceil() as u32)
                    .max(source_left + 1))
                .min(self.width);
                let mut sum = 0.0;
                let mut count = 0u32;
                for source_y in source_top..source_bottom {
                    for source_x in source_left..source_right {
                        sum += self.pixel(source_x, source_y);
                        count += 1;
                    }
                }
                pixels[(y * width + x) as usize] = sum / count.max(1) as f32;
            }
        }
        Some(Self {
            width,
            height,
            pixels,
            ..Self::default()
        })
    }

    fn mean_and_energy(&self) -> (f32, f32) {
        *self
            .mean_energy
            .get_or_init(|| self.compute_mean_and_energy())
    }

    fn compute_mean_and_energy(&self) -> (f32, f32) {
        let count = self.pixels.len() as f64;
        if count == 0.0 {
            return (0.0, 0.0);
        }
        let mean = self.pixels.iter().map(|v| *v as f64).sum::<f64>() / count;
        let energy = self
            .pixels
            .iter()
            .map(|value| {
                let delta = *value as f64 - mean;
                delta * delta
            })
            .sum::<f64>();
        (mean as f32, energy as f32)
    }

    fn is_flat(&self) -> bool {
        let (_, energy) = self.mean_and_energy();
        let variance = energy / self.pixels.len().max(1) as f32;
        variance.sqrt() < 1.0
    }

    fn constant_value(&self) -> Option<f32> {
        *self.constant.get_or_init(|| {
            let first = *self.pixels.first()?;
            self.pixels
                .iter()
                .all(|value| *value == first)
                .then_some(first)
        })
    }
}

struct GrayFrameCache {
    full: GrayFrame,
    half: OnceLock<Option<GrayFrame>>,
    quarter: OnceLock<Option<GrayFrame>>,
    full_integral: OnceLock<GrayFrameIntegral>,
    half_integral: OnceLock<GrayFrameIntegral>,
    quarter_integral: OnceLock<GrayFrameIntegral>,
}

impl GrayFrameCache {
    fn from_rgb(frame: &RgbFrame) -> Self {
        let full = GrayFrame::from_rgb(frame);
        Self {
            full,
            half: OnceLock::new(),
            quarter: OnceLock::new(),
            full_integral: OnceLock::new(),
            half_integral: OnceLock::new(),
            quarter_integral: OnceLock::new(),
        }
    }

    fn full(&self) -> &GrayFrame {
        &self.full
    }

    fn frame_for_factor(&self, factor: f64) -> Option<&GrayFrame> {
        if (factor - 1.0).abs() < f64::EPSILON {
            Some(&self.full)
        } else if (factor - 0.5).abs() < f64::EPSILON {
            self.half
                .get_or_init(|| self.resize_if_large_enough(0.5, COARSE_AREA))
                .as_ref()
        } else if (factor - 0.25).abs() < f64::EPSILON {
            self.quarter
                .get_or_init(|| self.resize_if_large_enough(0.25, QUARTER_AREA))
                .as_ref()
        } else {
            None
        }
    }

    fn resize_if_large_enough(&self, factor: f64, minimum_area: u64) -> Option<GrayFrame> {
        if u64::from(self.full.width) * u64::from(self.full.height) >= minimum_area {
            self.full.resize_area_by(factor)
        } else {
            None
        }
    }

    fn integral_for_factor(&self, factor: f64) -> Option<&GrayFrameIntegral> {
        if (factor - 1.0).abs() < f64::EPSILON {
            Some(
                self.full_integral
                    .get_or_init(|| GrayFrameIntegral::from_frame(&self.full)),
            )
        } else if (factor - 0.5).abs() < f64::EPSILON {
            let frame = self.frame_for_factor(factor)?;
            Some(
                self.half_integral
                    .get_or_init(|| GrayFrameIntegral::from_frame(frame)),
            )
        } else if (factor - 0.25).abs() < f64::EPSILON {
            let frame = self.frame_for_factor(factor)?;
            Some(
                self.quarter_integral
                    .get_or_init(|| GrayFrameIntegral::from_frame(frame)),
            )
        } else {
            None
        }
    }
}

struct GrayFrameIntegral {
    width: u32,
    sum: Vec<f64>,
    sum_sq: Vec<f64>,
}

impl GrayFrameIntegral {
    fn from_frame(frame: &GrayFrame) -> Self {
        let stride = frame.width as usize + 1;
        let mut sum = vec![0.0; stride * (frame.height as usize + 1)];
        let mut sum_sq = vec![0.0; sum.len()];
        for y in 0..frame.height as usize {
            let mut row_sum = 0.0;
            let mut row_sum_sq = 0.0;
            for x in 0..frame.width as usize {
                let value = f64::from(frame.pixels[y * frame.width as usize + x]);
                row_sum += value;
                row_sum_sq += value * value;
                let index = (y + 1) * stride + x + 1;
                sum[index] = sum[y * stride + x + 1] + row_sum;
                sum_sq[index] = sum_sq[y * stride + x + 1] + row_sum_sq;
            }
        }
        Self {
            width: frame.width,
            sum,
            sum_sq,
        }
    }

    fn flat_difference_score(
        &self,
        template_value: f32,
        template_width: u32,
        template_height: u32,
        left: u32,
        top: u32,
    ) -> f32 {
        let count = f64::from(template_width * template_height);
        let sum = self.region_sum(&self.sum, left, top, template_width, template_height);
        let sum_sq = self.region_sum(&self.sum_sq, left, top, template_width, template_height);
        let value = f64::from(template_value);
        let mse = (sum_sq - 2.0 * value * sum + count * value * value) / count;
        let rmse = mse.max(0.0).sqrt();
        (1.0 - (rmse / 255.0) as f32).clamp(0.0, 1.0)
    }

    fn window_mean_and_energy(&self, left: u32, top: u32, width: u32, height: u32) -> (f32, f32) {
        let count = f64::from(width * height);
        let sum = self.region_sum(&self.sum, left, top, width, height);
        let sum_sq = self.region_sum(&self.sum_sq, left, top, width, height);
        let mean = sum / count;
        let energy = (sum_sq - (sum * sum / count)).max(0.0);
        (mean as f32, energy as f32)
    }

    fn region_sum(&self, integral: &[f64], left: u32, top: u32, width: u32, height: u32) -> f64 {
        let stride = self.width as usize + 1;
        let x1 = left as usize;
        let y1 = top as usize;
        let x2 = (left + width) as usize;
        let y2 = (top + height) as usize;
        integral[y2 * stride + x2] + integral[y1 * stride + x1]
            - integral[y1 * stride + x2]
            - integral[y2 * stride + x1]
    }
}

fn find_template_best_gray_in_region_cached(
    frame: &GrayFrame,
    template: &GrayFrame,
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
    cached_integral: Option<&GrayFrameIntegral>,
) -> Option<TemplateMatch> {
    if template.width == 0
        || template.height == 0
        || template.width > frame.width
        || template.height > frame.height
        || right > frame.width
        || bottom > frame.height
        || right < left.saturating_add(template.width)
        || bottom < top.saturating_add(template.height)
    {
        return None;
    }
    let template_flat = template.is_flat();
    let template_stats = template.mean_and_energy();
    let constant_value = template.constant_value();
    let owned_integral = cached_integral
        .is_none()
        .then(|| GrayFrameIntegral::from_frame(frame));
    let integral = cached_integral.or(owned_integral.as_ref());
    let flat_integral = constant_value.map(|value| {
        (
            integral.expect("template scoring integral should exist"),
            value,
        )
    });
    if !template_flat {
        if let Some(hit) =
            find_template_exact_gray_in_region(frame, template, left, top, right, bottom)
        {
            return Some(hit);
        }
        if should_use_sparse_refine(template, left, top, right, bottom) {
            if let Some(hit) = find_template_best_gray_in_region_sparse_refine(
                frame,
                template,
                SearchBounds {
                    left,
                    top,
                    max_x: right - template.width,
                    max_y: bottom - template.height,
                },
                template_stats,
                integral,
            ) {
                return Some(hit);
            }
        }
    }
    let mut best: Option<TemplateMatch> = None;
    let max_x = right - template.width;
    let max_y = bottom - template.height;
    for y in top..=max_y {
        if cancelled() {
            return None;
        }
        for x in left..=max_x {
            let score = if let Some((integral, value)) = &flat_integral {
                integral.flat_difference_score(*value, template.width, template.height, x, y)
            } else {
                score_template_at(
                    frame,
                    template,
                    template_flat,
                    template_stats,
                    x,
                    y,
                    integral,
                )
            };
            if score >= PERFECT_SCORE_THRESHOLD {
                return Some(TemplateMatch {
                    score,
                    box_xyxy: [x, y, x + template.width, y + template.height],
                    scale: 1.0,
                });
            }
            if best
                .as_ref()
                .map(|current| score > current.score)
                .unwrap_or(true)
            {
                best = Some(TemplateMatch {
                    score,
                    box_xyxy: [x, y, x + template.width, y + template.height],
                    scale: 1.0,
                });
            }
        }
    }
    best
}

fn should_use_sparse_refine(
    template: &GrayFrame,
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
) -> bool {
    let area = u64::from(template.width) * u64::from(template.height);
    if area < SPARSE_REFINE_TEMPLATE_AREA
        || right < left.saturating_add(template.width)
        || bottom < top.saturating_add(template.height)
    {
        return false;
    }
    let positions = u64::from(right - left - template.width + 1)
        * u64::from(bottom - top - template.height + 1);
    positions > SPARSE_REFINE_CANDIDATES as u64
}

fn find_template_best_gray_in_region_sparse_refine(
    frame: &GrayFrame,
    template: &GrayFrame,
    bounds: SearchBounds,
    template_stats: (f32, f32),
    integral: Option<&GrayFrameIntegral>,
) -> Option<TemplateMatch> {
    let samples = template.sparse_samples()?;
    let mut pool = BinaryHeap::<CandidateLoc>::with_capacity(SPARSE_REFINE_CANDIDATES);
    for y in bounds.top..=bounds.max_y {
        if cancelled() {
            return None;
        }
        for x in bounds.left..=bounds.max_x {
            let score = samples.score_at(frame, x, y);
            if pool.len() < SPARSE_REFINE_CANDIDATES {
                pool.push(CandidateLoc { score, x, y });
                continue;
            }
            if let Some(mut worst) = pool.peek_mut() {
                if score > worst.score {
                    *worst = CandidateLoc { score, x, y };
                }
            }
        }
    }
    let mut candidates = pool.into_vec();
    candidates.sort_by(|a, b| b.score.total_cmp(&a.score));

    let mut best: Option<TemplateMatch> = None;
    for CandidateLoc { x, y, .. } in candidates {
        let score = normalized_cross_correlation(frame, template, template_stats, x, y, integral);
        if score >= PERFECT_SCORE_THRESHOLD {
            return Some(TemplateMatch {
                score,
                box_xyxy: [x, y, x + template.width, y + template.height],
                scale: 1.0,
            });
        }
        if best
            .as_ref()
            .map(|current| score > current.score)
            .unwrap_or(true)
        {
            best = Some(TemplateMatch {
                score,
                box_xyxy: [x, y, x + template.width, y + template.height],
                scale: 1.0,
            });
        }
    }
    best
}

fn score_template_at(
    frame: &GrayFrame,
    template: &GrayFrame,
    template_flat: bool,
    template_stats: (f32, f32),
    left: u32,
    top: u32,
    integral: Option<&GrayFrameIntegral>,
) -> f32 {
    if template_flat {
        flat_difference_score(frame, template, left, top)
    } else {
        normalized_cross_correlation(frame, template, template_stats, left, top, integral)
    }
}

fn flat_difference_score(frame: &GrayFrame, template: &GrayFrame, left: u32, top: u32) -> f32 {
    let mut sum_sq = 0.0f64;
    let count = (template.width * template.height) as f64;
    for ty in 0..template.height {
        for tx in 0..template.width {
            let delta = frame.pixel(left + tx, top + ty) as f64 - template.pixel(tx, ty) as f64;
            sum_sq += delta * delta;
        }
    }
    let rmse = (sum_sq / count).sqrt();
    (1.0 - rmse / 255.0).clamp(0.0, 1.0) as f32
}

fn normalized_cross_correlation(
    frame: &GrayFrame,
    template: &GrayFrame,
    template_stats: (f32, f32),
    left: u32,
    top: u32,
    integral: Option<&GrayFrameIntegral>,
) -> f32 {
    let (template_mean, template_energy) = template_stats;
    if template_energy <= f32::EPSILON {
        return flat_difference_score(frame, template, left, top);
    }
    let (window_mean, window_energy) = if let Some(integral) = integral {
        integral.window_mean_and_energy(left, top, template.width, template.height)
    } else {
        let count = (template.width * template.height) as f64;
        let mut window_sum = 0.0f64;
        for ty in 0..template.height {
            for tx in 0..template.width {
                window_sum += frame.pixel(left + tx, top + ty) as f64;
            }
        }
        let window_mean = window_sum / count;
        let mut window_energy = 0.0;
        for ty in 0..template.height {
            for tx in 0..template.width {
                let window_delta = frame.pixel(left + tx, top + ty) as f64 - window_mean;
                window_energy += window_delta * window_delta;
            }
        }
        (window_mean as f32, window_energy as f32)
    };
    let mut numerator = 0.0f64;
    for ty in 0..template.height {
        for tx in 0..template.width {
            let window_delta = frame.pixel(left + tx, top + ty) as f64 - window_mean as f64;
            let template_delta = template.pixel(tx, ty) as f64 - template_mean as f64;
            numerator += window_delta * template_delta;
        }
    }
    if window_energy <= f32::EPSILON {
        return flat_difference_score(frame, template, left, top);
    }
    (numerator / ((window_energy as f64).sqrt() * (template_energy as f64).sqrt())).clamp(-1.0, 1.0)
        as f32
}

fn resolve_path(base_dir: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    }
}

fn template_decode_error(path: &Path, err: png::DecodingError) -> DetectError {
    DetectError::TemplateDecode {
        path: path.to_path_buf(),
        message: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        detect_ocr_text_targets, detect_pixel, detect_targets, detect_template_scaled,
        find_template_exact, find_template_scaled, template_worker_count, DetectError, OcrTextRow,
        PreparedDetector, RgbFrame,
    };
    use crate::config::WatchConfig;
    use std::{fs::File, io::Cursor, path::Path, sync::Arc};

    #[test]
    fn exact_match_avoids_unused_pyramid_and_integral_allocations() {
        let mut frame = RgbFrame::new(1280, 720, vec![0; 1280 * 720 * 3]).unwrap();
        let pixels = vec![12, 31, 78, 22, 200, 190, 220, 31, 89, 99, 200, 43];
        frame.pixels[..6].copy_from_slice(&pixels[..6]);
        frame.pixels[1280 * 3..1280 * 3 + 6].copy_from_slice(&pixels[6..]);
        let template = super::GrayFrame::from_rgb(&RgbFrame::new(2, 2, pixels).unwrap());
        let cache = super::GrayFrameCache::from_rgb(&frame);
        let hit = super::find_template_best_gray_adaptive(&cache, &template, Some(0.9)).unwrap();
        assert_eq!(hit.box_xyxy, [0, 0, 2, 2]);
        assert!(cache.half.get().is_none());
        assert!(cache.quarter.get().is_none());
        assert!(cache.full_integral.get().is_none());
        assert!(cache.half_integral.get().is_none());
        assert!(cache.quarter_integral.get().is_none());
        let half = cache.frame_for_factor(0.5).unwrap();
        let expected_half = cache.full().resize_area_by(0.5).unwrap();
        assert_eq!(half.pixels, expected_half.pixels);
        assert!(std::ptr::eq(half, cache.frame_for_factor(0.5).unwrap()));
        assert!(cache.quarter.get().is_none());
    }

    #[test]
    fn impossible_scales_do_not_allocate_or_hide_a_later_valid_match() {
        let template = seeded_textured_template(4, 4, 17);
        let mut pixels = vec![0; 16 * 12 * 3];
        paste(&mut pixels, 16, 5, 6, &template);
        let frame = RgbFrame::new(16, 12, pixels).unwrap();
        let expected = find_template_scaled(&frame, &template, &[1.0]).unwrap();
        let actual = find_template_scaled(
            &frame,
            &template,
            &[f64::NAN, f64::INFINITY, 1_000_000.0, 1000.0, 1.0],
        )
        .unwrap();
        assert_eq!(actual, expected);

        let gray = super::GrayFrame::from_rgb(&template);
        // This would otherwise attempt a 4,000,000 x 4,000,000 allocation.
        assert!(gray.resize_by(1_000_000.0).is_none());
    }

    #[test]
    fn prepared_detector_rejects_resource_exhausting_scales_before_scanning() {
        let tmp = tempfile::tempdir().unwrap();
        let template = seeded_textured_template(100, 100, 23);
        write_png(&tmp.path().join("template.png"), &template);
        let config = WatchConfig::from_json_str(
            r#"{"targets":[{"kind":"template","name":"oversized","path":"template.png","scales":[1.0,1000.0]}]}"#,
        )
        .unwrap();
        let error = PreparedDetector::from_config(&config, tmp.path()).unwrap_err();
        assert!(matches!(
            error,
            DetectError::TemplateScaleTooLarge {
                scale: 1000.0,
                max_bytes: super::MAX_SCALED_TEMPLATE_BYTES,
                ..
            }
        ));
    }

    #[test]
    fn prepared_detector_skips_templates_larger_than_source_and_keeps_other_scales() {
        let tmp = tempfile::tempdir().unwrap();
        let template = seeded_textured_template(10, 10, 31);
        write_png(&tmp.path().join("template.png"), &template);
        let config = WatchConfig::from_json_str(
            r#"{"targets":[{"kind":"template","name":"target","path":"template.png","threshold":0.99,"scales":[400.0,1.0]}]}"#,
        )
        .unwrap();
        let detector = PreparedDetector::from_config(&config, tmp.path()).unwrap();
        let super::PreparedTarget::Template { scales, .. } = &detector.targets[0] else {
            unreachable!();
        };
        // The 64 MB scale is outside the retained-scale budget. A scan must
        // skip it before taking the on-demand allocation path.
        assert!(scales[0].frame.is_none());
        let result = detector.run(&template);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].box_xyxy, [0, 0, 10, 10]);
        assert_eq!(result[0].scale, Some(1.0));
    }

    #[test]
    fn template_metadata_cache_preserves_cold_and_warm_detection_results() {
        for template in [flat_template(8, 8, 81), seeded_textured_template(11, 9, 41)] {
            let cold = super::GrayFrame::from_rgb(&template);
            let prepared = cold.clone();
            prepared.prepare_template_data();
            assert_eq!(cold, prepared);
            assert_eq!(prepared.mean_and_energy(), cold.compute_mean_and_energy());
            assert_eq!(
                super::exact_match_anchor(&prepared),
                super::compute_exact_match_anchor(&cold)
            );
            assert!(std::ptr::eq(
                super::exact_match_samples(&prepared),
                super::exact_match_samples(&prepared)
            ));
            for matched in [false, true] {
                let mut pixels = vec![7; 48 * 40 * 3];
                if matched {
                    paste(&mut pixels, 48, 23, 19, &template);
                }
                let frame = RgbFrame::new(48, 40, pixels).unwrap();
                let cache = super::GrayFrameCache::from_rgb(&frame);
                let expected = super::find_template_best_gray_adaptive(&cache, &cold, Some(0.9));
                for _ in 0..3 {
                    assert_eq!(
                        super::find_template_best_gray_adaptive(&cache, &prepared, Some(0.9)),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn pixel_detection_matches_with_tolerance() {
        let frame = RgbFrame::new(3, 3, vec![0; 3 * 3 * 3]).unwrap();
        assert!(detect_pixel(&frame, "black", Some("id"), 1, 1, [0, 0, 0], 0).is_some());
        assert!(detect_pixel(&frame, "red", None, 1, 1, [255, 0, 0], 12).is_none());
    }

    #[test]
    fn detect_targets_keeps_target_identity() {
        let text = r#"{
          "regions": [{"name":"screen","monitor":1}],
          "targets": [{"kind":"pixel","id":"stable-id","name":"red-dot","x":1,"y":0,"rgb":[9,8,7],"tolerance":0}]
        }"#;
        let config = WatchConfig::from_json_str(text).unwrap();
        let frame = RgbFrame::new(2, 1, vec![0, 0, 0, 9, 8, 7]).unwrap();
        let matches = detect_targets(&frame, &config.targets);
        assert_eq!(matches[0].target_id, "stable-id");
    }

    #[test]
    fn ocr_text_detection_matches_case_insensitive_text_score_and_box() {
        let config = WatchConfig::from_json_str(
            r#"{
              "targets": [
                {"kind":"ocr_text","id":"ocr-id","name":"alert-text","text":"alert","min_score":0.5}
              ]
            }"#,
        )
        .unwrap();
        let rows = vec![
            ocr_row("quiet", 0.99, Some(vec![[1.0, 1.0], [3.0, 1.0]])),
            ocr_row(
                "ALERT-42",
                0.8,
                Some(vec![[10.2, 20.8], [30.9, 20.1], [30.4, 40.9], [10.0, 40.0]]),
            ),
        ];

        let matches = detect_ocr_text_targets(&rows, &config.targets);

        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].target_id, "ocr-id");
        assert_eq!(matches[0].kind, "ocr_text");
        assert_eq!(matches[0].score, 0.8);
        assert_eq!(matches[0].text.as_deref(), Some("ALERT-42"));
        assert_eq!(matches[0].box_xyxy, [10, 20, 30, 40]);
    }

    #[test]
    fn ocr_text_detection_respects_min_score_and_case_sensitive_flag() {
        let rows = vec![
            ocr_row("ALERT", f32::NAN, None),
            ocr_row("ALERT", 0.7, None),
        ];
        let config = WatchConfig::from_json_str(
            r#"{
              "targets": [
                {"kind":"ocr_text","name":"too-strict","text":"ALERT","min_score":0.8},
                {"kind":"ocr_text","name":"case-miss","text":"alert","min_score":0.1,"case_sensitive":true},
                {"kind":"ocr_text","name":"case-hit","text":"ALERT","min_score":0.1,"case_sensitive":true}
              ]
            }"#,
        )
        .unwrap();

        let matches = detect_ocr_text_targets(&rows, &config.targets);

        assert_eq!(
            matches
                .iter()
                .map(|item| item.target.as_str())
                .collect::<Vec<_>>(),
            vec!["case-hit"]
        );
        assert_eq!(matches[0].box_xyxy, [0, 0, 0, 0]);
        assert_eq!(matches[0].score, 0.7);
    }

    #[test]
    fn ocr_text_detection_matches_unicode_contains() {
        let config = WatchConfig::from_json_str(
            r#"{
              "targets": [
                {"kind":"ocr_text","id":"zh-id","name":"zh-ready","text":"准备","min_score":0.5}
              ]
            }"#,
        )
        .unwrap();
        let rows = vec![ocr_row(
            "准备好了",
            0.88,
            Some(vec![[5.0, 6.0], [45.0, 6.0], [45.0, 26.0], [5.0, 26.0]]),
        )];

        let matches = detect_ocr_text_targets(&rows, &config.targets);

        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].target_id, "zh-id");
        assert_eq!(matches[0].text.as_deref(), Some("准备好了"));
        assert_eq!(matches[0].box_xyxy, [5, 6, 45, 26]);
    }

    #[test]
    fn exact_template_detection_finds_box() {
        let frame = RgbFrame::new(
            4,
            3,
            vec![
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
                0, 0, 0, 1, 2, 3, 4, 5, 6, 0, 0, 0, //
                0, 0, 0, 7, 8, 9, 10, 11, 12, 0, 0, 0,
            ],
        )
        .unwrap();
        let template = RgbFrame::new(2, 2, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]).unwrap();
        assert_eq!(find_template_exact(&frame, &template), Some([1, 1, 3, 3]));
    }

    #[test]
    fn exact_gray_template_detection_uses_rarest_anchor_and_checks_all_columns() {
        let template = super::GrayFrame {
            width: 3,
            height: 3,
            pixels: vec![
                10.0, 10.0, 10.0, //
                10.0, 10.0, 99.0, //
                10.0, 10.0, 10.0,
            ],
            ..Default::default()
        };
        let anchor = super::exact_match_anchor(&template).unwrap();
        assert_eq!(
            anchor,
            super::ExactGrayAnchor {
                x: 2,
                y: 1,
                value: 99.0
            }
        );

        let mut pixels = vec![1.0; 8 * 6];
        for y in 0..template.height {
            for x in 0..template.width {
                pixels[((y + 2) * 8 + x + 4) as usize] = template.pixel(x, y);
            }
        }
        let frame = super::GrayFrame {
            width: 8,
            height: 6,
            pixels,
            ..Default::default()
        };

        let hit = super::find_template_exact_gray(&frame, &template).unwrap();

        assert_eq!(hit.box_xyxy, [4, 2, 7, 5]);
        assert_eq!(hit.score, 1.0);
    }

    #[test]
    fn textured_template_detection_returns_best_box_and_score() {
        let mut pixels = vec![0; 8 * 8 * 3];
        let template = RgbFrame::new(
            3,
            3,
            vec![
                20, 20, 20, 80, 80, 80, 140, 140, 140, //
                40, 40, 40, 100, 100, 100, 160, 160, 160, //
                60, 60, 60, 120, 120, 120, 180, 180, 180,
            ],
        )
        .unwrap();
        paste(&mut pixels, 8, 2, 4, &template);
        let frame = RgbFrame::new(8, 8, pixels).unwrap();
        let hit = find_template_scaled(&frame, &template, &[1.0]).unwrap();
        assert_eq!(hit.box_xyxy, [2, 4, 5, 7]);
        assert!(hit.score > 0.999);
    }

    #[test]
    fn scaled_template_detection_uses_python_style_floor_dimensions() {
        let template = RgbFrame::new(
            4,
            4,
            vec![
                10, 10, 10, 30, 30, 30, 50, 50, 50, 70, 70, 70, //
                20, 20, 20, 40, 40, 40, 60, 60, 60, 80, 80, 80, //
                90, 90, 90, 110, 110, 110, 130, 130, 130, 150, 150, 150, //
                100, 100, 100, 120, 120, 120, 140, 140, 140, 160, 160, 160,
            ],
        )
        .unwrap();
        let scaled = super::GrayFrame::from_rgb(&template)
            .resize_by(1.5)
            .unwrap();
        assert_eq!((scaled.width, scaled.height), (6, 6));

        let mut pixels = vec![0; 12 * 12 * 3];
        let scaled_rgb = gray_to_rgb(&scaled);
        paste(&mut pixels, 12, 5, 3, &scaled_rgb);
        let frame = RgbFrame::new(12, 12, pixels).unwrap();
        let hit =
            detect_template_scaled(&frame, "target", Some("id"), &template, 0.99, &[1.0, 1.5])
                .unwrap();
        assert_eq!(hit.target_id, "id");
        assert_eq!(hit.box_xyxy, [5, 3, 11, 9]);
        assert_eq!(hit.scale, Some(1.5));
    }

    #[test]
    fn large_frame_template_detection_uses_coarse_refine_without_missing_unaligned_hit() {
        let template = textured_template(6, 6);
        let left = 777;
        let top = 555;
        let mut pixels = vec![5; 2560 * 1440 * 3];
        paste(&mut pixels, 2560, left, top, &template);
        let frame = RgbFrame::new(2560, 1440, pixels).unwrap();

        let hit = find_template_scaled(&frame, &template, &[1.0]).unwrap();

        assert_eq!(hit.box_xyxy, [left, top, left + 6, top + 6]);
        assert!(hit.score > 0.999);
    }

    #[test]
    fn coarse_plan_skips_textured_templates_when_downscale_loses_detail() {
        let frame = super::GrayFrame {
            width: 2560,
            height: 1440,
            pixels: Vec::new(),
            ..Default::default()
        };
        let mut pixels = Vec::new();
        for y in 0..6 {
            for x in 0..6 {
                pixels.push(if (x + y) % 2 == 0 { 0.0 } else { 255.0 });
            }
        }
        let template = super::GrayFrame {
            width: 6,
            height: 6,
            pixels,
            ..Default::default()
        };

        assert!(super::coarse_plan(&frame, &template).is_none());
    }

    #[test]
    #[ignore = "pure-memory release timing"]
    fn benchmark_reliable_search() {
        for size in [22, 44, 128] {
            let template = seeded_textured_template(size, size + 6, 71);
            let mut random = 113u32;
            let frame = RgbFrame::new(
                2049,
                1152,
                (0..2049 * 1152 * 3)
                    .map(|_| {
                        random ^= random << 13;
                        random ^= random >> 17;
                        random ^= random << 5;
                        random as u8
                    })
                    .collect(),
            )
            .unwrap();
            let started = std::time::Instant::now();
            let found = detect_template_scaled(&frame, "target", None, &template, 0.9, &[1.0]);
            println!(
                "reliableSearch size={size} elapsed={:?} hit={:?}",
                started.elapsed(),
                found.map(|h| (h.score, h.box_xyxy))
            );
        }
    }

    #[test]
    fn near_exact_target_survives_sparse_sample_changes() {
        let template = seeded_textured_template(64, 64, 71);
        let mut changed = template.clone();
        // A small overlay/antialiasing change at the old 5x5 sample grid must
        // not discard a target whose full-pixel correlation still exceeds 98%.
        for y in super::sample_positions(template.height) {
            for x in super::sample_positions(template.width) {
                let i = ((y * template.width + x) * 3) as usize;
                for channel in &mut changed.pixels[i..i + 3] {
                    *channel = 255 - *channel;
                }
            }
        }
        let mut frame = seeded_textured_template(320, 180, 113);
        paste(&mut frame.pixels, frame.width, 197, 97, &changed);
        let gray = super::GrayFrame::from_rgb(&frame);
        let target = super::GrayFrame::from_rgb(&template);
        let actual = super::normalized_cross_correlation(
            &gray,
            &target,
            target.mean_and_energy(),
            197,
            97,
            None,
        );
        assert!(actual > 0.98, "full score={actual}");
        let found = detect_template_scaled(&frame, "target", None, &template, 0.98, &[1.0]);
        assert!(
            found.is_some(),
            "full score={actual}, search missed the target"
        );
        assert_eq!(found.unwrap().box_xyxy, [197, 97, 261, 161]);
    }

    #[test]
    fn cancellation_stops_bounded_search_and_resets_its_scope() {
        let flag = Arc::new(super::AtomicBool::new(true));
        let template = super::GrayFrame::from_rgb(&seeded_textured_template(44, 50, 71));
        let cache = super::GrayFrameCache::from_rgb(&seeded_textured_template(400, 300, 23));
        super::with_cancellation(flag, || {
            assert!(super::find_template_above_threshold(&cache, &template, 0.9).is_none());
            assert!(super::cancelled());
        });
        assert!(!super::cancelled());
    }

    #[test]
    fn large_template_constant_window_keeps_difference_score() {
        let target = super::GrayFrame {
            width: 512,
            height: 512,
            pixels: (0..512 * 512)
                .map(|i| if i % 2 == 0 { 120.0 } else { 255.0 })
                .collect(),
            ..Default::default()
        };
        let cache = super::GrayFrameCache::from_rgb(&flat_template(512, 512, 120));
        let expected = super::flat_difference_score(cache.full(), &target, 0, 0);
        let hit = super::find_template_above_threshold(&cache, &target, 0.625).unwrap();
        assert!((hit.score - expected).abs() < 1e-6);
    }

    #[test]
    fn bounded_search_agrees_with_full_pixel_oracle() {
        for seed in 1..=12 {
            let template_rgb = seeded_textured_template(7 + seed % 5, 9, seed);
            let mut frame_rgb = seeded_textured_template(41, 29, seed + 50);
            let (left, top) = (seed * 2, 11);
            paste(&mut frame_rgb.pixels, 41, left, top, &template_rgb);
            let i = ((top * 41 + left) * 3) as usize;
            frame_rgb.pixels[i] ^= 127;
            let cache = super::GrayFrameCache::from_rgb(&frame_rgb);
            let template = super::GrayFrame::from_rgb(&template_rgb);
            let mut oracle = -1.0f32;
            for y in 0..=29 - template.height {
                for x in 0..=41 - template.width {
                    oracle = oracle.max(super::normalized_cross_correlation(
                        cache.full(),
                        &template,
                        template.mean_and_energy(),
                        x,
                        y,
                        None,
                    ));
                }
            }
            for threshold in [0.5, 0.9, 0.98, 0.9999] {
                let hit = super::find_template_above_threshold(&cache, &template, threshold);
                assert_eq!(
                    hit.is_some(),
                    oracle >= threshold,
                    "seed={seed} threshold={threshold} oracle={oracle}"
                );
                if let Some(hit) = hit {
                    assert!((hit.score - oracle).abs() < 0.0001);
                }
            }
        }
    }

    #[test]
    fn coarse_search_recovers_unaligned_noisy_targets() {
        let template = seeded_textured_template(44, 50, 71);
        let mut changed = template.clone();
        for value in &mut changed.pixels {
            *value = value.saturating_add(1);
        }
        for (left, top) in [(777, 555), (778, 556)] {
            let mut pixels = vec![35; 1280 * 720 * 3];
            paste(&mut pixels, 1280, left, top, &changed);
            let frame = RgbFrame::new(1280, 720, pixels).unwrap();
            let hit =
                detect_template_scaled(&frame, "target", None, &template, 0.98, &[1.0]).unwrap();
            assert_eq!(hit.box_xyxy, [left, top, left + 44, top + 50]);
            assert!(hit.score > 0.99);
        }
    }

    #[test]
    fn sparse_refine_search_includes_bounded_right_and_bottom_edges() {
        let template_rgb = seeded_textured_template(32, 32, 9);
        let template = super::GrayFrame::from_rgb(&template_rgb);
        let search_left = 7;
        let search_top = 5;
        let search_right = 70;
        let search_bottom = 66;
        let hit_left = search_right - template.width;
        let hit_top = search_bottom - template.height;
        let mut pixels = vec![7; 80 * 72 * 3];
        paste(&mut pixels, 80, hit_left, hit_top, &template_rgb);

        let changed = (((hit_top + 17) * 80 + hit_left + 11) * 3) as usize;
        pixels[changed] = pixels[changed].saturating_add(1);
        let frame = super::GrayFrame::from_rgb(&RgbFrame::new(80, 72, pixels).unwrap());

        assert!(super::should_use_sparse_refine(
            &template,
            search_left,
            search_top,
            search_right,
            search_bottom,
        ));
        assert!(super::find_template_exact_gray_in_region(
            &frame,
            &template,
            search_left,
            search_top,
            search_right,
            search_bottom,
        )
        .is_none());

        let hit = super::find_template_best_gray_in_region_cached(
            &frame,
            &template,
            search_left,
            search_top,
            search_right,
            search_bottom,
            None,
        )
        .unwrap();

        assert_eq!(
            hit.box_xyxy,
            [hit_left, hit_top, search_right, search_bottom]
        );
        assert!(hit.score > 0.99);
    }

    #[test]
    fn exact_gray_search_skips_flat_templates_and_bounds_large_scans() {
        let small_frame = gray_frame(400, 300, 0.0);
        let large_frame = gray_frame(1280, 720, 0.0);
        let textured = super::GrayFrame::from_rgb(&textured_template(12, 12));
        let flat = gray_frame(12, 12, 90.0);

        assert!(super::should_try_exact_gray(&small_frame, &textured));
        assert!(super::should_try_exact_gray(&large_frame, &textured));
        assert!(super::find_template_exact_gray_bounded(&large_frame, &textured, 1).is_none());
        assert!(!super::should_try_exact_gray(&small_frame, &flat));
    }

    #[test]
    fn flat_template_uses_difference_score_instead_of_correlation() {
        let template = RgbFrame::new(2, 2, vec![90; 2 * 2 * 3]).unwrap();
        let mut pixels = vec![0; 5 * 5 * 3];
        paste(&mut pixels, 5, 3, 1, &template);
        let frame = RgbFrame::new(5, 5, pixels).unwrap();
        let hit = find_template_scaled(&frame, &template, &[1.0]).unwrap();
        assert_eq!(hit.box_xyxy, [3, 1, 5, 3]);
        assert_eq!(hit.score, 1.0);
    }

    #[test]
    fn gray_frame_integral_score_matches_pixel_difference_score() {
        let frame = super::GrayFrame {
            width: 4,
            height: 3,
            pixels: vec![
                10.0, 20.0, 30.0, 40.0, //
                50.0, 60.0, 70.0, 80.0, //
                90.0, 100.0, 110.0, 120.0,
            ],
            ..Default::default()
        };
        let template = super::GrayFrame {
            width: 2,
            height: 2,
            pixels: vec![60.0; 4],
            ..Default::default()
        };
        let integral = super::GrayFrameIntegral::from_frame(&frame);

        assert_eq!(
            integral.flat_difference_score(60.0, 2, 2, 1, 1),
            super::flat_difference_score(&frame, &template, 1, 1)
        );
    }

    #[test]
    fn gray_frame_integral_ncc_matches_uncached_window_stats() {
        let frame = super::GrayFrame {
            width: 4,
            height: 3,
            pixels: vec![
                10.0, 20.0, 30.0, 40.0, //
                50.0, 60.0, 70.0, 80.0, //
                90.0, 100.0, 110.0, 120.0,
            ],
            ..Default::default()
        };
        let template = super::GrayFrame {
            width: 2,
            height: 2,
            pixels: vec![20.0, 30.0, 60.0, 70.0],
            ..Default::default()
        };
        let stats = template.mean_and_energy();
        let integral = super::GrayFrameIntegral::from_frame(&frame);

        let uncached = super::normalized_cross_correlation(&frame, &template, stats, 1, 0, None);
        let cached =
            super::normalized_cross_correlation(&frame, &template, stats, 1, 0, Some(&integral));

        assert!((cached - uncached).abs() < 1e-6);
    }

    #[test]
    fn sparse_texture_candidate_score_prefers_exact_window() {
        let template = super::GrayFrame {
            width: 3,
            height: 3,
            pixels: vec![
                20.0, 80.0, 140.0, //
                40.0, 100.0, 160.0, //
                60.0, 120.0, 180.0,
            ],
            ..Default::default()
        };
        let mut pixels = vec![0.0; 5 * 5];
        for y in 0..template.height {
            for x in 0..template.width {
                pixels[((y + 1) * 5 + x + 1) as usize] = template.pixel(x, y);
            }
        }
        let frame = super::GrayFrame {
            width: 5,
            height: 5,
            pixels,
            ..Default::default()
        };
        let samples = super::SparseTemplateSamples::from_template(&template).unwrap();

        let exact = samples.score_at(&frame, 1, 1);
        let shifted = samples.score_at(&frame, 0, 0);

        assert!(exact > 0.999);
        assert!(shifted < exact);
    }

    #[test]
    fn template_threshold_filters_weak_matches() {
        let template = RgbFrame::new(2, 2, vec![200; 2 * 2 * 3]).unwrap();
        let frame = RgbFrame::new(3, 3, vec![0; 3 * 3 * 3]).unwrap();
        assert!(detect_template_scaled(&frame, "target", None, &template, 0.95, &[1.0]).is_none());
    }

    #[test]
    fn prepared_detector_loads_relative_png_templates_and_preserves_target_order() {
        let tmp = tempfile::tempdir().unwrap();
        let template = RgbFrame::new(
            2,
            2,
            vec![
                5, 5, 5, 25, 25, 25, //
                45, 45, 45, 65, 65, 65,
            ],
        )
        .unwrap();
        write_png(&tmp.path().join("target.png"), &template);

        let config = WatchConfig::from_json_str(
            r#"{
              "targets": [
                {"kind":"pixel","id":"pixel-id","name":"pixel","x":0,"y":0,"rgb":[9,8,7],"tolerance":0},
                {"kind":"template","id":"template-id","name":"template","path":"target.png","threshold":0.99,"scales":[1.0]}
              ]
            }"#,
        )
        .unwrap();
        let detector = PreparedDetector::from_config(&config, tmp.path()).unwrap();
        let mut pixels = vec![0; 5 * 5 * 3];
        pixels[0..3].copy_from_slice(&[9, 8, 7]);
        paste(&mut pixels, 5, 3, 2, &template);
        let frame = RgbFrame::new(5, 5, pixels).unwrap();
        let matches = detector.run(&frame);
        assert_eq!(
            matches
                .iter()
                .map(|item| item.target_id.as_str())
                .collect::<Vec<_>>(),
            vec!["pixel-id", "template-id"]
        );
        assert_eq!(matches[1].box_xyxy, [3, 2, 5, 4]);
    }

    #[test]
    fn prepared_detector_loads_common_image_template_formats() {
        let tmp = tempfile::tempdir().unwrap();
        let template = RgbFrame::new(
            2,
            2,
            vec![
                10, 20, 30, 40, 50, 60, //
                70, 80, 90, 100, 110, 120,
            ],
        )
        .unwrap();
        write_image(
            &tmp.path().join("target.bmp"),
            &template,
            image::ImageFormat::Bmp,
        );

        let config = WatchConfig::from_json_str(
            r#"{
              "targets": [
                {"kind":"template","id":"template-id","name":"template","path":"target.bmp","threshold":0.99,"scales":[1.0]}
              ]
            }"#,
        )
        .unwrap();
        let detector = PreparedDetector::from_config(&config, tmp.path()).unwrap();
        let mut pixels = vec![0; 5 * 5 * 3];
        paste(&mut pixels, 5, 2, 1, &template);
        let frame = RgbFrame::new(5, 5, pixels).unwrap();

        let matches = detector.run(&frame);

        assert_eq!(matches[0].target_id, "template-id");
        assert_eq!(matches[0].box_xyxy, [2, 1, 4, 3]);
    }

    #[test]
    fn prepared_detector_uses_configured_template_worker_limit_and_keeps_order() {
        let tmp = tempfile::tempdir().unwrap();
        let one = RgbFrame::new(2, 2, vec![80; 2 * 2 * 3]).unwrap();
        let two = RgbFrame::new(2, 2, vec![180; 2 * 2 * 3]).unwrap();
        write_png(&tmp.path().join("one.png"), &one);
        write_png(&tmp.path().join("two.png"), &two);
        let config = WatchConfig::from_json_str(
            r#"{
              "template_workers": 2,
              "targets": [
                {"kind":"template","id":"one-id","name":"one","path":"one.png","threshold":0.99,"scales":[1.0]},
                {"kind":"template","id":"two-id","name":"two","path":"two.png","threshold":0.99,"scales":[1.0]},
                {"kind":"pixel","id":"pixel-id","name":"pixel","x":0,"y":0,"rgb":[9,8,7],"tolerance":0}
              ]
            }"#,
        )
        .unwrap();
        let detector = PreparedDetector::from_config(&config, tmp.path()).unwrap();
        let mut pixels = vec![0; 8 * 5 * 3];
        pixels[0..3].copy_from_slice(&[9, 8, 7]);
        paste(&mut pixels, 8, 1, 1, &one);
        paste(&mut pixels, 8, 5, 2, &two);
        let frame = RgbFrame::new(8, 5, pixels).unwrap();

        let matches = detector.run(&frame);

        assert_eq!(detector.template_worker_limit(), 2);
        assert_eq!(
            template_worker_count(detector.template_worker_limit(), 2),
            2
        );
        assert_eq!(
            matches
                .iter()
                .map(|item| item.target_id.as_str())
                .collect::<Vec<_>>(),
            vec!["one-id", "two-id", "pixel-id"]
        );
        assert_eq!(matches[0].box_xyxy, [1, 1, 3, 3]);
        assert_eq!(matches[1].box_xyxy, [5, 2, 7, 4]);
    }

    #[test]
    fn prepared_detector_clone_reuses_the_bounded_template_pool() {
        let tmp = tempfile::tempdir().unwrap();
        let one = RgbFrame::new(2, 2, vec![80; 2 * 2 * 3]).unwrap();
        let two = RgbFrame::new(3, 3, vec![180; 3 * 3 * 3]).unwrap();
        write_png(&tmp.path().join("one.png"), &one);
        write_png(&tmp.path().join("two.png"), &two);
        let config = WatchConfig::from_json_str(
            r#"{
              "template_workers": 8,
              "targets": [
                {"kind":"template","name":"one","path":"one.png","threshold":0.99,"scales":[1.0]},
                {"kind":"template","name":"two","path":"two.png","threshold":0.99,"scales":[1.0]}
              ]
            }"#,
        )
        .unwrap();

        let detector = PreparedDetector::from_config(&config, tmp.path()).unwrap();
        let clone = detector.clone();
        let pool = detector.template_pool.as_ref().unwrap();

        assert_eq!(pool.current_num_threads(), 2);
        assert!(Arc::ptr_eq(pool, clone.template_pool.as_ref().unwrap()));
        assert_eq!(detector, clone);
    }

    #[test]
    fn parallel_template_pool_matches_serial_results_for_uneven_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = [
            seeded_textured_template(3, 3, 1),
            seeded_textured_template(7, 5, 2),
            seeded_textured_template(11, 9, 3),
            seeded_textured_template(17, 13, 4),
        ];
        let mut targets = Vec::new();
        let mut pixels = vec![7u8; 96 * 64 * 3];
        for (index, template) in templates.iter().enumerate() {
            let file_name = format!("uneven-{index}.png");
            write_png(&tmp.path().join(&file_name), template);
            paste(
                &mut pixels,
                96,
                5 + index as u32 * 20,
                7 + index as u32 * 9,
                template,
            );
            targets.push(serde_json::json!({
                "kind": "template",
                "id": format!("uneven-{index}"),
                "name": format!("uneven-{index}"),
                "path": file_name,
                "threshold": 0.99,
                "scales": [1.0]
            }));
        }
        let config_for = |workers| {
            WatchConfig::from_json_str(
                &serde_json::json!({
                    "template_workers": workers,
                    "targets": targets,
                })
                .to_string(),
            )
            .unwrap()
        };
        let serial = PreparedDetector::from_config(&config_for(1), tmp.path()).unwrap();
        let parallel = PreparedDetector::from_config(&config_for(4), tmp.path()).unwrap();
        let frame = RgbFrame::new(96, 64, pixels).unwrap();

        assert_eq!(parallel.run(&frame), serial.run(&frame));
    }

    #[test]
    fn template_worker_count_caps_to_jobs_and_clamps_zero_limit() {
        assert_eq!(template_worker_count(8, 0), 0);
        assert_eq!(template_worker_count(8, 1), 1);
        assert_eq!(template_worker_count(8, 2), 2);
        assert_eq!(template_worker_count(2, 8), 2);
        assert_eq!(template_worker_count(0, 3), 1);
    }

    #[test]
    #[ignore = "benchmark gate; run through scripts\\template-benchmark.ps1"]
    fn benchmark_large_frame_many_template_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let frame_width = 2560;
        let frame_height = 1440;
        let template_count = 8usize;
        let mut frame_pixels = vec![3u8; frame_width as usize * frame_height as usize * 3];
        let mut targets = Vec::new();
        let mut expected_boxes = Vec::new();

        for index in 0..template_count {
            let value = 40 + index as u8 * 23;
            let template = flat_template(12, 12, value);
            let file_name = format!("target-{index}.png");
            write_png(&tmp.path().join(&file_name), &template);
            let left = 137 + index as u32 * 211;
            let top = 193 + index as u32 * 97;
            paste(&mut frame_pixels, frame_width, left, top, &template);
            expected_boxes.push([left, top, left + template.width, top + template.height]);
            targets.push(serde_json::json!({
                "kind": "template",
                "id": format!("target-{index}"),
                "name": format!("target-{index}"),
                "path": file_name,
                "threshold": 0.99,
                "scales": [1.0],
            }));
        }

        let config = WatchConfig::from_json_str(
            &serde_json::json!({
                "template_workers": 4,
                "targets": targets,
            })
            .to_string(),
        )
        .unwrap();
        let detector = PreparedDetector::from_config(&config, tmp.path()).unwrap();
        let frame = RgbFrame::new(frame_width, frame_height, frame_pixels).unwrap();
        let started = std::time::Instant::now();

        let matches = detector.run(&frame);
        let elapsed = started.elapsed();

        println!(
            "templateBenchmarkMs={} frame={}x{} templates={} workers={} matches={}",
            elapsed.as_millis(),
            frame_width,
            frame_height,
            template_count,
            detector.template_worker_limit(),
            matches.len()
        );
        assert_eq!(matches.len(), template_count);
        for (index, item) in matches.iter().enumerate() {
            assert_eq!(item.target_id, format!("target-{index}"));
            assert_eq!(item.box_xyxy, expected_boxes[index]);
            assert!(item.score >= 0.99);
        }

        if let Ok(max_ms) = std::env::var("SCREENWATCH_TEMPLATE_BENCH_MAX_MS") {
            let max_ms = max_ms
                .parse::<u128>()
                .expect("SCREENWATCH_TEMPLATE_BENCH_MAX_MS must be an integer");
            assert!(
                elapsed.as_millis() <= max_ms,
                "template benchmark took {}ms, above {}ms",
                elapsed.as_millis(),
                max_ms
            );
        }
    }

    #[test]
    #[ignore = "benchmark gate; run through scripts\\template-benchmark.ps1"]
    fn benchmark_large_frame_textured_template_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let frame_width = 2560;
        let frame_height = 1440;
        let template_count = 8usize;
        let mut frame_pixels = vec![7u8; frame_width as usize * frame_height as usize * 3];
        let mut targets = Vec::new();
        let mut expected_boxes = Vec::new();

        for index in 0..template_count {
            let template = seeded_textured_template(12, 12, index as u32 + 1);
            let file_name = format!("textured-target-{index}.png");
            write_png(&tmp.path().join(&file_name), &template);
            let left = 149 + index as u32 * 223;
            let top = 211 + index as u32 * 101;
            paste(&mut frame_pixels, frame_width, left, top, &template);
            expected_boxes.push([left, top, left + template.width, top + template.height]);
            targets.push(serde_json::json!({
                "kind": "template",
                "id": format!("textured-target-{index}"),
                "name": format!("textured-target-{index}"),
                "path": file_name,
                "threshold": 0.99,
                "scales": [1.0],
            }));
        }

        let config = WatchConfig::from_json_str(
            &serde_json::json!({
                "template_workers": 4,
                "targets": targets,
            })
            .to_string(),
        )
        .unwrap();
        let detector = PreparedDetector::from_config(&config, tmp.path()).unwrap();
        let frame = RgbFrame::new(frame_width, frame_height, frame_pixels).unwrap();
        let started = std::time::Instant::now();

        let matches = detector.run(&frame);
        let elapsed = started.elapsed();

        println!(
            "texturedTemplateBenchmarkMs={} frame={}x{} templates={} workers={} matches={}",
            elapsed.as_millis(),
            frame_width,
            frame_height,
            template_count,
            detector.template_worker_limit(),
            matches.len()
        );
        assert_eq!(matches.len(), template_count);
        for (index, item) in matches.iter().enumerate() {
            assert_eq!(item.target_id, format!("textured-target-{index}"));
            assert_eq!(item.box_xyxy, expected_boxes[index]);
            assert!(item.score >= 0.99);
        }

        if let Ok(max_ms) = std::env::var("SCREENWATCH_TEMPLATE_BENCH_MAX_MS") {
            let max_ms = max_ms
                .parse::<u128>()
                .expect("SCREENWATCH_TEMPLATE_BENCH_MAX_MS must be an integer");
            assert!(
                elapsed.as_millis() <= max_ms,
                "textured template benchmark took {}ms, above {}ms",
                elapsed.as_millis(),
                max_ms
            );
        }
    }

    #[test]
    fn prepared_detector_merges_external_ocr_rows_in_config_order() {
        let config = WatchConfig::from_json_str(
            r#"{
              "targets": [
                {"kind":"ocr_text","id":"ocr-id","name":"ocr","text":"READY","min_score":0.4},
                {"kind":"pixel","id":"pixel-id","name":"pixel","x":0,"y":0,"rgb":[9,8,7],"tolerance":0}
              ]
            }"#,
        )
        .unwrap();
        let detector = PreparedDetector::from_config(&config, std::env::temp_dir()).unwrap();
        let frame = RgbFrame::new(1, 1, vec![9, 8, 7]).unwrap();
        assert_eq!(
            detector
                .run(&frame)
                .iter()
                .map(|item| item.target_id.as_str())
                .collect::<Vec<_>>(),
            vec!["pixel-id"]
        );

        let matches = detector.run_with_ocr_rows(&frame, &[ocr_row("READY", 0.9, None)]);

        assert_eq!(
            matches
                .iter()
                .map(|item| item.target_id.as_str())
                .collect::<Vec<_>>(),
            vec!["ocr-id", "pixel-id"]
        );
    }

    #[test]
    fn prepared_detector_supports_scaled_template_config_from_file() {
        let tmp = tempfile::tempdir().unwrap();
        let template = RgbFrame::new(
            4,
            4,
            vec![
                10, 10, 10, 30, 30, 30, 50, 50, 50, 70, 70, 70, //
                20, 20, 20, 40, 40, 40, 60, 60, 60, 80, 80, 80, //
                90, 90, 90, 110, 110, 110, 130, 130, 130, 150, 150, 150, //
                100, 100, 100, 120, 120, 120, 140, 140, 140, 160, 160, 160,
            ],
        )
        .unwrap();
        write_png(&tmp.path().join("target.png"), &template);
        let config = WatchConfig::from_json_str(
            r#"{
              "targets": [
                {"kind":"template","name":"template","path":"target.png","threshold":0.99,"scales":"1.0-1.5:0.5"}
              ]
            }"#,
        )
        .unwrap();
        let detector = PreparedDetector::from_config(&config, tmp.path()).unwrap();
        let scaled = super::GrayFrame::from_rgb(&template)
            .resize_by(1.5)
            .unwrap();
        let scaled_rgb = gray_to_rgb(&scaled);
        let mut pixels = vec![0; 12 * 12 * 3];
        paste(&mut pixels, 12, 5, 3, &scaled_rgb);
        let matches = detector.run(&RgbFrame::new(12, 12, pixels).unwrap());
        assert_eq!(matches[0].scale, Some(1.5));
        assert_eq!(matches[0].box_xyxy, [5, 3, 11, 9]);
    }

    #[test]
    fn prepared_detector_reports_missing_template_path() {
        let tmp = tempfile::tempdir().unwrap();
        let config = WatchConfig::from_json_str(
            r#"{
              "targets": [
                {"kind":"template","name":"template","path":"missing.png","threshold":0.99,"scales":[1.0]}
              ]
            }"#,
        )
        .unwrap();
        let err = PreparedDetector::from_config(&config, tmp.path()).unwrap_err();
        assert!(matches!(err, DetectError::TemplateIo { .. }));
    }

    #[test]
    fn png_loader_accepts_rgba_and_grayscale_templates() {
        let tmp = tempfile::tempdir().unwrap();
        write_png_raw(
            &tmp.path().join("rgba.png"),
            1,
            1,
            png::ColorType::Rgba,
            &[10, 20, 30, 40],
        );
        write_png_raw(
            &tmp.path().join("gray.png"),
            1,
            1,
            png::ColorType::Grayscale,
            &[70],
        );
        assert_eq!(
            RgbFrame::from_png_path(tmp.path().join("rgba.png"))
                .unwrap()
                .pixels,
            vec![10, 20, 30]
        );
        assert_eq!(
            RgbFrame::from_png_path(tmp.path().join("gray.png"))
                .unwrap()
                .pixels,
            vec![70, 70, 70]
        );
    }

    #[test]
    fn image_bytes_loader_accepts_clipboard_png_bytes() {
        let expected = RgbFrame::new(
            2,
            1,
            vec![
                10, 20, 30, //
                70, 80, 90,
            ],
        )
        .unwrap();
        let png = image_bytes(&expected, image::ImageFormat::Png);

        let frame = RgbFrame::from_image_bytes("clipboard.png", &png).unwrap();

        assert_eq!(frame, expected);
    }

    fn paste(frame: &mut [u8], frame_width: u32, left: u32, top: u32, image: &RgbFrame) {
        for y in 0..image.height {
            for x in 0..image.width {
                let target = (((top + y) * frame_width + left + x) * 3) as usize;
                let source = ((y * image.width + x) * 3) as usize;
                frame[target..target + 3].copy_from_slice(&image.pixels[source..source + 3]);
            }
        }
    }

    fn gray_to_rgb(gray: &super::GrayFrame) -> RgbFrame {
        let mut pixels = Vec::with_capacity(gray.pixels.len() * 3);
        for value in &gray.pixels {
            let value = value.round().clamp(0.0, 255.0) as u8;
            pixels.extend([value, value, value]);
        }
        RgbFrame::new(gray.width, gray.height, pixels).unwrap()
    }

    fn textured_template(width: u32, height: u32) -> RgbFrame {
        seeded_textured_template(width, height, 0)
    }

    fn seeded_textured_template(width: u32, height: u32, seed: u32) -> RgbFrame {
        let mut pixels = Vec::new();
        for y in 0..height {
            for x in 0..width {
                pixels.extend([
                    30 + ((x * 37 + y * 11 + seed * 17) % 190) as u8,
                    20 + ((x * 13 + y * 41 + seed * 29) % 200) as u8,
                    40 + ((x * 23 + y * 29 + seed * 31) % 180) as u8,
                ]);
            }
        }
        RgbFrame::new(width, height, pixels).unwrap()
    }

    fn flat_template(width: u32, height: u32, value: u8) -> RgbFrame {
        RgbFrame::new(
            width,
            height,
            vec![value; width as usize * height as usize * 3],
        )
        .unwrap()
    }

    fn gray_frame(width: u32, height: u32, value: f32) -> super::GrayFrame {
        super::GrayFrame {
            width,
            height,
            pixels: vec![value; width as usize * height as usize],
            ..Default::default()
        }
    }

    fn write_png(path: &Path, image: &RgbFrame) {
        write_png_raw(
            path,
            image.width,
            image.height,
            png::ColorType::Rgb,
            &image.pixels,
        );
    }

    fn write_image(path: &Path, image: &RgbFrame, format: image::ImageFormat) {
        let image =
            image::RgbImage::from_raw(image.width, image.height, image.pixels.clone()).unwrap();
        image.save_with_format(path, format).unwrap();
    }

    fn image_bytes(image: &RgbFrame, format: image::ImageFormat) -> Vec<u8> {
        let image =
            image::RgbImage::from_raw(image.width, image.height, image.pixels.clone()).unwrap();
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut cursor, format)
            .unwrap();
        cursor.into_inner()
    }

    fn write_png_raw(
        path: &Path,
        width: u32,
        height: u32,
        color_type: png::ColorType,
        pixels: &[u8],
    ) {
        let file = File::create(path).unwrap();
        let mut encoder = png::Encoder::new(file, width, height);
        encoder.set_color(color_type);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(pixels).unwrap();
    }

    fn ocr_row(text: &str, score: f32, box_points: Option<Vec<[f32; 2]>>) -> OcrTextRow {
        OcrTextRow {
            text: text.to_string(),
            score,
            box_points,
        }
    }
}
