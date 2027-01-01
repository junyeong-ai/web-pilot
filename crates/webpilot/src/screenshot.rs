//! Screenshot processing: decode base64, resize, save to file.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ScreenshotError {
    #[error("decode failed: {0}")]
    Decode(String),
    #[error("resize failed: {0}")]
    Resize(String),
    #[error("save failed: {0}")]
    Save(String),
}

pub struct ScreenshotResult {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    /// Image pixels per CSS pixel of the page: what a position in the image is
    /// divided by to become a point of the page.
    pub scale: f64,
    pub bytes: usize,
    pub estimated_tokens: u32,
}

/// The detail a screen with more than one pixel to a CSS pixel has to keep for an image
/// to be worth a scale of its own.
const WORTHWHILE_DETAIL: f64 = 1.5;

/// The scale to save an image at whose long edge is `long_edge` pixels, `device_scale` of
/// them to a CSS pixel: as sharp as `max_long_edge` allows, but one to one when what is
/// left of the extra detail is little, so that a position in the image is the point of
/// the page.
fn saved_scale(long_edge: u32, device_scale: f64, max_long_edge: u32) -> f64 {
    let fitting = device_scale * (f64::from(max_long_edge) / f64::from(long_edge)).min(1.0);
    if (1.0..WORTHWHILE_DETAIL).contains(&fitting) {
        1.0
    } else {
        fitting
    }
}

/// Process a base64-encoded screenshot with `device_scale` pixels to a CSS pixel: decode,
/// resize, save to file.
pub fn process_and_save(
    b64_data: &str,
    device_scale: f64,
    dest: &Path,
) -> Result<ScreenshotResult, ScreenshotError> {
    // Decode base64
    let raw = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64_data)
        .map_err(|e| ScreenshotError::Decode(e.to_string()))?;

    // Decode image
    let img = image::ImageReader::new(Cursor::new(&raw))
        .with_guessed_format()
        .map_err(|e| ScreenshotError::Decode(e.to_string()))?
        .decode()
        .map_err(|e| ScreenshotError::Decode(e.to_string()))?;

    let (orig_w, orig_h) = (img.width(), img.height());

    let max_long_edge = crate::settings::get().capture.screenshot_max_long_edge;
    let scale = saved_scale(orig_w.max(orig_h), device_scale, max_long_edge);
    // At least 1px: an extreme aspect ratio can round the short edge to 0, which would
    // make the resize step fail.
    let side = |px: u32| ((f64::from(px) * scale / device_scale).round() as u32).max(1);
    let (new_w, new_h) = (side(orig_w), side(orig_h));

    // Always emit PNG bytes for the `.png` artifact — browser-mode captures
    // arrive as JPEG, so writing the raw bytes would mislabel the file.
    let final_bytes = if new_w != orig_w || new_h != orig_h {
        resize_png(&img, new_w, new_h)?
    } else {
        encode_png(&img)?
    };

    // Save to the caller-provided destination. The caller owns artifact naming
    // (one authority, `dirs::artifact_path`); this function only processes and
    // writes the bytes.
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ScreenshotError::Save(e.to_string()))?;
    }
    std::fs::write(dest, &final_bytes).map_err(|e| ScreenshotError::Save(e.to_string()))?;

    let estimated_tokens = (new_w * new_h) / 750;

    Ok(ScreenshotResult {
        path: dest.to_path_buf(),
        width: new_w,
        height: new_h,
        scale,
        bytes: final_bytes.len(),
        estimated_tokens,
    })
}

/// Encode a decoded image as PNG without resizing, so a `.png` artifact is
/// always a valid PNG even when the source bytes were JPEG.
fn encode_png(img: &image::DynamicImage) -> Result<Vec<u8>, ScreenshotError> {
    use image::codecs::png::PngEncoder;
    let mut buf = Vec::new();
    img.write_with_encoder(PngEncoder::new(&mut buf))
        .map_err(|e| ScreenshotError::Save(e.to_string()))?;
    Ok(buf)
}

