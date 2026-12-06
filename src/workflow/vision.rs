//! Mean-centered correlation (Screen Watch), with Weaver's separate-peak rejection.
//! One thread, no score map: Cauchy-Schwarz bounds discard impossible candidates.
use anyhow::{bail, ensure, Result};
use image::{GrayImage, RgbaImage};

#[derive(Clone, Copy, Debug)]
pub struct Hit {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub score: f64,
    pub ambiguous: bool,
}

impl Hit {
    pub fn center(self) -> (i32, i32) {
        (
            (self.x + self.width / 2) as i32,
            (self.y + self.height / 2) as i32,
        )
    }
}

pub struct Template {
    width: u32,
    height: u32,
    // Largest deviations first make the bound useful for small glyphs on white.
    samples: Vec<(u32, u32, f64)>,
    energy: f64,
}

impl Template {
    pub fn new(image: &RgbaImage) -> Result<Self> {
        let gray = image::imageops::grayscale(image);
        ensure!(
            gray.width() >= 3 && gray.height() >= 3,
            "模板至少需要 3 × 3 像素"
        );
        ensure!(
            gray.len() <= 512 * 512,
            "模板过大，请截取不超过 512 × 512 像素的目标"
        );
        let mean = gray.as_raw().iter().map(|&v| f64::from(v)).sum::<f64>() / gray.len() as f64;
        let mut samples: Vec<_> = gray
            .enumerate_pixels()
            .map(|(x, y, p)| (x, y, f64::from(p[0]) - mean))
            .collect();
        let energy = samples.iter().map(|s| s.2 * s.2).sum::<f64>();
        ensure!(
            energy / gray.len() as f64 >= 4.0,
            "模板缺少纹理，请框选包含文字或边缘的区域"
        );
        samples.sort_unstable_by(|a, b| b.2.abs().total_cmp(&a.2.abs()));
        Ok(Self {
            width: gray.width(),
            height: gray.height(),
            samples,
            energy,
        })
    }

