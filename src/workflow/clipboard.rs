//! Read-only clipboard import, based on Window Weaver's DIB/DIBV5 path.
use anyhow::{ensure, Context, Result};
use image::{ImageDecoder, RgbaImage};
use windows::Win32::{
    Foundation::HGLOBAL,
    System::{DataExchange::*, Memory::*},
};
#[cfg_attr(test, allow(dead_code))]
struct Clipboard;
fn open() -> Result<Clipboard> {
    for attempt in 0..12 {
        match unsafe { OpenClipboard(None) } {
            Ok(()) => return Ok(Clipboard),
            Err(e) if attempt == 11 => return Err(e).context("剪贴板正在使用，请稍后粘贴"),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(25)),
        }
    }
    unreachable!()
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

#[cfg_attr(test, allow(dead_code))]
pub fn read_many() -> Result<Vec<super::Picture>> {
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    let guard = open()?;
    // Explorer copies image files as CF_HDROP. Release the clipboard before I/O.
    if unsafe { IsClipboardFormatAvailable(15) }.is_ok() {
        let handle = unsafe { GetClipboardData(15) }?;
        let file_drop = HDROP(handle.0);
        let count = unsafe { DragQueryFileW(file_drop, u32::MAX, None) };
        ensure!(count <= 4096, "剪贴板文件数量过多");
        let mut paths = Vec::new();
        for i in 0..count {
            let len = unsafe { DragQueryFileW(file_drop, i, None) };
            let mut name = vec![0; len as usize + 1];
            unsafe {
                DragQueryFileW(file_drop, i, Some(&mut name));
            }
            let path = std::path::PathBuf::from(String::from_utf16_lossy(&name[..len as usize]));
            if is_image_path(&path) {
                paths.push(path);
            }
        }
        ensure!(
            paths.len() <= crate::monitor::MAX_TARGETS,
            "一次最多粘贴 32 张图片"
        );
        if !paths.is_empty() {
            drop(guard);
            return paths.iter().map(|path| read_file(path)).collect();
        }
    }
    drop(guard);
    Ok(vec![super::Picture::for_monitor(
        "粘贴图片".into(),
        &read_with_limit(4096)?,
    )?])
}

fn is_image_path(path: &std::path::Path) -> bool {
    path.extension().is_some_and(|ext| {
        matches!(
            ext.to_string_lossy().to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "bmp" | "webp"
        )
    })
}

pub fn read_file(path: &std::path::Path) -> Result<super::Picture> {
    ensure!(
        std::fs::metadata(path)?.len() <= 8 * 1024 * 1024,
        "图片文件超过 8 MiB"
    );
    let mut reader = image::ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let frame = reader.decode()?.to_rgba8();
    super::Picture::for_monitor(
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        &frame,
    )
}

#[cfg_attr(test, allow(dead_code))]
pub fn read() -> Result<RgbaImage> {
    read_with_limit(512)
}
fn read_with_limit(side: u32) -> Result<RgbaImage> {
    let guard = open()?;
    // Screenshot/browser producers may offer both a lossless PNG and a DIB.
    // Prefer the original PNG; retain DIB fallbacks for native screenshot tools.
    let png = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
    let mut candidates = Vec::new();
    for format in [png, 17, 8] {
        if format == 0 {
            continue;
        }
        if unsafe { IsClipboardFormatAvailable(format) }.is_err() {
            continue;
        }
        let Ok(handle) = (unsafe { GetClipboardData(format) }) else {
            continue;
        };
        let global = HGLOBAL(handle.0);
        let size = unsafe { GlobalSize(global) };
        if size == 0 || size > 8 * 1024 * 1024 {
            continue;
        }
        let pointer = unsafe { GlobalLock(global) };
        if pointer.is_null() {
            continue;
        }
        candidates.push((
            format,
            unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), size) }.to_vec(),
        ));
        unsafe {
            let _ = GlobalUnlock(global);
        }
        crate::logging::log_event(
            "image_paste",
            &format!("clipboard_format={format} bytes={size}"),
        );
    }
    drop(guard);
    let frame = decode_candidates(candidates, png, side)?;
    crate::logging::log_event(
        "image_paste",
        &format!("decoded={}x{}", frame.width(), frame.height()),
    );
    Ok(frame)
}
fn decode_candidates(candidates: Vec<(u32, Vec<u8>)>, png: u32, side: u32) -> Result<RgbaImage> {
    let mut error = anyhow::anyhow!("剪贴板没有可用图片，请先用截图工具复制图片（最多 8 MiB）");
    for (format, bytes) in candidates {
        let result = if format == png {
            let mut reader = image::ImageReader::with_format(
                std::io::Cursor::new(bytes),
                image::ImageFormat::Png,
            );
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(side);
            limits.max_image_height = Some(side);
            limits.max_alloc = Some(16 * 1024 * 1024);
            reader.limits(limits);
            reader
                .decode()
                .map(|im| im.to_rgba8())
                .map_err(anyhow::Error::from)
        } else {
            decode_dib_with_limit(&bytes, side)
        };
        match result {
            Ok(frame) => return Ok(frame),
            Err(e) => {
                crate::logging::log_error(
                    "image_paste_decode",
                    &format!("format={format} error={e:#}"),
                );
                error = e;
            }
        }
    }
    Err(error)
}

