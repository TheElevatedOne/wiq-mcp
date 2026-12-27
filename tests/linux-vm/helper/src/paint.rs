//! Pictures on the framebuffer that a screenshot on the host has to show exactly.

use std::io::{self, Write};

fn number(name: &str) -> io::Result<Vec<usize>> {
    let path = format!("/sys/class/graphics/fb0/{name}");
    let text = std::fs::read_to_string(&path).map_err(|e| io::Error::other(format!("{path}: {e}")))?;
    Ok(text.trim().split(',').filter_map(|n| n.parse().ok()).collect())
}

/// `bars`: eight vertical bars, and in the top left corner a 16x16 square whose pixels say
/// where they are. `noise`: every pixel differs from its neighbours.
pub fn paint(kind: &str) -> io::Result<()> {
    let (size, stride, bits) = (number("virtual_size")?, number("stride")?, number("bits_per_pixel")?);
    let (&[w, h], &[stride], &[32]) = (&size[..], &stride[..], &bits[..]) else {
        return Err(io::Error::other(format!("cannot paint on {size:?} with {bits:?} bits")));
    };
    let mut picture = vec![0u8; stride * h];
    for y in 0..h {
        for x in 0..w {
            let [r, g, b] = match kind {
                "bars" if x < 16 && y < 16 => [x as u8 * 16, y as u8 * 16, 128],
                "bars" => BARS[x * 8 / w],
                "noise" => {
                    let mix = (x * 7919 + y * 104_729 + x * y * 31) as u32;
                    [mix as u8, (mix >> 8) as u8, (mix >> 16) as u8]
                }
                _ => [0; 3],
            };
            picture[y * stride + x * 4..][..4].copy_from_slice(&[b, g, r, 0]);
        }
    }
    std::fs::File::options().write(true).open("/dev/fb0")?.write_all(&picture)?;
    println!("{w}x{h}");
    Ok(())
}

const BARS: [[u8; 3]; 8] = [
    [255, 255, 255],
    [255, 255, 0],
    [0, 255, 255],
    [0, 255, 0],
    [255, 0, 255],
    [255, 0, 0],
    [0, 0, 255],
    [0x12, 0x34, 0x56],
];