    pub fn find(
        &self,
        image: &RgbaImage,
        threshold: u16,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<Option<Hit>> {
        ensure!(
            (500..=1000).contains(&threshold),
            "匹配阈值必须在 50% 到 100% 之间"
        );
        let gray = image::imageops::grayscale(image);
        if self.width > gray.width() || self.height > gray.height() {
            return Ok(None);
        }
        let mut columns = Columns::new(&gray, self.height, &mut check)?;
        let cutoff = (f64::from(threshold) / 1000.0 - 0.03).max(0.0);
        let mut hits = Vec::new();
        for y in 0..=gray.height() - self.height {
            check()?;
            if y > 0 {
                columns.advance(&gray, y, self.height);
            }
            let mut sum: f64 = columns.sum[..self.width as usize].iter().sum();
            let mut sq: f64 = columns.square[..self.width as usize].iter().sum();
            for x in 0..=gray.width() - self.width {
                if x > 0 {
                    sum +=
                        columns.sum[(x + self.width - 1) as usize] - columns.sum[(x - 1) as usize];
                    sq += columns.square[(x + self.width - 1) as usize]
                        - columns.square[(x - 1) as usize];
                }
                if x % 128 == 0 {
                    check()?;
                }
                let count = self.samples.len() as f64;
                let mean = sum / count;
                let energy = (sq - sum * mean).max(0.0);
                if energy < count * 4.0 {
                    continue;
                }
                let denominator = (energy * self.energy).sqrt();
                let mut dot = 0.0;
                let mut left_t = self.energy;
                let mut left_f = energy;
                let mut rejected = false;
                for (i, &(tx, ty, t)) in self.samples.iter().enumerate() {
                    let f = f64::from(gray.as_raw()[((y + ty) * gray.width() + x + tx) as usize])
                        - mean;
                    dot += t * f;
                    left_t -= t * t;
                    left_f -= f * f;
                    if i % 16 == 15
                        && dot + (left_t.max(0.0) * left_f.max(0.0)).sqrt() + 1e-6
                            < cutoff * denominator
                    {
                        rejected = true;
                        break;
                    }
                }
                if !rejected {
                    let score = (dot / denominator).clamp(-1.0, 1.0);
                    if score + 1e-9 >= cutoff {
                        if hits.len() == 4096 {
                            bail!("相似目标过多，请缩小搜索区域或重新截取模板");
                        }
                        hits.push(Hit {
                            x,
                            y,
                            width: self.width,
                            height: self.height,
                            score,
                            ambiguous: false,
                        });
                    }
                }
            }
        }
        let Some(mut best) = hits
            .iter()
            .copied()
            .max_by(|a, b| a.score.total_cmp(&b.score))
        else {
            return Ok(None);
        };
        if best.score + 1e-9 < f64::from(threshold) / 1000.0 {
            return Ok(None);
        }
        // Full box suppression, as in Weaver: neighboring shoulders are one target.
        best.ambiguous = hits.iter().any(|h| {
            (h.x.abs_diff(best.x) >= self.width || h.y.abs_diff(best.y) >= self.height)
                && best.score - h.score < 0.03
        });
        Ok(Some(best))
    }
}

// Rolling column sums use O(width) memory instead of two full-frame integral maps.
struct Columns {
    sum: Vec<f64>,
    square: Vec<f64>,
}
impl Columns {
    fn new(image: &GrayImage, height: u32, check: &mut impl FnMut() -> Result<()>) -> Result<Self> {
        let len = image.width() as usize;
        let mut this = Self {
            sum: vec![0.0; len],
            square: vec![0.0; len],
        };
        for y in 0..height as usize {
            check()?;
            for x in 0..image.width() as usize {
                let p = f64::from(image.as_raw()[y * image.width() as usize + x]);
                this.sum[x] += p;
                this.square[x] += p * p;
            }
        }
        Ok(this)
    }
    fn advance(&mut self, image: &GrayImage, y: u32, height: u32) {
        let width = image.width() as usize;
        for x in 0..width {
            let old = f64::from(image.as_raw()[(y - 1) as usize * width + x]);
            let new = f64::from(image.as_raw()[(y + height - 1) as usize * width + x]);
            self.sum[x] += new - old;
            self.square[x] += new * new - old * old;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pattern() -> RgbaImage {
        RgbaImage::from_fn(13, 19, |x, y| {
            let v = ((x * 37 + y * 13 + x * y * 7) % 241) as u8;
            image::Rgba([v, v, v, 255])
        })
    }
    #[test]
    fn shifted_brightness_and_unaligned_position() {
        let template = pattern();
        let mut frame = RgbaImage::from_pixel(160, 90, image::Rgba([255, 255, 255, 255]));
        let light = RgbaImage::from_fn(13, 19, |x, y| {
            let v = template.get_pixel(x, y)[0] / 2 + 60;
            image::Rgba([v, v, v, 255])
        });
        image::imageops::replace(&mut frame, &light, 73, 31);
        let hit = Template::new(&template)
            .unwrap()
            .find(&frame, 980, || Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!((hit.x, hit.y, hit.center()), (73, 31, (79, 40)));
        assert!(!hit.ambiguous);
    }
    #[test]
    fn duplicate_targets_are_ambiguous_and_blank_is_not_a_match() {
        let template = pattern();
        let matcher = Template::new(&template).unwrap();
        let mut frame = RgbaImage::from_pixel(140, 70, image::Rgba([255, 255, 255, 255]));
        assert!(matcher.find(&frame, 950, || Ok(())).unwrap().is_none());
        image::imageops::replace(&mut frame, &template, 9, 12);
        image::imageops::replace(&mut frame, &template, 90, 21);
        assert!(
            matcher
                .find(&frame, 950, || Ok(()))
                .unwrap()
                .unwrap()
                .ambiguous
        );
        assert!(Template::new(&RgbaImage::from_pixel(20, 20, image::Rgba([255; 4]))).is_err());
    }
    #[test]
    fn matching_is_interruptible() {
        assert!(Template::new(&pattern())
            .unwrap()
            .find(&RgbaImage::new(200, 200), 950, || bail!("cancel"))
            .is_err());
    }
}
