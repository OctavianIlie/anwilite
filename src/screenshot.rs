
//! Flow: a request (keybinding or IPC) forces one full redraw; right after
//! that frame is rendered, `capture` copies the framebuffer into memory.
//! Naming, PNG encoding and writing happen on a worker thread (`spawn_save`),
//! so the compositor does not stall while the file is written.
//!
//! Files go to ~/Pictures/Screenshots/anwilite-YYYY-MM-DD_HH-MM-SS.png.

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::{ExportMem, TextureMapping};
use smithay::utils::{Buffer, Rectangle};
use std::fs;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Who asked for the screenshot: an IPC client (gets a reply) or a keybinding.
#[derive(Debug, Clone, Copy)]
pub struct Request {
    pub reply_to: Option<u64>,
}

/// Sent back from the worker thread when the file is written (or failed).
#[derive(Debug)]
pub struct Finished {
    pub reply_to: Option<u64>,
    pub result: Result<PathBuf, String>,
}

/// Top-down, tightly packed 8-bit RGB pixels.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// Copy the just-rendered framebuffer into memory.
/// Call after rendering and before the buffer is submitted.
pub fn capture<R: ExportMem>(
    renderer: &mut R,
    framebuffer: &R::Framebuffer<'_>,
    width: i32,
    height: i32,
) -> Result<Image, String> {
    if width <= 0 || height <= 0 {
        return Err("the output has no size yet".into());
    }
    let region = Rectangle::<i32, Buffer>::new((0, 0).into(), (width, height).into());
    // Abgr8888 is R, G, B, A byte order in memory (GL_RGBA / UNSIGNED_BYTE).
    let mapping = renderer
        .copy_framebuffer(framebuffer, region, Fourcc::Abgr8888)
        .map_err(|error| format!("cannot read the framebuffer: {error}"))?;
    // GL reads the window's default framebuffer bottom row first.
    let bottom_up = mapping.flipped();
    let pixels = renderer
        .map_texture(&mapping)
        .map_err(|error| format!("cannot map the screenshot pixels: {error}"))?;
    rgba_to_rgb(pixels, width as usize, height as usize, bottom_up)
}

/// Drop alpha (the desktop is opaque) and put the top row first.
fn rgba_to_rgb(
    pixels: &[u8],
    width: usize,
    height: usize,
    bottom_up: bool,
) -> Result<Image, String> {
    let stride = width * 4;
    if pixels.len() < stride * height {
        return Err(format!(
            "screenshot buffer too small: {} bytes for {width}x{height}",
            pixels.len()
        ));
    }

    let mut rgb = Vec::with_capacity(width * height * 3);
    for row in 0..height {
        let source = if bottom_up { height - 1 - row } else { row };
        let line = &pixels[source * stride..source * stride + stride];
        for pixel in line.chunks_exact(4) {
            rgb.extend_from_slice(&pixel[..3]);
        }
    }

    Ok(Image {
        width: width as u32,
        height: height as u32,
        rgb,
    })
}

/// Name, encode and write the file on a worker thread, then hand the result
/// to `done` (which wakes the compositor's event loop).
pub fn spawn_save(image: Image, request: Request, done: impl FnOnce(Finished) + Send + 'static) {
    let spawned = std::thread::Builder::new()
        .name("anwilite-screenshot".into())
        .spawn(move || {
            let result = screenshot_path().and_then(|path| {
                save_png(&image, &path)?;
                Ok(path)
            });
            done(Finished {
                reply_to: request.reply_to,
                result,
            });
        });
    if let Err(error) = spawned {
        eprintln!("Anwilite screenshot: cannot start worker thread: {error}");
    }
}

fn save_png(image: &Image, path: &Path) -> Result<(), String> {
    let file = fs::File::create(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), image.width, image.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|error| format!("cannot write PNG header: {error}"))?;
    writer
        .write_image_data(&image.rgb)
        .map_err(|error| format!("cannot write PNG data: {error}"))?;
    writer
        .finish()
        .map_err(|error| format!("cannot finish PNG: {error}"))?;
    Ok(())
}

/// ~/Pictures/Screenshots/anwilite-<local time>.png, never overwriting.
fn screenshot_path() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let directory = PathBuf::from(home).join("Pictures").join("Screenshots");
    fs::create_dir_all(&directory)
        .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;
    Ok(unique_path(&directory, &timestamp(), |path| path.exists()))
}

/// Local time from `date`, falling back to seconds since 1970.
fn timestamp() -> String {
    Command::new("date")
        .arg("+%Y-%m-%d_%H-%M-%S")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs().to_string())
                .unwrap_or_else(|_| "0".into())
        })
}

fn unique_path(directory: &Path, stamp: &str, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let first = directory.join(format!("anwilite-{stamp}.png"));
    if !exists(&first) {
        return first;
    }
    (2..)
        .map(|number| directory.join(format!("anwilite-{stamp}-{number}.png")))
        .find(|candidate| !exists(candidate))
        .expect("an unused file name exists")
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2x2 image: top row red, green; bottom row blue, white. Alpha varies.
    const TOP_DOWN: [u8; 16] = [
        255, 0, 0, 255, 0, 255, 0, 128, //
        0, 0, 255, 255, 255, 255, 255, 0,
    ];

    #[test]
    fn keeps_top_down_rows_and_drops_alpha() {
        let image = rgba_to_rgb(&TOP_DOWN, 2, 2, false).unwrap();
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(
            image.rgb,
            vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]
        );
    }

    #[test]
    fn flips_bottom_up_framebuffers() {
        let bottom_up: Vec<u8> = TOP_DOWN[8..]
            .iter()
            .chain(&TOP_DOWN[..8])
            .copied()
            .collect();
        let image = rgba_to_rgb(&bottom_up, 2, 2, true).unwrap();
        assert_eq!(
            image.rgb,
            vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]
        );
    }

    #[test]
    fn rejects_short_buffers() {
        assert!(rgba_to_rgb(&TOP_DOWN[..12], 2, 2, false).is_err());
    }

    #[test]
    fn never_overwrites_an_existing_file() {
        let directory = Path::new("/shots");
        let taken = [
            directory.join("anwilite-T.png"),
            directory.join("anwilite-T-2.png"),
        ];
        assert_eq!(
            unique_path(directory, "T", |path| taken.iter().any(|t| t == path)),
            directory.join("anwilite-T-3.png")
        );
        assert_eq!(
            unique_path(directory, "U", |_| false),
            directory.join("anwilite-U.png")
        );
    }
}