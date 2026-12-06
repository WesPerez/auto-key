//! Read-only clipboard import, based on Window Weaver's DIB/DIBV5 path.
use anyhow::{ensure, Context, Result};
use image::{ImageDecoder, RgbaImage};
use windows::Win32::{
    Foundation::HGLOBAL,
    System::{DataExchange::*, Memory::*},
};
#[cfg_attr(test, allow(dead_code))]
struct Clipboard;
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

#[cfg_attr(test, allow(dead_code))]
pub fn read() -> Result<RgbaImage> {
    for attempt in 0..12 {
        match unsafe { OpenClipboard(None) } {
            Ok(()) => break,
            Err(e) if attempt == 11 => return Err(e).context("剪贴板正在使用，请稍后粘贴"),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(25)),
        }
    }
    let guard = Clipboard;
    let mut bytes = None;
    for format in [17, 8] {
        if unsafe { IsClipboardFormatAvailable(format) }.is_err() {
            continue;
        }
        let handle = unsafe { GetClipboardData(format) }?;
        let global = HGLOBAL(handle.0);
        let size = unsafe { GlobalSize(global) };
        ensure!(
            size > 0 && size <= 8 * 1024 * 1024,
            "剪贴板图片为空或超过 8 MiB"
        );
        let pointer = unsafe { GlobalLock(global) };
        ensure!(!pointer.is_null(), "无法读取剪贴板图片");
        bytes = Some(unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), size) }.to_vec());
        unsafe {
            let _ = GlobalUnlock(global);
        }
        break;
    }
    drop(guard);
    decode_dib(&bytes.context("剪贴板没有图片，请先用截图工具复制图片")?)
}
fn decode_dib(bytes: &[u8]) -> Result<RgbaImage> {
    ensure!(bytes.len() >= 40, "剪贴板 DIB 头不完整");
    let u32_at = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    let header = u32_at(0) as usize;
    ensure!(
        matches!(header, 40 | 52 | 56 | 108 | 124) && bytes.len() >= header,
        "不支持或不完整的剪贴板 DIB 头"
    );
    let bits = u16::from_le_bytes(bytes[14..16].try_into().unwrap());
    let compression = u32_at(16);
    let colors = u32_at(32) as usize;
    let colors = if colors == 0 && bits <= 8 {
        1usize << bits
    } else {
        colors
    };
    let masks = if header == 40 && compression == 3 {
        12
    } else {
        0
    };
    let offset = header
        .checked_add(masks)
        .and_then(|n| colors.checked_mul(4).and_then(|c| n.checked_add(c)))
        .context("DIB 调色板尺寸无效")?;
    ensure!(offset < bytes.len(), "DIB 像素数据缺失");
    // image 0.25.10's headerless V4/V5 bitfield decoder skips 12 extra bytes.
    // An explicit BMP pixel offset also correctly handles embedded V4/V5 masks.
    let mut bmp = Vec::with_capacity(bytes.len() + 14);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&((bytes.len() + 14) as u32).to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&((offset + 14) as u32).to_le_bytes());
    bmp.extend_from_slice(bytes);
    let mut decoder = image::codecs::bmp::BmpDecoder::new(std::io::Cursor::new(bmp))?;
    let (w, h) = decoder.dimensions();
    ensure!(
        (3..=512).contains(&w) && (3..=512).contains(&h),
        "模板每边需要 3 到 512 像素，请截取较小区域"
    );
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(4 * 1024 * 1024);
    decoder.set_limits(limits)?;
    Ok(image::DynamicImage::from_decoder(decoder)?.to_rgba8())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dib_decode_uses_original_pixels_without_system_clipboard() {
        let image = RgbaImage::from_fn(11, 7, |x, y| {
            image::Rgba([(x * 17) as u8, (y * 31) as u8, 4, 255])
        });
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, image::ImageFormat::Bmp).unwrap();
        let bmp = bytes.into_inner();
        assert_eq!(decode_dib(&bmp[14..]).unwrap(), image);
        // DIBV5 extends the V4 header by 16 bytes, with masks still embedded.
        let mut v5 = bmp[14..].to_vec();
        v5.splice(108..108, [0; 16]);
        v5[..4].copy_from_slice(&124u32.to_le_bytes());
        assert_eq!(decode_dib(&v5).unwrap(), image);
        let rgb = image::DynamicImage::ImageRgba8(image.clone()).to_rgb8();
        let mut bytes = std::io::Cursor::new(Vec::new());
        rgb.write_to(&mut bytes, image::ImageFormat::Bmp).unwrap();
        assert_eq!(decode_dib(&bytes.into_inner()[14..]).unwrap(), image);
        assert!(decode_dib(&[0; 12]).is_err());
    }
}
