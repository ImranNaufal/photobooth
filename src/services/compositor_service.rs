use image::codecs::gif::{GifEncoder, Repeat};
use image::{imageops, Delay, Frame, ImageBuffer, Rgba, RgbaImage};
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::{error, info, warn};

use crate::models::TemplateConfig;

pub struct CompositorService;

impl CompositorService {
    /// Decodes, center-crops, and resizes a single captured photo to fit its target template slot.
    #[allow(dead_code)]
    pub fn prepare_slot_image(
        photo_path: &Path,
        slot_width: u32,
        slot_height: u32,
    ) -> anyhow::Result<RgbaImage> {
        if !photo_path.exists() {
            anyhow::bail!("Photo file {:?} does not exist", photo_path);
        }
        let dyn_img = image::open(photo_path)?;
        Self::prepare_slot_from_dynamic(&dyn_img, slot_width, slot_height)
    }

    /// Center-crops and resizes an already-decoded image to fit its target template slot.
    pub fn prepare_slot_from_dynamic(
        dyn_img: &image::DynamicImage,
        slot_width: u32,
        slot_height: u32,
    ) -> anyhow::Result<RgbaImage> {
        if slot_width == 0 || slot_height == 0 {
            anyhow::bail!("Invalid slot dimensions {}x{}", slot_width, slot_height);
        }

        let rgba_src = dyn_img.to_rgba8();
        let sw = rgba_src.width();
        let sh = rgba_src.height();
        if sw == 0 || sh == 0 {
            anyhow::bail!("Source image has zero dimensions");
        }

        let target_ratio = slot_width as f32 / slot_height as f32;
        let src_ratio = sw as f32 / sh as f32;

        // Center Crop (Aspect Ratio Cover)
        let (crop_x, crop_y, crop_w, crop_h) = if src_ratio > target_ratio {
            let cw = ((sh as f32 * target_ratio).round() as u32).min(sw);
            let cx = (sw.saturating_sub(cw)) / 2;
            (cx, 0, cw, sh)
        } else {
            let ch = ((sw as f32 / target_ratio).round() as u32).min(sh);
            let cy = (sh.saturating_sub(ch)) / 2;
            (0, cy, sw, ch)
        };

        let cropped = imageops::crop_imm(
            &rgba_src,
            crop_x,
            crop_y,
            crop_w.min(sw.saturating_sub(crop_x)),
            crop_h.min(sh.saturating_sub(crop_y)),
        )
        .to_image();

        let resized = imageops::resize(
            &cropped,
            slot_width,
            slot_height,
            imageops::FilterType::Lanczos3,
        );
        // Mild micro-contrast unsharp mask restores optical crispness after high-ratio downscaling
        Ok(imageops::unsharpen(&resized, 0.75, 2))
    }

    #[allow(dead_code)]
    pub fn compose(
        photo_paths: &[PathBuf],
        template: &TemplateConfig,
        session_id: &str,
    ) -> anyhow::Result<(PathBuf, Vec<u8>, u32, u32)> {
        let prepared_slots: Vec<Option<RgbaImage>> = template
            .slots
            .par_iter()
            .map(|slot| {
                let photo_path = photo_paths.get(slot.effective_photo_index())?;
                if !photo_path.exists() {
                    warn!(
                        "Photo file {:?} does not exist. Skipping slot {}.",
                        photo_path, slot.index
                    );
                    return None;
                }
                match Self::prepare_slot_image(photo_path, slot.width, slot.height) {
                    Ok(img) => Some(img),
                    Err(e) => {
                        error!("Failed to prepare photo at {:?}: {:?}", photo_path, e);
                        None
                    }
                }
            })
            .collect();

        Self::compose_prepared(&prepared_slots, template, session_id)
    }

    /// Composes a 300 DPI print layout from pre-cropped/pre-resized slot images into `output/composites`.
    #[allow(dead_code)]
    pub fn compose_prepared(
        prepared_slots: &[Option<RgbaImage>],
        template: &TemplateConfig,
        session_id: &str,
    ) -> anyhow::Result<(PathBuf, Vec<u8>, u32, u32)> {
        Self::compose_prepared_to_dir(
            prepared_slots,
            template,
            session_id,
            Path::new("output/composites"),
        )
    }

