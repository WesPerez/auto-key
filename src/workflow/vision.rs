//! Both monitoring and workflow recognition use the Screen Watch detector.
//! Workflow clicks add separate-location rejection after the shared match.
use crate::image_match::{rgb_frame, run_detection, MATCH_BUSY};
use anyhow::{ensure, Result};
use image::RgbaImage;
use screen_watch_detector::detect::{PreparedDetector, RgbFrame};
use std::sync::Arc;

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
    rgb: RgbFrame,
}
impl Template {
    pub fn new(image: &RgbaImage) -> Result<Self> {
        ensure!(
            image.width() >= 3 && image.height() >= 3,
            "模板至少需要 3 × 3 像素"
        );
        ensure!(
            image.len() / 4 <= 512 * 512,
            "模板过大，请截取不超过 512 × 512 像素的目标"
        );
        let rgb = rgb_frame(image.clone());
        // A uniformly colored click target cannot identify a unique location.
        // Faint but textured images are valid, just as they are for monitoring.
        let first = &rgb.pixels[..3];
        ensure!(
            rgb.pixels.chunks_exact(3).any(|p| p != first),
            "模板缺少纹理，请框选包含文字或边缘的区域"
        );
        Ok(Self { rgb })
    }
    #[cfg(test)]
    pub fn find(
        &self,
        image: &RgbaImage,
        threshold: u16,
        check: impl FnMut() -> Result<()>,
    ) -> Result<Option<Hit>> {
        Matcher::prepare(std::slice::from_ref(self), threshold)?.find(image, check)
    }
}

pub struct Matcher {
    prepared: Arc<PreparedDetector>,
    count: usize,
}
impl Matcher {
    pub fn prepare(templates: &[Template], threshold: u16) -> Result<Self> {
        let prepared = crate::image_match::prepare(
            templates
                .iter()
                .enumerate()
                .map(|(i, t)| (i as u64, t.rgb.clone())),
            threshold,
        )?
        .ok_or_else(|| anyhow::anyhow!("请添加识图模板"))?;
        Ok(Self {
            prepared,
            count: templates.len(),
        })
    }
    pub fn len(&self) -> usize {
        self.count
    }
    pub fn find(
        &self,
        image: &RgbaImage,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<Option<Hit>> {
        check()?;
        let frame = image.clone();
        let prepared = self.prepared.clone();
        let hits = run_detection(
            MATCH_BUSY.clone(),
            move || crate::image_match::scan_visible(&prepared, &frame, true, &[]),
            &mut check,
        )??;
        let hits: Vec<_> = hits
            .into_iter()
            .map(|(h, ambiguous)| Hit {
                x: h.box_xyxy[0],
                y: h.box_xyxy[1],
                width: h.box_xyxy[2] - h.box_xyxy[0],
                height: h.box_xyxy[3] - h.box_xyxy[1],
                score: h.score as f64,
                ambiguous,
            })
            .collect();
        let Some(mut best) = hits
            .iter()
            .copied()
            .max_by(|a, b| a.score.total_cmp(&b.score))
        else {
            return Ok(None);
        };
        best.ambiguous |= hits.iter().any(|h| {
            h.ambiguous
                || ((h.x >= best.x + best.width
                    || best.x >= h.x + h.width
                    || h.y >= best.y + best.height
                    || best.y >= h.y + h.height)
                    && best.score - h.score < 0.03)
        });
        Ok(Some(best))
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
            .find(&RgbaImage::new(200, 200), 950, || anyhow::bail!("cancel"))
            .is_err());
    }
    #[test]
    #[ignore = "release benchmark; synthetic pixels only"]
    fn benchmark_shared_click_matcher() {
        let template = pattern();
        let matcher = Matcher::prepare(&[Template::new(&template).unwrap()], 950).unwrap();
        let mut frame = RgbaImage::from_fn(1920, 1080, |x, y| {
            let v = ((x * 177 + y * 127 + (x * y) % 251) % 256) as u8;
            image::Rgba([v, v, v, 255])
        });
        image::imageops::replace(&mut frame, &template, 1387, 727);
        let start = std::time::Instant::now();
        let hit = matcher.find(&frame, || Ok(())).unwrap().unwrap();
        assert_eq!((hit.x, hit.y), (1387, 727));
        assert!(!hit.ambiguous);
        println!(
            "shared_click_1920x1080_ms={:.3}",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
}
