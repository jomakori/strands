//! Renders a 512px PNG preview for image/video/audio/pdf bytes, tiling on failure.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};

const EDGE: u32 = 512;
const MAX_INPUT_BYTES: usize = 40 * 1024 * 1024;
/// Wall clock a helper binary gets before it is killed and the tile is used.
const HELPER_SECS: u64 = 15;

/// A rendered thumbnail: always PNG bytes, plus the dimensions they decode to.
pub struct Thumb {
    pub content_type: String,
    pub bytes: Vec<u8>,
    pub width: i32,
    pub height: i32,
}

/// Turns image/video/audio/pdf (or anything else) bytes into a 512px PNG preview.
pub fn render(content_type: &str, bytes: &[u8], hint: &str) -> Thumb {
    if bytes.is_empty() || bytes.len() > MAX_INPUT_BYTES {
        return tile(hint);
    }
    let kind = content_type.trim().to_ascii_lowercase();
    let made = if kind.starts_with("image/") {
        from_image(bytes)
    } else if kind.starts_with("video/") {
        from_video(bytes)
    } else if kind.starts_with("audio/") {
        from_audio(bytes)
    } else if kind.starts_with("application/pdf") {
        from_pdf(bytes)
    } else {
        None
    };
    made.unwrap_or_else(|| tile(hint))
}

/// Decodes the bytes, fits them in the 512 box and re-encodes as PNG.
fn from_image(bytes: &[u8]) -> Option<Thumb> {
    finish(image::load_from_memory(bytes).ok()?)
}

/// Grabs one frame via ffmpeg, retrying once at `-ss 0` when the first is dark or absent.
fn from_video(bytes: &[u8]) -> Option<Thumb> {
    let src = TempPath::write(bytes, "video");
    let frame = ["1", "0"]
        .iter()
        .find_map(|seek| video_frame(&src.0, seek))?;
    finish(frame)
}