fn resize_png(img: &image::DynamicImage, w: u32, h: u32) -> Result<Vec<u8>, ScreenshotError> {
    use fast_image_resize as fir;
    use image::codecs::png::PngEncoder;

    let src_rgba = img.to_rgba8();
    let (sw, sh) = src_rgba.dimensions();

    let src = fir::images::Image::from_vec_u8(sw, sh, src_rgba.into_raw(), fir::PixelType::U8x4)
        .map_err(|e| ScreenshotError::Resize(e.to_string()))?;

    let mut dst = fir::images::Image::new(w, h, fir::PixelType::U8x4);

    let mut resizer = fir::Resizer::new();
    resizer
        .resize(
            &src,
            &mut dst,
            &fir::ResizeOptions::new()
                .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3)),
        )
        .map_err(|e| ScreenshotError::Resize(e.to_string()))?;

    let rgba = image::RgbaImage::from_raw(w, h, dst.into_vec())
        .ok_or_else(|| ScreenshotError::Resize("buffer mismatch".into()))?;

    let mut buf = Vec::new();
    image::DynamicImage::ImageRgba8(rgba)
        .write_with_encoder(PngEncoder::new(&mut buf))
        .map_err(|e| ScreenshotError::Resize(e.to_string()))?;

    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn encode_b64(img: &image::DynamicImage, format: image::ImageFormat) -> String {
        let mut buf = Cursor::new(Vec::new());
        img.write_to(&mut buf, format).unwrap();
        base64::engine::general_purpose::STANDARD.encode(buf.into_inner())
    }

    /// Browser mode captures JPEG; the saved `.png` artifact must be real PNG.
    #[test]
    fn jpeg_capture_is_saved_as_png() {
        let dir = std::env::temp_dir().join(format!("wp_shot_jpeg_{}", std::process::id()));
        let dest = dir.join("shot.png");
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            120,
            80,
            image::Rgb([200, 100, 50]),
        ));
        let b64 = encode_b64(&img, image::ImageFormat::Jpeg);

        let info = process_and_save(&b64, 1.0, &dest).unwrap();

        let bytes = std::fs::read(&info.path).unwrap();
        assert_eq!(
            image::guess_format(&bytes).unwrap(),
            image::ImageFormat::Png,
            "JPEG capture must be re-encoded as PNG, not written with a .png label"
        );
        assert!(info.path.extension().is_some_and(|e| e == "png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An extreme aspect ratio must not round the short edge to 0.
    #[test]
    fn extreme_aspect_ratio_keeps_min_dimension() {
        let dir = std::env::temp_dir().join(format!("wp_shot_thin_{}", std::process::id()));
        let dest = dir.join("shot.png");
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            5000,
            1,
            image::Rgb([0, 0, 0]),
        ));
        let b64 = encode_b64(&img, image::ImageFormat::Png);

        let info = process_and_save(&b64, 1.0, &dest).unwrap();

        assert_eq!(
            info.width,
            crate::settings::get().capture.screenshot_max_long_edge
        );
        assert!(info.height >= 1, "short edge must clamp to at least 1px");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn little_extra_detail_is_given_up_for_a_scale_of_one() {
        // A retina laptop, a small window on it, an element there, a tall page.
        assert_eq!(saved_scale(2880, 2.0, 1568), 1.0);
        assert_eq!(saved_scale(1568, 2.0, 1568), 2.0);
        assert_eq!(saved_scale(400, 2.0, 1568), 2.0);
        assert_eq!(saved_scale(3136, 1.0, 1568), 0.5);
        assert_eq!(saved_scale(1280, 1.0, 1568), 1.0);
    }

    /// An oversized capture is downscaled to the long-edge cap and stays PNG.
    #[test]
    fn oversized_capture_is_resized_and_png() {
        let dir = std::env::temp_dir().join(format!("wp_shot_big_{}", std::process::id()));
        let dest = dir.join("shot.png");
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            3000,
            1000,
            image::Rgb([10, 20, 30]),
        ));
        let b64 = encode_b64(&img, image::ImageFormat::Png);

        let info = process_and_save(&b64, 1.0, &dest).unwrap();

        assert_eq!(
            info.width,
            crate::settings::get().capture.screenshot_max_long_edge
        );
        let bytes = std::fs::read(&info.path).unwrap();
        assert_eq!(
            image::guess_format(&bytes).unwrap(),
            image::ImageFormat::Png
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