    /// Composes a 300 DPI print layout from pre-cropped/pre-resized slot images into a target directory.
    #[allow(dead_code)]
    pub fn compose_prepared_to_dir(
        prepared_slots: &[Option<RgbaImage>],
        template: &TemplateConfig,
        session_id: &str,
        out_dir: &Path,
    ) -> anyhow::Result<(PathBuf, Vec<u8>, u32, u32)> {
        Self::compose_prepared_to_dir_with_dpi(
            prepared_slots,
            template,
            session_id,
            out_dir,
            false,
        )
    }

    /// Composes a print collage at 300 DPI (1x) or 600 DPI (2x up to 3600x2400) with JPEG Q98.
    pub fn compose_prepared_to_dir_with_dpi(
        prepared_slots: &[Option<RgbaImage>],
        template: &TemplateConfig,
        session_id: &str,
        out_dir: &Path,
        high_dpi_600: bool,
    ) -> anyhow::Result<(PathBuf, Vec<u8>, u32, u32)> {
        let scale: u32 = if high_dpi_600 { 2 } else { 1 };
        let dpi_value: u16 = if high_dpi_600 { 600 } else { 300 };
        let canvas_w = template.canvas_width * scale;
        let canvas_h = template.canvas_height * scale;

        info!(
            "Starting composition for session {}: canvas {}x{} ({} DPI), {} slots, is_strip_2x6: {}",
            session_id,
            canvas_w,
            canvas_h,
            dpi_value,
            template.slots.len(),
            template.is_strip_2x6
        );

        // 1. Initialize blank canvas (solid white for print)
        let mut canvas: RgbaImage =
            ImageBuffer::from_pixel(canvas_w, canvas_h, Rgba([255, 255, 255, 255]));

        // Load optional template image (auto-detect format even if extension differs)
        let overlay_path = Path::new(&template.overlay_png);
        let loaded_overlay: Option<(RgbaImage, bool)> =
            if !template.overlay_png.is_empty() && overlay_path.exists() {
                let decoded = image::ImageReader::open(overlay_path)
                    .ok()
                    .and_then(|r| r.with_guessed_format().ok())
                    .and_then(|r| r.decode().ok());
                decoded.map(|overlay_dyn| {
                    let rgba = if overlay_dyn.width() != canvas_w || overlay_dyn.height() != canvas_h {
                        imageops::resize(
                            &overlay_dyn.to_rgba8(),
                            canvas_w,
                            canvas_h,
                            imageops::FilterType::Lanczos3,
                        )
                    } else {
                        overlay_dyn.to_rgba8()
                    };
                    let has_cutouts = rgba.pixels().any(|p| p[3] < 245);
                    (rgba, has_cutouts)
                })
            } else {
                None
            };

        // If opaque background (e.g. JPG), draw it underneath photos; if transparent PNG, draw on top
        if let Some((ref bg_rgba, false)) = loaded_overlay {
            imageops::overlay(&mut canvas, bg_rgba, 0, 0);
        }

        // 2. Paste each prepared photo into its corresponding slot
        for (idx, slot) in template.slots.iter().enumerate() {
            if let Some(Some(resized)) = prepared_slots.get(idx) {
                let target_w = slot.width * scale;
                let target_h = slot.height * scale;
                let slot_img;
                let slot_ref: &RgbaImage =
                    if resized.width() != target_w || resized.height() != target_h {
                        slot_img = imageops::resize(
                            resized,
                            target_w,
                            target_h,
                            imageops::FilterType::Lanczos3,
                        );
                        &slot_img
                    } else {
                        resized
                    };
                let sx = (slot.x * scale) as i64;
                let sy = (slot.y * scale) as i64;
                imageops::overlay(&mut canvas, slot_ref, sx, sy);
                if template.is_strip_2x6 && template.slots.len() <= 3 {
                    if canvas_h >= canvas_w && template.canvas_width >= 1200 {
                        let half_w = canvas_w / 2;
                        imageops::overlay(
                            &mut canvas,
                            slot_ref,
                            (slot.x * scale + half_w) as i64,
                            sy,
                        );
                    } else if canvas_w > canvas_h && template.canvas_height >= 1200 {
                        let half_h = canvas_h / 2;
                        imageops::overlay(
                            &mut canvas,
                            slot_ref,
                            sx,
                            (slot.y * scale + half_h) as i64,
                        );
                    }
                }
            }
        }

        // 3. Alpha-blend transparent PNG overlay on top
        if let Some((ref ov_rgba, true)) = loaded_overlay {
            imageops::overlay(&mut canvas, ov_rgba, 0, 0);
            info!("Applied transparent overlay PNG {:?}", overlay_path);
        }

        // 5. Convert to RGB8 and save as high-res JPEG Q98 with exact DPI header
        fs::create_dir_all(out_dir)?;

        let dest_filename = format!("session_{}.jpg", session_id);
        let dest_path = out_dir.join(dest_filename);

        let rgb_canvas = image::DynamicImage::ImageRgba8(canvas).to_rgb8();

        let mut jpeg_bytes = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 98);
        encoder.encode_image(&rgb_canvas)?;

