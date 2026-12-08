//! Full-resolution fallback with correlation upper bounds.
//! Kept separate from the upstream coarse search for review and updates.
use super::*;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct BoundedSamples {
    positions: Vec<u32>,
    energy: f64,
    centered_sum: f64,
    blocks: Vec<BoundedBlock>,
    residual_energy: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct BoundedBlock {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    sum: f64,
}

impl BoundedSamples {
    fn new(template: &GrayFrame) -> Self {
        let mean = template.mean_and_energy().0 as f64;
        let mut positions: Vec<_> = (0..template.pixels.len() as u32).collect();
        let energy = template
            .pixels
            .iter()
            .map(|v| (*v as f64 - mean).powi(2))
            .sum();
        let centered_sum = template.pixels.iter().map(|v| *v as f64 - mean).sum();
        positions.sort_unstable_by(|a, b| {
            (template.pixels[*b as usize] as f64 - mean)
                .abs()
                .total_cmp(&(template.pixels[*a as usize] as f64 - mean).abs())
        });
        let mut blocks = Vec::new();
        let mut residual_energy = energy;
        // Project onto disjoint rectangles. Integral sums give a cheap upper
        // bound before touching individual template pixels (no heuristic cut).
        let grid = 4.min(template.width).min(template.height);
        for row in 0..grid {
            for col in 0..grid {
                let (x, y) = (col * template.width / grid, row * template.height / grid);
                let (right, bottom) = (
                    (col + 1) * template.width / grid,
                    (row + 1) * template.height / grid,
                );
                let mut sum = 0.0;
                for ty in y..bottom {
                    for tx in x..right {
                        sum += template.pixel(tx, ty) as f64 - mean;
                    }
                }
                residual_energy -= sum * sum / ((right - x) * (bottom - y)) as f64;
                blocks.push(BoundedBlock {
                    x,
                    y,
                    width: right - x,
                    height: bottom - y,
                    sum,
                });
            }
        }
        Self {
            positions,
            energy,
            centered_sum,
            blocks,
            residual_energy: residual_energy.max(0.0),
        }
    }
}

pub(super) fn find_template_above_threshold(
    frame_cache: &GrayFrameCache,
    template: &GrayFrame,
    threshold: f32,
) -> Option<TemplateMatch> {
    let frame = frame_cache.full();
    if template.width > frame.width || template.height > frame.height {
        return None;
    }
    let integral = frame_cache.integral_for_factor(1.0)?;
    let samples = template
        .bounded_samples
        .get_or_init(|| Box::new(BoundedSamples::new(template)));
    let stats = template.mean_and_energy();
    let offsets: Vec<_> = samples
        .positions
        .iter()
        .map(|&p| {
            (
                (p / template.width * frame.width + p % template.width) as usize,
                template.pixels[p as usize] as f64 - stats.0 as f64,
            )
        })
        .collect();
    let mut best: Option<TemplateMatch> = None;
    for y in 0..=frame.height - template.height {
        if cancelled() {
            return None;
        }
        'position: for x in 0..=frame.width - template.width {
            if x % 64 == 0 && cancelled() {
                return None;
            }
            let cutoff = best
                .as_ref()
                .map_or(threshold, |hit| hit.score)
                .max(threshold) as f64;
            let (mean, energy) =
                integral.window_mean_and_energy(x, y, template.width, template.height);
            if energy <= f32::EPSILON {
                // The production NCC uses a difference score for constant
                // windows. Its MSE follows directly from template statistics.
                let delta = mean as f64 - stats.0 as f64;
                let mse = (samples.energy - 2.0 * delta * samples.centered_sum)
                    / samples.positions.len() as f64
                    + delta * delta;
                if 1.0 - mse.sqrt() / 255.0 + 1e-4 < cutoff {
                    continue 'position;
                }
            }
            if energy > f32::EPSILON {
                let denominator = (samples.energy * energy as f64).sqrt();
                let (mut dot, mut remaining_t, mut remaining_f) =
                    (0.0, samples.energy, energy as f64);
                // Conservative slack accounts for f32 statistics and summation.
                let slack = denominator * 1e-4 + 1e-5;
                if samples.residual_energy < samples.energy * 0.6 {
                    let (mut projected_dot, mut residual_f) = (0.0, energy as f64);
                    for block in &samples.blocks {
                        let count = (block.width * block.height) as f64;
                        let sum = integral.region_sum(
                            &integral.sum,
                            x + block.x,
                            y + block.y,
                            block.width,
                            block.height,
                        ) - mean as f64 * count;
                        projected_dot += block.sum * sum / count;
                        residual_f -= sum * sum / count;
                    }
                    if projected_dot
                        + (samples.residual_energy * residual_f.max(0.0)).sqrt()
                        + slack
                        < cutoff * denominator
                    {
                        continue 'position;
                    }
                }
                let base = (y * frame.width + x) as usize;
                for (i, &(offset, t)) in offsets.iter().enumerate() {
                    let f = frame.pixels[base + offset] as f64 - mean as f64;
                    dot += t * f;
                    remaining_t -= t * t;
                    remaining_f -= f * f;
                    if i % 16 == 15
                        && dot + (remaining_t.max(0.0) * remaining_f.max(0.0)).sqrt() + slack
                            < cutoff * denominator
                    {
                        continue 'position;
                    }
                }
            }
            // Use the unchanged production score for final acceptance.
            let score = normalized_cross_correlation(frame, template, stats, x, y, Some(integral));
            if score >= threshold && best.as_ref().is_none_or(|hit| score > hit.score) {
                best = Some(TemplateMatch {
                    score,
                    box_xyxy: [x, y, x + template.width, y + template.height],
                    scale: 1.0,
                });
                if score >= PERFECT_SCORE_THRESHOLD {
                    return best;
                }
            }
        }
    }
    best
}