/// Runs `ffmpeg -ss <seek> -i <path> ... png -` and decodes the piped frame.
fn video_frame(src: &Path, seek: &str) -> Option<DynamicImage> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-ss", seek, "-i"])
        .arg(src)
        .args(["-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "-"]);
    let out = run_bounded(cmd, HELPER_SECS)?;
    if !out.ok {
        return None;
    }
    let frame = image::load_from_memory(&out.stdout).ok()?;
    if is_dark(&frame) { None } else { Some(frame) }
}

/// Renders a 512x128 waveform via ffmpeg's showwavespic and re-encodes it.
fn from_audio(bytes: &[u8]) -> Option<Thumb> {
    let src = TempPath::write(bytes, "audio");
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-i"])
        .arg(&src.0)
        .args([
            "-filter_complex",
            "showwavespic=s=512x128:colors=#7aa2f7",
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ]);
    let out = run_bounded(cmd, HELPER_SECS)?;
    if !out.ok {
        return None;
    }
    finish(image::load_from_memory(&out.stdout).ok()?)
}

/// Renders page 1 at 60 dpi with pdftoppm and re-encodes the PNG it writes.
fn from_pdf(bytes: &[u8]) -> Option<Thumb> {
    let src = TempPath::write(bytes, "pdf");
    let prefix = TempPath::new();
    let mut cmd = Command::new("pdftoppm");
    cmd.args(["-png", "-f", "1", "-l", "1", "-r", "60", "-singlefile"])
        .arg(&src.0)
        .arg(&prefix.0);
    let out = run_bounded(cmd, HELPER_SECS)?;
    if !out.ok {
        return None;
    }
    let page = std::fs::read(prefix.0.with_extension("png")).ok()?;
    finish(image::load_from_memory(&page).ok()?)
}

/// Runs a helper binary under a deadline, draining stdout so a full pipe cannot deadlock.
fn run_bounded(mut cmd: Command, secs: u64) -> Option<Bounded> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    let sink = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&sink);
    let reader = thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(read) = pipe.read(&mut chunk) {
            if read == 0 {
                break;
            }
            if let Ok(mut out) = writer.lock() {
                out.extend_from_slice(&chunk[..read]);
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(secs);
    let finished = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let _ = reader.join();
    let stdout = sink.lock().map(|out| out.clone()).unwrap_or_default();
    Some(Bounded {
        ok: finished && !stdout.is_empty(),
        stdout,
    })
}

/// What a helper binary returned inside its deadline.
struct Bounded {
    ok: bool,
    stdout: Vec<u8>,
}

/// Fits the image in the 512 box and encodes it as PNG.
fn finish(img: DynamicImage) -> Option<Thumb> {
    let img = img.resize(EDGE, EDGE, FilterType::Lanczos3);
    let (width, height) = (img.width() as i32, img.height() as i32);
    let bytes = encode(&img)?;
    Some(Thumb {
        content_type: "image/png".to_string(),
        bytes,
        width,
        height,
    })
}

/// Encodes any dynamic image as PNG bytes.
fn encode(img: &DynamicImage) -> Option<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// True when the frame's average channel value is near-black.
fn is_dark(img: &DynamicImage) -> bool {
    let small = img.resize_exact(16, 16, FilterType::Triangle).to_rgba8();
    let mut sum = 0u64;
    for px in small.pixels() {
        sum += u64::from(px[0]) + u64::from(px[1]) + u64::from(px[2]);
    }
    let count = u64::from(small.width()) * u64::from(small.height()) * 3;
    (sum / count.max(1)) < 8
}

/// Builds the 512x512 fallback tile whose colour and glyph follow `hint`.
fn tile(hint: &str) -> Thumb {
    let (colour, shape) = palette(hint);
    let mut img = RgbaImage::from_pixel(EDGE, EDGE, Rgba([colour.0, colour.1, colour.2, 255]));
    match shape {
        Shape::Play => draw_play(&mut img),
        Shape::Bars => draw_bars(&mut img),
        Shape::Page => draw_page(&mut img),
        Shape::Dot => draw_dot(&mut img),
    }
    let bytes = encode(&DynamicImage::ImageRgba8(img)).unwrap_or_default();
    Thumb {
        content_type: "image/png".to_string(),
        bytes,
        width: EDGE as i32,
        height: EDGE as i32,
    }
}

enum Shape {
    Play,
    Bars,
    Page,
    Dot,
}

/// Maps a note kind or extension to the tile colour and glyph.
fn palette(hint: &str) -> ((u8, u8, u8), Shape) {
    let h = hint.trim().to_ascii_lowercase();
    let is = |names: &[&str]| names.contains(&h.as_str());
    if h.contains("video") || is(&["mp4", "mov", "webm", "mkv", "m4v"]) {
        ((138, 100, 214), Shape::Play)
    } else if h.contains("audio") || is(&["mp3", "m4a", "wav", "ogg", "opus", "aac", "flac"]) {
        ((58, 118, 206), Shape::Bars)
    } else if h.contains("photo")
        || is(&["image", "img", "jpg", "jpeg", "png", "gif", "webp", "heic"])
    {
        ((214, 122, 44), Shape::Dot)
    } else {
        ((104, 110, 122), Shape::Page)
    }
}

/// Fills a right-pointing play triangle centred in the image.
fn draw_play(img: &mut RgbaImage) {
    let white = Rgba([255, 255, 255, 255]);
    let (left, right, mid) = (176u32, 344u32, 256u32);
    for x in left..right {
        let half = (x - left) * 96 / (right - left);
        for y in (mid - half)..=(mid + half) {
            img.put_pixel(x, y, white);
        }
    }
}

/// Fills three vertical bars of varying height centred in the image.
fn draw_bars(img: &mut RgbaImage) {
    let white = Rgba([255, 255, 255, 255]);
    for (i, height) in [176u32, 264, 120].iter().enumerate() {
        let x0 = 176 + i as u32 * 72;
        let y0 = 256 - height / 2;
        for x in x0..(x0 + 48) {
            for y in y0..(y0 + height) {
                img.put_pixel(x, y, white);
            }
        }
    }
}

/// Draws a bordered page outline with three short text lines.
fn draw_page(img: &mut RgbaImage) {
    let white = Rgba([255, 255, 255, 255]);
    let (x0, y0, x1, y1, stroke) = (160u32, 104u32, 352u32, 408u32, 10u32);
    for x in x0..=x1 {
        for t in 0..stroke {
            img.put_pixel(x, y0 + t, white);
            img.put_pixel(x, y1 - t, white);
        }
    }
    for y in y0..=y1 {
        for t in 0..stroke {
            img.put_pixel(x0 + t, y, white);
            img.put_pixel(x1 - t, y, white);
        }
    }
    for i in 0..3u32 {
        let y = 208 + i * 48;
        for x in 192..(328 - i * 40) {
            for t in 0..6 {
                img.put_pixel(x, y + t, white);
            }
        }
    }
}

/// Fills a centred white disc, the glyph used for photos.
fn draw_dot(img: &mut RgbaImage) {
    let white = Rgba([255, 255, 255, 255]);
    let (cx, cy, radius) = (256i64, 256i64, 92i64);
    for x in (cx - radius)..=(cx + radius) {
        for y in (cy - radius)..=(cy + radius) {
            let (dx, dy) = (x - cx, y - cy);
            if dx * dx + dy * dy <= radius * radius {
                img.put_pixel(x as u32, y as u32, white);
            }
        }
    }
}

/// Builds a unique path under the OS temp dir from pid plus a monotonic counter.
fn scratch() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("strands-thumb-{}-{n}", std::process::id()))
}

/// A temp path that removes itself (and any `.png` sibling) when dropped.
struct TempPath(PathBuf);

impl TempPath {
    /// Allocates a unique unused path and removes it on drop.
    fn new() -> TempPath {
        TempPath(scratch())
    }