pub fn native_paste(msg: &windows::Win32::UI::WindowsAndMessaging::MSG) -> bool {
    native_paste_with(
        msg,
        |vk| unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(vk) } < 0,
        |hwnd| unsafe { windows::Win32::UI::Input::Ime::ImmGetVirtualKey(hwnd) },
    )
}

fn native_paste_with(
    msg: &windows::Win32::UI::WindowsAndMessaging::MSG,
    key_down: impl Fn(i32) -> bool,
    ime_key: impl FnOnce(windows::Win32::Foundation::HWND) -> u32,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN;
    if msg.message != WM_KEYDOWN || msg.lParam.0 & (1 << 30) != 0 {
        return false;
    }
    let key = if msg.wParam.0 == 0xE5 {
        ime_key(msg.hwnd)
    } else {
        msg.wParam.0 as u32
    };
    key == 0x56 && key_down(0x11) && !key_down(0x12) && !key_down(0x10)
}
#[cfg(test)]
fn decode_dib(bytes: &[u8]) -> Result<RgbaImage> {
    decode_dib_with_limit(bytes, 512)
}
fn decode_dib_with_limit(bytes: &[u8], side: u32) -> Result<RgbaImage> {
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
        (1..=side).contains(&w) && (1..=side).contains(&h) && w as u64 * h as u64 <= 2_000_000,
        "图片每边最多 {side} 像素，总像素最多 200 万，请截取较小区域"
    );
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(16 * 1024 * 1024);
    decoder.set_limits(limits)?;
    Ok(image::DynamicImage::from_decoder(decoder)?.to_rgba8())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pasted_icon_keeps_every_pixel_for_png_dib_v4_v5_and_padded_rows() {
        let png = include_bytes!("../../tests/fixtures/paste-icon.png");
        let expected = image::load_from_memory_with_format(png, image::ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(expected.dimensions(), (19, 21));
        let mut encoded = std::io::Cursor::new(Vec::new());
        expected
            .write_to(&mut encoded, image::ImageFormat::Bmp)
            .unwrap();
        let v4 = encoded.into_inner()[14..].to_vec();
        let mut v5 = v4.clone();
        v5.splice(108..108, [0; 16]);
        v5[..4].copy_from_slice(&124u32.to_le_bytes());
        // This reproduces the upstream headerless decoder's 12-byte shift:
        // three pixels wrap into the neighboring row. Explicit BMP offsets fix it.
        let mut padded = v5.clone();
        padded.extend_from_slice(&[0; 12]);
        let broken =
            image::codecs::bmp::BmpDecoder::new_without_file_header(std::io::Cursor::new(padded))
                .unwrap();
        assert_ne!(
            image::DynamicImage::from_decoder(broken)
                .unwrap()
                .to_rgba8(),
            expected
        );
        for dib in [&v4, &v5] {
            assert_eq!(decode_dib(dib).unwrap(), expected);
        }
        assert_eq!(
            decode_candidates(vec![(900, png.to_vec()), (17, v5.clone())], 900, 512).unwrap(),
            expected
        );
        assert_eq!(
            decode_candidates(vec![(900, vec![0; 20]), (17, v5)], 900, 512).unwrap(),
            expected
        );
        // Odd 24bpp widths carry row padding. Neither padding nor orientation
        // may move pixels between rows.
        let rgb = image::DynamicImage::ImageRgba8(expected.clone()).to_rgb8();
        let mut encoded = std::io::Cursor::new(Vec::new());
        rgb.write_to(&mut encoded, image::ImageFormat::Bmp).unwrap();
        assert_eq!(decode_dib(&encoded.into_inner()[14..]).unwrap(), expected);
        let picture = super::super::Picture::for_monitor("icon".into(), &expected).unwrap();
        assert_eq!(picture.decode_monitor().unwrap(), expected);
    }
    #[test]
    fn native_image_paste_accepts_ime_ctrl_v_but_not_repeat_or_text_typing() {
        use windows::Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::WindowsAndMessaging::{MSG, WM_KEYDOWN, WM_KEYUP},
        };
        let mut msg = MSG {
            message: WM_KEYDOWN,
            wParam: WPARAM(0x56),
            ..Default::default()
        };
        assert!(native_paste_with(
            &msg,
            |vk| vk == 0x11,
            |_| panic!("not an IME key")
        ));
        assert!(!native_paste_with(&msg, |_| false, |_| 0));
        assert!(!native_paste_with(
            &msg,
            |vk| vk == 0x11 || vk == 0x12,
            |_| 0
        ));
        msg.wParam = WPARAM(0xE5);
        assert!(native_paste_with(&msg, |vk| vk == 0x11, |_| 0x56));
        assert!(!native_paste_with(&msg, |vk| vk == 0x11, |_| 0x41));
        msg.lParam = LPARAM(1 << 30);
        assert!(!native_paste_with(&msg, |vk| vk == 0x11, |_| 0x56));
        msg.lParam = LPARAM(0);
        msg.message = WM_KEYUP;
        assert!(!native_paste_with(&msg, |vk| vk == 0x11, |_| 0x56));
    }
    #[test]
    fn faint_dib_and_file_import_keep_pixels_and_filter_non_images() {
        let image = RgbaImage::from_fn(31, 23, |x, y| {
            let v = 240 + ((x * 17 + y * 13 + x * y) % 3) as u8;
            image::Rgba([v, v, v, 255])
        });
        let mut bmp = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bmp, image::ImageFormat::Bmp).unwrap();
        let decoded = decode_dib(&bmp.into_inner()[14..]).unwrap();
        let picture = super::super::Picture::for_monitor("faint".into(), &decoded).unwrap();
        assert_eq!(picture.decode().unwrap(), image);
        assert!(super::super::Picture::from_image("click".into(), &decoded).is_ok());
        let path = std::env::temp_dir().join(format!(
            "autokey-paste-{}-{}.png",
            std::process::id(),
            fastrand::u64(..)
        ));
        image.save(&path).unwrap();
        let imported = read_file(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(imported.unwrap().decode().unwrap(), image);
        assert!(is_image_path(std::path::Path::new("IMAGE.PNG")));
        assert!(!is_image_path(std::path::Path::new("notes.txt")));
    }
    /// Explicit opt-in diagnostic: reads the clipboard without changing it or
    /// saving/logging image contents. Does not run in the ordinary test suite.
    #[test]
    #[ignore = "requires an image on the Windows clipboard; read-only"]
    fn current_clipboard_import_read_only() {
        let pictures = read_many().expect("import current clipboard image");
        assert!(!pictures.is_empty());
        for picture in pictures {
            let frame = picture.decode().unwrap();
            eprintln!(
                "clipboard image {}x{}; png_bytes={}",
                frame.width(),
                frame.height(),
                picture.png.len()
            );
        }
    }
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