        let final_jpeg = Self::inject_jfif_dpi(&jpeg_bytes, dpi_value);
        fs::write(&dest_path, &final_jpeg)?;

        let raw_bytes = rgb_canvas.into_raw();
        info!(
            "Composite saved successfully ({} DPI JFIF Q98) to {:?}",
            dpi_value, dest_path
        );

        Ok((dest_path, raw_bytes, canvas_w, canvas_h))
    }

    /// Injects or updates JFIF APP0 marker with explicit 300 DPI.
    pub fn inject_jfif_300dpi(data: &[u8]) -> Vec<u8> {
        Self::inject_jfif_dpi(data, 300)
    }

    /// Injects or updates JFIF APP0 marker so print rasterizers read exact DPI (300 or 600).
    pub fn inject_jfif_dpi(data: &[u8], dpi: u16) -> Vec<u8> {
        let hi = (dpi >> 8) as u8;
        let lo = (dpi & 0xFF) as u8;
        let mut out = data.to_vec();
        if out.len() > 20 && out[0] == 0xFF && out[1] == 0xD8 && out[2] == 0xFF && out[3] == 0xE0 {
            if &out[6..11] == b"JFIF\0" {
                out[13] = 1; // Units: 1 = dots per inch (DPI)
                out[14] = hi;
                out[15] = lo;
                out[16] = hi;
                out[17] = lo;
                return out;
            }
        }
        if out.len() >= 2 && out[0] == 0xFF && out[1] == 0xD8 {
            let jfif_header: [u8; 18] = [
                0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x02, 0x01, hi, lo,
                hi, lo, 0x00, 0x00,
            ];
            let mut with_jfif = Vec::with_capacity(out.len() + 18);
            with_jfif.extend_from_slice(&out[0..2]);
            with_jfif.extend_from_slice(&jfif_header);
            with_jfif.extend_from_slice(&out[2..]);
            return with_jfif;
        }
        out
    }

    /// Generates an HD 720p boomerang Moment GIF for a single snap from pre-snap Live View movement frames + the crisp DSLR photo.
    pub fn generate_pose_moment_gif(
        live_frames: &[image::RgbImage],
        final_dslr_path: &Path,
        dest_gif_path: &Path,
    ) -> anyhow::Result<PathBuf> {
        if !final_dslr_path.exists() {
            anyhow::bail!("DSLR photo {:?} does not exist for Moment GIF", final_dslr_path);
        }
        let dslr_dyn = image::open(final_dslr_path)?;
        let dslr_scaled = dslr_dyn
            .resize(720, 720, imageops::FilterType::Lanczos3)
            .to_rgba8();
        let (tw, th) = (dslr_scaled.width().max(1), dslr_scaled.height().max(1));

        // Sample up to 8 evenly spaced pre-snap motion frames so motion feels fluid and fast
        let mut motion_frames: Vec<RgbaImage> = Vec::new();
        if live_frames.len() >= 2 {
            let step = (live_frames.len() as f32 / 8.0).max(1.0);
            let mut cursor = 0.0f32;
            while (cursor as usize) < live_frames.len() && motion_frames.len() < 8 {
                let rgb = &live_frames[cursor as usize];
                let dyn_f = image::DynamicImage::ImageRgb8(rgb.clone());
                let scaled = dyn_f
                    .resize_exact(tw, th, imageops::FilterType::Lanczos3)
                    .to_rgba8();
                motion_frames.push(scaled);
                cursor += step;
            }
        } else {
            // Subtle center-zoom burst fallback when live stream buffer was unavailable
            let dslr_rgba = dslr_scaled.clone();
            let inset_x = (tw / 24).max(2);
            let inset_y = (th / 24).max(2);
            if tw > inset_x * 4 && th > inset_y * 4 {
                let cropped = imageops::crop_imm(
                    &dslr_rgba,
                    inset_x,
                    inset_y,
                    tw - inset_x * 2,
                    th - inset_y * 2,
                )
                .to_image();
                let zoomed =
                    imageops::resize(&cropped, tw, th, imageops::FilterType::Lanczos3);
                motion_frames.push(zoomed);
            }
        }

        if let Some(parent) = dest_gif_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut gif_bytes: Vec<u8> = Vec::new();
        {
            let mut encoder = GifEncoder::new_with_speed(&mut gif_bytes, 2);
            encoder.set_repeat(Repeat::Infinite)?;
            let fast_delay = Delay::from_numer_denom_ms(100, 1);
            let hero_delay = Delay::from_numer_denom_ms(450, 1);

            for frame_img in &motion_frames {
                encoder.encode_frame(Frame::from_parts(frame_img.clone(), 0, 0, fast_delay))?;
            }
            encoder.encode_frame(Frame::from_parts(dslr_scaled, 0, 0, hero_delay))?;
            for frame_img in motion_frames.iter().rev() {
                encoder.encode_frame(Frame::from_parts(frame_img.clone(), 0, 0, fast_delay))?;
            }
        }

        let tmp_path = dest_gif_path.with_extension("gif.tmp");
        fs::write(&tmp_path, &gif_bytes)?;
        fs::rename(&tmp_path, dest_gif_path)?;
        info!(
            "Generated Moment GIF ({} bytes, {} motion frames + DSLR peak) at {:?}",
            gif_bytes.len(),
            motion_frames.len(),
            dest_gif_path
        );
        Ok(dest_gif_path.to_path_buf())
    }

    /// Generates a standalone ping-pong animated GIF (max 720px wide, no template frame overlay)
    /// from the captured raw pose photos and saves it atomically to `dest_gif_path`.
    pub fn generate_standalone_gif(
        pose_paths: &[PathBuf],
        dest_gif_path: &Path,
    ) -> anyhow::Result<PathBuf> {
        let mut decoded_frames: Vec<RgbaImage> = Vec::with_capacity(pose_paths.len());
        let mut target_dims: Option<(u32, u32)> = None;

        for p in pose_paths {
            if !p.exists() {
                continue;
            }
            let dyn_img = image::open(p)?;
            let resized = match target_dims {
                None => {
                    let r = dyn_img.resize(720, 720, imageops::FilterType::Lanczos3).to_rgba8();
                    target_dims = Some((r.width(), r.height()));
                    r
                }
                Some((tw, th)) => dyn_img
                    .resize_exact(tw, th, imageops::FilterType::Lanczos3)
                    .to_rgba8(),
            };
            decoded_frames.push(resized);
        }

        if decoded_frames.is_empty() {
            anyhow::bail!("No readable pose photos found to build GIF");
        }

        // Ping-Pong order: [0, 1, 2, 1] for 3 poses (or forward cycle for 1-2 poses)
        let mut order: Vec<usize> = (0..decoded_frames.len()).collect();
        if decoded_frames.len() >= 3 {
            for idx in (1..decoded_frames.len() - 1).rev() {
                order.push(idx);
            }
        }

        if let Some(parent) = dest_gif_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut gif_bytes: Vec<u8> = Vec::new();
        {
            let mut encoder = GifEncoder::new_with_speed(&mut gif_bytes, 2);
            encoder.set_repeat(Repeat::Infinite)?;
            let delay = Delay::from_numer_denom_ms(450, 1);
            for &idx in &order {
                let frame = Frame::from_parts(decoded_frames[idx].clone(), 0, 0, delay);
                encoder.encode_frame(frame)?;
            }
        }

        let tmp_path = dest_gif_path.with_extension("gif.tmp");
        fs::write(&tmp_path, &gif_bytes)?;
        fs::rename(&tmp_path, dest_gif_path)?;
        info!(
            "Generated standalone ping-pong GIF ({} bytes, {} frames) at {:?}",
            gif_bytes.len(),
            order.len(),
            dest_gif_path
        );
        Ok(dest_gif_path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn test_generate_standalone_gif_ping_pong() {
        let dir = std::env::temp_dir().join(format!("pb_gif_test_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let mut paths = Vec::new();
        for (i, rgb) in [[220u8, 40, 40], [40u8, 200, 80], [50u8, 90, 230]]
            .iter()
            .enumerate()
        {
            let p = dir.join(format!("pose_{}.jpg", i + 1));
            let img = ImageBuffer::from_pixel(120, 80, image::Rgb(*rgb));
            img.save(&p).unwrap();
            paths.push(p);
        }

        let gif_out = dir.join("session_test.gif");
        CompositorService::generate_standalone_gif(&paths, &gif_out).unwrap();
        let bytes = fs::read(&gif_out).unwrap();
        assert!(bytes.starts_with(b"GIF89a") || bytes.starts_with(b"GIF87a"));
        assert!(bytes.len() > 200);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_generate_pose_moment_gif_with_live_frames() {
        let dir = std::env::temp_dir().join(format!("pb_moment_gif_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let dslr_path = dir.join("pose_1.jpg");
        ImageBuffer::from_pixel(300, 200, image::Rgb([240u8, 120, 40]))
            .save(&dslr_path)
            .unwrap();

        let live_frames: Vec<image::RgbImage> = (0..10)
            .map(|i| ImageBuffer::from_pixel(150, 100, image::Rgb([30 + i * 18, 90, 200])))
            .collect();

        let gif_out = dir.join("session_test_pose_1.gif");
        CompositorService::generate_pose_moment_gif(&live_frames, &dslr_path, &gif_out).unwrap();
        let bytes = fs::read(&gif_out).unwrap();
        assert!(bytes.starts_with(b"GIF89a") || bytes.starts_with(b"GIF87a"));
        assert!(bytes.len() > 300);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_compose_600dpi_doubles_dimensions_and_sets_jfif_600() {
        let dir = std::env::temp_dir().join(format!("pb_600dpi_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let tmpl = TemplateConfig::default_templates()[0].clone();
        let slots: Vec<Option<RgbaImage>> = tmpl
            .slots
            .iter()
            .map(|s| {
                Some(ImageBuffer::from_pixel(
                    s.width * 2,
                    s.height * 2,
                    Rgba([80, 160, 220, 255]),
                ))
            })
            .collect();

        let (out_path, _, cw, ch) =
            CompositorService::compose_prepared_to_dir_with_dpi(&slots, &tmpl, "hq600", &dir, true)
                .unwrap();
        assert_eq!(cw, tmpl.canvas_width * 2);
        assert_eq!(ch, tmpl.canvas_height * 2);
        let jpg = fs::read(&out_path).unwrap();
        // Check JFIF APP0 header contains Xdensity=600 (0x0258) & Ydensity=600 (0x0258)
        let pos = jpg.windows(5).position(|w| w == b"JFIF\0").unwrap();
        assert_eq!(jpg[pos + 7], 1); // units = DPI
        assert_eq!(u16::from_be_bytes([jpg[pos + 8], jpg[pos + 9]]), 600);
        assert_eq!(u16::from_be_bytes([jpg[pos + 10], jpg[pos + 11]]), 600);
        let _ = fs::remove_dir_all(&dir);
    }
}
