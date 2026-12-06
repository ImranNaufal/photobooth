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

        Ok(imageops::resize(
            &cropped,
            slot_width,
            slot_height,
            imageops::FilterType::Lanczos3,
        ))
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
    pub fn compose_prepared_to_dir(
        prepared_slots: &[Option<RgbaImage>],
        template: &TemplateConfig,
        session_id: &str,
        out_dir: &Path,
    ) -> anyhow::Result<(PathBuf, Vec<u8>, u32, u32)> {
        let canvas_w = template.canvas_width;
        let canvas_h = template.canvas_height;

        info!(
            "Starting composition for session {}: canvas {}x{}, {} slots, is_strip_2x6: {}",
            session_id,
            canvas_w,
            canvas_h,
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
                imageops::overlay(&mut canvas, resized, slot.x as i64, slot.y as i64);
                if template.is_strip_2x6 && template.slots.len() <= 3 {
                    if canvas_h >= canvas_w && canvas_w >= 1200 {
                        let half_w = canvas_w / 2;
                        imageops::overlay(
                            &mut canvas,
                            resized,
                            (slot.x + half_w) as i64,
                            slot.y as i64,
                        );
                    } else if canvas_w > canvas_h && canvas_h >= 1200 {
                        let half_h = canvas_h / 2;
                        imageops::overlay(
                            &mut canvas,
                            resized,
                            slot.x as i64,
                            (slot.y + half_h) as i64,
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

        // 5. Convert to RGB8 and save as high-res 300 DPI JPEG
        fs::create_dir_all(out_dir)?;

        let dest_filename = format!("session_{}.jpg", session_id);
        let dest_path = out_dir.join(dest_filename);

        let rgb_canvas = image::DynamicImage::ImageRgba8(canvas).to_rgb8();

        let mut jpeg_bytes = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 95);
        encoder.encode_image(&rgb_canvas)?;

        let final_jpeg = Self::inject_jfif_300dpi(&jpeg_bytes);
        fs::write(&dest_path, &final_jpeg)?;

        let raw_bytes = rgb_canvas.into_raw();
        info!(
            "Composite saved successfully with 300 DPI JFIF header to {:?}",
            dest_path
        );

        Ok((dest_path, raw_bytes, canvas_w, canvas_h))
    }

    /// Injects or updates JFIF APP0 marker so dye-sub printer rasterizers read explicit 300 DPI
    pub fn inject_jfif_300dpi(data: &[u8]) -> Vec<u8> {
        let mut out = data.to_vec();
        if out.len() > 20 && out[0] == 0xFF && out[1] == 0xD8 && out[2] == 0xFF && out[3] == 0xE0 {
            if &out[6..11] == b"JFIF\0" {
                out[13] = 1; // Units: 1 = dots per inch (DPI)
                out[14] = 0x01; // Xdensity high byte (300)
                out[15] = 0x2C; // Xdensity low byte
                out[16] = 0x01; // Ydensity high byte (300)
                out[17] = 0x2C; // Ydensity low byte
                return out;
            }
        }
        if out.len() >= 2 && out[0] == 0xFF && out[1] == 0xD8 {
            let jfif_header: [u8; 18] = [
                0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x02, 0x01, 0x01, 0x2C,
                0x01, 0x2C, 0x00, 0x00,
            ];
            let mut with_jfif = Vec::with_capacity(out.len() + 18);
            with_jfif.extend_from_slice(&out[0..2]);
            with_jfif.extend_from_slice(&jfif_header);
            with_jfif.extend_from_slice(&out[2..]);
            return with_jfif;
        }
        out
    }

    /// Generates a standalone ping-pong animated GIF (max 640px wide, no template frame overlay)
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
                    let r = dyn_img.resize(640, 640, imageops::FilterType::Triangle).to_rgba8();
                    target_dims = Some((r.width(), r.height()));
                    r
                }
                Some((tw, th)) => dyn_img
                    .resize_exact(tw, th, imageops::FilterType::Triangle)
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
            let mut encoder = GifEncoder::new_with_speed(&mut gif_bytes, 10);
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
}
