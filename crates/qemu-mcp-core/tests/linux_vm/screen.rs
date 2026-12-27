//! Screenshots of a painted framebuffer, compared pixel by pixel.

use std::time::Instant;

use anyhow::Result;
use image::{Rgb, RgbImage};
use qemu_mcp_core::backend::on;
use qemu_mcp_core::config::{ImageFormat, Screen};
use qemu_mcp_core::guest::Guest;
use qemu_mcp_core::screen::{difference, is_blank, render};
use qemu_mcp_proto::Rect;

use crate::{running, sh, spread};

/// Paints in the guest and takes a picture from outside.
pub async fn picture_of(guest: &Guest, kind: &str) -> Result<RgbImage> {
    // The console draws its cursor over everything.
    sh(guest, "printf '\\033[?25l' > /dev/tty1; chvt 1; echo 0 > /sys/class/graphics/fbcon/cursor_blink").await?;
    let size = sh(guest, &format!("qemu-mcp-test-helper paint {kind}")).await?;
    // The guest hands a changed picture to the display with the next frame.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let picture = on(&guest.backend, |b| b.screenshot()).await?;
    assert_eq!(size.trim(), format!("{}x{}", picture.width(), picture.height()));
    Ok(picture)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn a_screenshot_has_the_size_and_colours_of_the_screen() -> Result<()> {
    let guest = running("bios").await?;
    let bars = picture_of(&guest, "bars").await?;
    let (w, h) = bars.dimensions();
    for (x, y, colour) in [
        (w / 16, h / 2, [255, 255, 255]),
        (w * 11 / 16, h / 2, [255, 0, 0]),
        (w * 13 / 16, h / 2, [0, 0, 255]),
        (w - 1, h - 1, [0x12, 0x34, 0x56]),
        (3, 9, [48, 144, 128]),
    ] {
        assert_eq!(bars.get_pixel(x, y), &Rgb(colour), "at {x},{y}");
    }
    assert!(!is_blank(&bars));

    let noise = picture_of(&guest, "noise").await?;
    let wrong = noise
        .enumerate_pixels()
        .filter(|(x, y, p)| {
            let mix = (*x as u64 * 7919 + *y as u64 * 104_729 + u64::from(*x) * u64::from(*y) * 31) as u32;
            p.0 != [mix as u8, (mix >> 8) as u8, (mix >> 16) as u8]
        })
        .count();
    assert_eq!(wrong, 0, "of {} pixels", w * h);
    assert!(difference(&bars, &noise) > 0.9);

    let mut times = Vec::new();
    for _ in 0..20 {
        let begin = Instant::now();
        let again = on(&guest.backend, |b| b.screenshot()).await?;
        times.push(begin.elapsed());
        assert_eq!(difference(&noise, &again), 0.0);
    }
    println!("{w}x{h}: {}", spread(times));

    assert!(is_blank(&picture_of(&guest, "black").await?));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn parts_and_smaller_pictures_show_the_right_place() -> Result<()> {
    let guest = running("bios").await?;
    let bars = picture_of(&guest, "bars").await?;
    let config = Screen { max_edge: 640, format: ImageFormat::Png };
    let shot = render(&bars, None, &config)?;
    let small = image::load_from_memory(&shot.bytes)?.into_rgb8();
    assert_eq!(small.dimensions(), (640, 640 * bars.height() / bars.width()));
    // The middle of the red bar, in pixels of the small picture and back.
    assert_eq!(small.get_pixel(440, 200), &Rgb([255, 0, 0]));
    let (x, y) = shot.view.to_screen(440.0, 200.0);
    assert_eq!(bars.get_pixel(x as u32, y as u32), &Rgb([255, 0, 0]));
    assert_eq!(shot.view.from_screen(x, y), Some((440, 200)));

    let corner = Rect { x: 4, y: 4, w: 8, h: 8 };
    let shot = render(&bars, Some(corner), &config)?;
    let part = image::load_from_memory(&shot.bytes)?.into_rgb8();
    assert_eq!(part.dimensions(), (8, 8));
    assert_eq!(part.get_pixel(1, 2), &Rgb([5 * 16, 6 * 16, 128]));
    Ok(())
}