    /// Writes `bytes` to a fresh unique path with `ext` and removes it on drop.
    fn write(bytes: &[u8], ext: &str) -> TempPath {
        let path = scratch().with_extension(ext);
        let _ = std::fs::write(&path, bytes);
        TempPath(path)
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("png"));
    }
}

#[cfg(test)]
mod tests {
    use super::{Thumb, render};
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;
    use std::process::{Command, Stdio};

    const PNG_MAGIC: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    fn dims(thumb: &Thumb) -> (i32, i32) {
        (thumb.width, thumb.height)
    }

    /// True when the binary can be spawned at all, i.e. it exists on PATH.
    fn command_exists(bin: &str) -> bool {
        match Command::new(bin)
            .arg("-version")
            .stdin(Stdio::null())
            .output()
        {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        }
    }

    /// A small in-memory PNG lands in the 512 box, still PNG.
    #[test]
    fn image_png_resizes_into_512_box() {
        let mut img = RgbaImage::new(4, 2);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgba([(x * 40) as u8, (y * 90) as u8, 200, 255]);
        }
        let mut src = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img)
            .write_to(&mut src, ImageFormat::Png)
            .unwrap();

        let thumb = render("image/png", src.get_ref(), "photo");
        assert_eq!(thumb.bytes[0..8], PNG_MAGIC);
        assert_eq!(thumb.content_type, "image/png");
        assert!(thumb.width == 512 || thumb.height == 512);
        assert_eq!(dims(&thumb), (512, 256));
    }

    /// A one-page PDF renders through pdftoppm, or is skipped when it is absent.
    #[test]
    fn pdf_first_page_renders_to_png() {
        if !command_exists("pdftoppm") {
            // pdftoppm is optional outside CI, so there is nothing to assert.
            return;
        }
        let thumb = render("application/pdf", &minimal_pdf(), "pdf");
        assert_eq!(thumb.bytes[0..8], PNG_MAGIC);
        assert_eq!(thumb.content_type, "image/png");
        assert!(thumb.width > 0 && thumb.height > 0);
    }

    /// A hand-written sine WAV becomes a waveform PNG, or the tile without ffmpeg.
    #[test]
    fn wav_sine_renders_to_png_or_tile() {
        let thumb = render("audio/wav", &sine_wav(), "audio");
        assert_eq!(thumb.bytes[0..8], PNG_MAGIC);
        if !command_exists("ffmpeg") {
            // ffmpeg is optional outside CI, where the tile is the fallback.
            assert_eq!(dims(&thumb), (512, 512));
        }
    }

    /// Zip magic matches no handled content type, so it falls back to a tile.
    #[test]
    fn unknown_zip_magic_falls_back_to_tile() {
        let bytes = [0x50u8, 0x4b, 0x03, 0x04];
        let thumb = render("application/zip", &bytes, "archive");
        assert_eq!(thumb.bytes[0..8], PNG_MAGIC);
        assert!(!thumb.bytes.is_empty());
        assert_eq!(dims(&thumb), (512, 512));
        assert_eq!(thumb.content_type, "image/png");
    }

    /// Empty input is always the tile, whatever the declared content type.
    #[test]
    fn empty_input_falls_back_to_tile() {
        let thumb = render("image/png", &[], "photo");
        assert_eq!(thumb.bytes[0..8], PNG_MAGIC);
        assert_eq!(dims(&thumb), (512, 512));
    }

    /// Builds a minimal one-page PDF with a correct xref so poppler accepts it.
    fn minimal_pdf() -> Vec<u8> {
        let objects = [
            "<</Type/Catalog/Pages 2 0 R>>".to_string(),
            "<</Type/Pages/Kids[3 0 R]/Count 1>>".to_string(),
            "<</Type/Page/Parent 2 0 R/MediaBox[0 0 144 144]>>".to_string(),
        ];
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj\n{}\nendobj\n", i + 1, body));
        }
        let startxref = out.len();
        out.push_str(&format!("xref\n0 {}\n", objects.len() + 1));
        out.push_str("0000000000 65535 f \n");
        for offset in &offsets {
            out.push_str(&format!("{offset:010} 00000 n \n"));
        }
        out.push_str(&format!(
            "trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{startxref}\n%%EOF\n",
            objects.len() + 1
        ));
        out.into_bytes()
    }

    /// Builds a 44-byte-header mono 16-bit PCM WAV holding a 440 Hz sine.
    fn sine_wav() -> Vec<u8> {
        let rate = 8000u32;
        let samples: Vec<i16> = (0..rate)
            .map(|i| {
                let t = i as f32 / rate as f32;
                ((t * 440.0 * std::f32::consts::TAU).sin() * (0.4 * f32::from(i16::MAX))) as i16
            })
            .collect();
        let data_len = (samples.len() * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for sample in &samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }
}
