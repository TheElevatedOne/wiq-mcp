//! Text recognition of Windows, on the pixels of the screen.

use qemu_mcp_proto::{Fault, OcrLine, OcrWord, Rect};
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use crate::session::{Answer, fault, fault_with, value};

pub fn read(area: Option<Rect>) -> Answer {
    // SAFETY: no pointers are passed.
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let area = area.unwrap_or(Rect { x: 0, y: 0, w: width, h: height });
    let (x, y) = (area.x.max(0), area.y.max(0));
    let area = Rect { x, y, w: (area.x + area.w).min(width) - x, h: (area.y + area.h).min(height) - y };
    if area.w < 4 || area.h < 4 {
        return Err(fault("this part of the screen is empty"));
    }
    let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|e| {
        let reason = Some(e.message()).filter(|m| !m.is_empty()).map(|m| format!(": {m}")).unwrap_or_default();
        fault_with(
            format!("Windows has no text recognition for its display language{reason}"),
            "install the OCR feature of a language",
        )
    })?;
    // Text of programs is small for a recogniser that was made for photos.
    let most = OcrEngine::MaxImageDimension().unwrap_or(2600) as i32;
    let factor = if area.w.max(area.h) * 2 <= most { 2 } else { 1 };
    let mut pixels = grab(area)?;
    if factor == 2 {
        pixels = double(&pixels, area.w as usize, area.h as usize);
    }
    let lines = recognise(&engine, &pixels, area.w * factor, area.h * factor).map_err(fault)?;
    let scale = |rect: windows::Foundation::Rect| Rect {
        x: area.x + (rect.X / factor as f32) as i32,
        y: area.y + (rect.Y / factor as f32) as i32,
        w: (rect.Width / factor as f32).ceil() as i32,
        h: (rect.Height / factor as f32).ceil() as i32,
    };
    let lines: Vec<OcrLine> = lines
        .into_iter()
        .map(|(text, words)| OcrLine {
            text,
            words: words.into_iter().map(|(text, rect)| OcrWord { text, rect: scale(rect) }).collect(),
        })
        .collect();
    value(lines)
}

type Line = (String, Vec<(String, windows::Foundation::Rect)>);

fn recognise(engine: &OcrEngine, pixels: &[u8], width: i32, height: i32) -> windows::core::Result<Vec<Line>> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(pixels)?;
    let buffer = writer.DetachBuffer()?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, width, height)?;
    let result = engine.RecognizeAsync(&bitmap)?.join()?;
    let mut lines = Vec::new();
    for line in result.Lines()? {
        let mut words = Vec::new();
        for word in line.Words()? {
            words.push((word.Text()?.to_string_lossy(), word.BoundingRect()?));
        }
        lines.push((line.Text()?.to_string_lossy(), words));
    }
    Ok(lines)
}

/// BGRA, from the top down.
fn grab(area: Rect) -> Result<Vec<u8>, Fault> {
    let mut pixels = vec![0u8; area.w as usize * area.h as usize * 4];
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: area.w,
            biHeight: -area.h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: the buffer holds all lines of the format that `info` describes, and all
    // objects are released again.
    unsafe {
        let screen = GetDC(None);
        let memory = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, area.w, area.h);
        let old = SelectObject(memory, bitmap.into());
        let copied = BitBlt(memory, 0, 0, area.w, area.h, Some(screen), area.x, area.y, SRCCOPY);
        SelectObject(memory, old);
        let lines =
            GetDIBits(memory, bitmap, 0, area.h as u32, Some(pixels.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        if copied.is_err() || lines == 0 {
            return Err(fault_with(
                "the screen cannot be read, as while an admin prompt or the lock screen is open",
                "use screenshot, and keyboard with via=host",
            ));
        }
    }
    // The alpha channel is not set by GDI.
    pixels.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
    Ok(pixels)
}

/// Twice the size, with the pixels in between mixed from their neighbours.
fn double(pixels: &[u8], width: usize, height: usize) -> Vec<u8> {
    let mut out = vec![0u8; pixels.len() * 4];
    let at = |x: usize, y: usize, c: usize| u16::from(pixels[(y.min(height - 1) * width + x.min(width - 1)) * 4 + c]);
    for y in 0..height * 2 {
        for x in 0..width * 2 {
            let (left, top) = (x / 2, y / 2);
            let (right, bottom) = (left + x % 2, top + y % 2);
            for c in 0..4 {
                let sum = at(left, top, c) + at(right, top, c) + at(left, bottom, c) + at(right, bottom, c);
                out[(y * width * 2 + x) * 4 + c] = (sum / 4) as u8;
            }
        }
    }
    out
}
