//! Screenshots, and the way back from their pixels to the screen's.

use std::io::Cursor;

use anyhow::{Result, bail};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::imageops::{self, FilterType as Resize};
use image::{ImageEncoder, RgbImage};
use qemu_mcp_proto::Rect;

use crate::config::{ImageFormat, Screen};

/// How the last picture a session saw lies on the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    pub area: Rect,
    /// Screen pixels per picture pixel.
    pub scale: f64,
    pub screen: (u32, u32),
}

impl View {
    pub fn to_screen(&self, x: f64, y: f64) -> (i32, i32) {
        (self.area.x + (x * self.scale).round() as i32, self.area.y + (y * self.scale).round() as i32)
    }

    /// Nothing if the point is outside of the picture.
    pub fn from_screen(&self, x: i32, y: i32) -> Option<(i32, i32)> {
        let inside =
            x >= self.area.x && y >= self.area.y && x < self.area.x + self.area.w && y < self.area.y + self.area.h;
        let back = |at: i32, start: i32| (f64::from(at - start) / self.scale).round() as i32;
        inside.then(|| (back(x, self.area.x), back(y, self.area.y)))
    }
}

pub struct Shot {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub size: (u32, u32),
    pub view: View,
}

/// Cuts out `area`, scales it to what the model can see without loss, and encodes it.
pub fn render(screen: &RgbImage, area: Option<Rect>, config: &Screen) -> Result<Shot> {
    let full = Rect { x: 0, y: 0, w: screen.width() as i32, h: screen.height() as i32 };
    let area = match area {
        Some(area) => clip(area, full)?,
        None => full,
    };
    let cut = imageops::crop_imm(screen, area.x as u32, area.y as u32, area.w as u32, area.h as u32);
    let long = area.w.max(area.h) as f64;
    let scale = (long / f64::from(config.max_edge.clamp(320, 3000))).max(1.0);
    let picture = if scale > 1.0 {
        let to = |side: i32| (f64::from(side) / scale).round().max(1.0) as u32;
        imageops::resize(&*cut, to(area.w), to(area.h), Resize::CatmullRom)
    } else {
        cut.to_image()
    };
    let (bytes, mime) = encode(&picture, config.format)?;
    let view = View { area, scale, screen: screen.dimensions() };
    Ok(Shot { bytes, mime, size: picture.dimensions(), view })
}

pub fn encode(picture: &RgbImage, format: ImageFormat) -> Result<(Vec<u8>, &'static str)> {
    let mut bytes = Cursor::new(Vec::new());
    let (w, h) = picture.dimensions();
    let kind = image::ExtendedColorType::Rgb8;
    let mime = match format {
        ImageFormat::Png => {
            PngEncoder::new_with_quality(&mut bytes, CompressionType::Fast, FilterType::Adaptive)
                .write_image(picture, w, h, kind)?;
            "image/png"
        }
        ImageFormat::Jpeg => {
            JpegEncoder::new_with_quality(&mut bytes, 85).write_image(picture, w, h, kind)?;
            "image/jpeg"
        }
    };
    Ok((bytes.into_inner(), mime))
}

fn clip(area: Rect, full: Rect) -> Result<Rect> {
    let x = area.x.max(0);
    let y = area.y.max(0);
    let w = (area.x + area.w).min(full.w) - x;
    let h = (area.y + area.h).min(full.h) - y;
    if w <= 0 || h <= 0 {
        bail!("this region is outside the screen, which is {}x{}", full.w, full.h);
    }
    Ok(Rect { x, y, w, h })
}

/// Share of pixels that differ noticeably, 0 to 1. A blinking cursor stays below 0.0005.
pub fn difference(a: &RgbImage, b: &RgbImage) -> f64 {
    if a.dimensions() != b.dimensions() {
        return 1.0;
    }
    changed_pixels(a, b).count() as f64 / (f64::from(a.width()) * f64::from(a.height())).max(1.0)
}

/// Where two pictures of the same size differ noticeably, row by row.
fn changed_pixels(a: &RgbImage, b: &RgbImage) -> impl Iterator<Item = (i32, i32)> {
    let width = a.width().max(1) as usize;
    let pairs = a.as_raw().as_chunks::<3>().0.iter().zip(b.as_raw().as_chunks::<3>().0);
    pairs
        .enumerate()
        .filter(|(_, (p, q))| p.iter().zip(q.iter()).any(|(x, y)| x.abs_diff(*y) > 8))
        .map(move |(at, _)| ((at % width) as i32, (at / width) as i32))
}

/// The part of the screen with all differences between two pictures of the same size, and a
/// little around it.
pub fn changed_area(a: &RgbImage, b: &RgbImage) -> Option<Rect> {
    const AROUND: i32 = 40;
    let mut found: Option<[i32; 4]> = None;
    for (x, y) in changed_pixels(a, b) {
        let [left, top, right, bottom] = found.unwrap_or([x, y, x, y]);
        found = Some([left.min(x), top.min(y), right.max(x), bottom.max(y)]);
    }
    let [left, top, right, bottom] = found?;
    let (w, h) = (right - left + 1 + 2 * AROUND, bottom - top + 1 + 2 * AROUND);
    let full = Rect { x: 0, y: 0, w: a.width() as i32, h: a.height() as i32 };
    clip(Rect { x: left - AROUND, y: top - AROUND, w, h }, full).ok()
}

/// Whether the screen shows nothing, as during a boot or with the display asleep.
pub fn is_blank(picture: &RgbImage) -> bool {
    let mut pixels = picture.pixels().step_by(97);
    let Some(first) = pixels.next() else { return true };
    pixels.all(|p| p.0.iter().zip(first.0).all(|(a, b)| a.abs_diff(b) < 6))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinates_survive_scaling() {
        let screen = RgbImage::new(3840, 2160);
        let config = Screen { max_edge: 1920, format: ImageFormat::Png };
        let shot = render(&screen, None, &config).unwrap();
        assert_eq!(shot.size, (1920, 1080));
        assert_eq!(shot.view.to_screen(960.0, 540.0), (1920, 1080));
        assert_eq!(shot.view.from_screen(1920, 1080), Some((960, 540)));
    }

    #[test]
    fn a_region_is_not_scaled_and_is_clipped() {
        let screen = RgbImage::new(1920, 1080);
        let area = Rect { x: 1800, y: 1000, w: 500, h: 500 };
        let shot = render(&screen, Some(area), &Screen::default()).unwrap();
        assert_eq!(shot.size, (120, 80));
        assert_eq!(shot.view.to_screen(1.0, 2.0), (1801, 1002));
        assert_eq!(shot.view.from_screen(5, 5), None);
        assert!(render(&screen, Some(Rect { x: 1920, y: 0, w: 5, h: 5 }), &Screen::default()).is_err());
    }

    #[test]
    fn changes_are_measured() {
        let a = RgbImage::new(100, 100);
        let mut b = a.clone();
        assert_eq!(difference(&a, &b), 0.0);
        assert!(is_blank(&a));
        b.put_pixel(0, 0, image::Rgb([255, 255, 255]));
        assert!((difference(&a, &b) - 0.0001).abs() < 1e-9);
        assert_eq!(changed_area(&a, &a), None);
        assert_eq!(changed_area(&a, &b), Some(Rect { x: 0, y: 0, w: 41, h: 41 }));
        b.put_pixel(70, 50, image::Rgb([255, 255, 255]));
        assert_eq!(changed_area(&a, &b), Some(Rect { x: 0, y: 0, w: 100, h: 91 }));
    }
}
