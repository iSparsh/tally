use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use tally_core::thumbnails::{IMAGE_MAX_ALLOC, IMAGE_MAX_PIXELS, IMAGE_MAX_SIDE};
use tally_core::worker::{ANIMATION_MAX_BYTES, ANIMATION_MAX_FRAMES, Rgba, decode_builtin};

const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];
const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
const GIF_MAGIC: &[u8] = b"GIF8";
const RIFF_MAGIC: &[u8] = b"RIFF";
const WEBP_MAGIC: &[u8] = b"WEBP";
const WEBP_ANIMATION: &[u8] = b"ANIM";
const APNG_CONTROL: &[u8] = b"acTL";
const PNG_DATA: &[u8] = b"IDAT";
const PNG_END: &[u8] = b"IEND";
const PNG_FRAME_CONTROL: &[u8] = b"fcTL";
const PNG_CHUNK_HEADER: usize = 8;
const PNG_CHUNK_OVERHEAD: usize = 12;
const GIF_HEADER_BYTES: usize = 13;
const GIF_EXTENSION: u8 = 0x21;
const GIF_IMAGE: u8 = 0x2c;
const GIF_TRAILER: u8 = 0x3b;
const GIF_PACKED_TABLE: u8 = 0x80;
const GIF_TABLE_SIZE_MASK: u8 = 0x07;
const WEBP_HEADER_BYTES: usize = 12;
const WEBP_FRAME: &[u8] = b"ANMF";
const WEBP_HEADER_SCAN: usize = 256;
const PLAIN_CODEC_MAGIC: &[&[u8]] = &[
    b"II*\0",
    b"MM\0*",
    b"II+\0",
    b"MM\0+",
    b"qoif",
    b"#?RADIANCE",
    b"#?RGBE",
];
const SVG_FALLBACK_FONT: &str = "Inter";
const BOM: char = '\u{feff}';
const STREAM_OVER: u64 = 64 << 20;
const MIN_DELAY_MS: u32 = 20;
const MS_PER_SECOND: f64 = 1000.0;
const LOOP_FOREVER: u32 = 0;
const STILL_KEY_TAG: [u8; 8] = *b"tlystill";
const ANIMATED_KEY_TAG: [u8; 8] = *b"tlyanimg";

static NEXT_IMAGE_KEY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn unique_image_key(tag: [u8; 8]) -> rune::ImageId {
    let mut key = [0u8; 32];
    key[..8].copy_from_slice(&tag);
    let id = NEXT_IMAGE_KEY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    key[8..16].copy_from_slice(&id.to_le_bytes());
    key
}

#[derive(Debug)]
pub enum Shown {
    Still(Rgba),
    Animated(Vec<u8>),
}

impl Shown {
    pub fn image(self, images: &rune::ImageCache) -> rune::Image {
        match self {
            Self::Still(rgba) => images.rgba_keyed(
                unique_image_key(STILL_KEY_TAG),
                rgba.width,
                rgba.height,
                rgba.pixels,
            ),
            Self::Animated(apng) => images.load_keyed_with_limits(
                unique_image_key(ANIMATED_KEY_TAG),
                apng,
                motion_limits(),
            ),
        }
    }
}

fn still_limits() -> rune::ImageLimits {
    rune::ImageLimits::new()
        .with_max_source_side(IMAGE_MAX_SIDE)
        .with_max_source_pixels(IMAGE_MAX_PIXELS)
        .with_max_source_alloc(IMAGE_MAX_ALLOC)
        .with_first_frame_only(true)
        .with_mips(false)
}

fn motion_limits() -> rune::ImageLimits {
    rune::ImageLimits::new()
        .with_max_alloc(IMAGE_MAX_ALLOC)
        .with_stream_animations_over(STREAM_OVER)
}

fn decode_motion_limits() -> rune::ImageLimits {
    rune::ImageLimits::new()
        .with_max_alloc(IMAGE_MAX_ALLOC)
        .with_stream_animations_over(u64::MAX)
        .with_mips(false)
}

fn skip_gif_sub_blocks(bytes: &[u8], mut pos: usize) -> usize {
    while let Some(&len) = bytes.get(pos) {
        pos += 1;
        if len == 0 {
            return pos;
        }
        pos = pos.saturating_add(usize::from(len));
        if pos >= bytes.len() {
            return bytes.len();
        }
    }
    bytes.len()
}

fn scan_gif_frame_count(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < GIF_HEADER_BYTES {
        return None;
    }
    let packed = bytes[10];
    let mut pos = GIF_HEADER_BYTES;
    if packed & GIF_PACKED_TABLE != 0 {
        let gct_len = 3usize << ((packed & GIF_TABLE_SIZE_MASK) + 1);
        pos = pos.checked_add(gct_len)?;
        if pos > bytes.len() {
            return None;
        }
    }
    let mut count = 0usize;
    while pos < bytes.len() {
        match bytes[pos] {
            GIF_TRAILER => break,
            GIF_EXTENSION => {
                let Some(next) = pos.checked_add(2).filter(|&p| p <= bytes.len()) else {
                    break;
                };
                pos = skip_gif_sub_blocks(bytes, next);
            }
            GIF_IMAGE => {
                let Some(mut next) = pos.checked_add(10).filter(|&p| p <= bytes.len()) else {
                    break;
                };
                let img_packed = bytes[pos + 9];
                if img_packed & GIF_PACKED_TABLE != 0 {
                    let lct_len = 3usize << ((img_packed & GIF_TABLE_SIZE_MASK) + 1);
                    let Some(after) = next.checked_add(lct_len).filter(|&p| p < bytes.len()) else {
                        break;
                    };
                    next = after;
                }
                if next >= bytes.len() {
                    break;
                }
                pos = skip_gif_sub_blocks(bytes, next + 1);
                count += 1;
            }
            0x00 => pos += 1,
            _ => break,
        }
    }
    Some(count)
}

fn scan_webp_frame_count(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < WEBP_HEADER_BYTES {
        return None;
    }
    let mut pos = WEBP_HEADER_BYTES;
    let mut count = 0usize;
    while let Some(header) = pos.checked_add(8).and_then(|end| bytes.get(pos..end)) {
        let len = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
        let data_start = pos + 8;
        let Some(data_end) = data_start
            .checked_add(len)
            .filter(|&end| end <= bytes.len())
        else {
            break;
        };
        if &header[..4] == WEBP_FRAME && len >= 16 {
            count += 1;
        }
        let Some(next) = data_end.checked_add(len & 1) else {
            break;
        };
        pos = next;
    }
    Some(count)
}

fn scan_apng_frame_count(bytes: &[u8]) -> Option<usize> {
    if !bytes.starts_with(PNG_MAGIC) {
        return None;
    }
    let mut pos = PNG_MAGIC.len();
    let mut count = 0usize;
    while let Some(header) = pos
        .checked_add(PNG_CHUNK_HEADER)
        .and_then(|end| bytes.get(pos..end))
    {
        let len = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let kind = &header[4..8];
        let Some(next) = pos
            .checked_add(PNG_CHUNK_OVERHEAD)
            .and_then(|base| base.checked_add(len))
            .filter(|&end| end <= bytes.len())
        else {
            break;
        };
        if kind == PNG_FRAME_CONTROL && len == 26 {
            count += 1;
        } else if kind == PNG_END {
            break;
        }
        pos = next;
    }
    Some(count)
}

fn scan_frame_count(bytes: &[u8]) -> Option<usize> {
    if bytes.starts_with(GIF_MAGIC) {
        scan_gif_frame_count(bytes)
    } else if bytes.starts_with(RIFF_MAGIC) && bytes.get(8..12) == Some(WEBP_MAGIC) {
        scan_webp_frame_count(bytes)
    } else if bytes.starts_with(PNG_MAGIC) {
        scan_apng_frame_count(bytes)
    } else {
        None
    }
}

fn target_animation_side(bytes: &[u8], max_px: u32, limits: rune::ImageLimits) -> Option<u32> {
    let info = rune::image::probe_raster(bytes, limits).ok()?;
    let [width, height] = info.upright_size.unwrap_or(info.encoded_size);
    let frames = scan_frame_count(bytes)?;
    if frames <= 1 {
        return None;
    }
    let (w, h) = frame_size(width, height, max_px, frames);
    Some(w.max(h))
}

fn find(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    bytes.windows(needle.len()).position(|w| w == needle)
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    bytes.starts_with(GZIP_MAGIC)
        || String::from_utf8_lossy(&bytes[..bytes.len().min(64)])
            .trim_start_matches(BOM)
            .trim_start()
            .starts_with('<')
}

fn png_has_animation(bytes: &[u8]) -> bool {
    let mut at = PNG_MAGIC.len();
    while let Some(header) = bytes.get(at..at + PNG_CHUNK_HEADER) {
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let kind = &header[4..8];
        if kind == APNG_CONTROL {
            return true;
        }
        if kind == PNG_DATA || kind == PNG_END {
            return false;
        }
        let Some(next) = at
            .checked_add(PNG_CHUNK_OVERHEAD)
            .and_then(|base| base.checked_add(len))
        else {
            return false;
        };
        at = next;
    }
    false
}

fn may_move(bytes: &[u8]) -> bool {
    if bytes.starts_with(GIF_MAGIC) {
        return true;
    }
    if bytes.starts_with(RIFF_MAGIC) && bytes.get(8..12) == Some(WEBP_MAGIC) {
        return find(&bytes[..bytes.len().min(WEBP_HEADER_SCAN)], WEBP_ANIMATION).is_some();
    }
    bytes.starts_with(PNG_MAGIC) && png_has_animation(bytes)
}

fn needs_image_crate(bytes: &[u8]) -> bool {
    PLAIN_CODEC_MAGIC
        .iter()
        .any(|magic| bytes.starts_with(magic))
}

fn draw_svg(bytes: &[u8], max_px: u32) -> Result<Rgba> {
    rune::ImageCache::seed_default_svg_fonts_if_unset(
        rune_theme_opencode::FONTS,
        SVG_FALLBACK_FONT,
    );
    let (width, height, pixels) =
        rune::image::svg_rgba(bytes, max_px).map_err(|e| anyhow!("{e}"))?;
    Rgba::new(width, height, pixels, max_px)
}

pub fn decode(bytes: &[u8], max_px: u32, animate: bool) -> Result<Rgba> {
    if needs_image_crate(bytes) {
        return decode_builtin(bytes, max_px, animate);
    }
    if looks_like_svg(bytes) {
        return draw_svg(bytes, max_px);
    }
    if animate
        && may_move(bytes)
        && let Ok(Some(moving)) = decode_motion(bytes, max_px)
    {
        return Ok(moving);
    }
    let cache = rune::ImageCache::new(Arc::new(|| {}));
    let image = cache.load_scaled_with_limits(bytes.to_vec(), max_px as f32, 1.0, still_limits());
    if let Err(error) = image.wait() {
        return decode_builtin(bytes, max_px, animate).map_err(|_| anyhow!("{error}"));
    }
    let (width, height, pixels) = image.to_rgba().context("decoding the image")?;
    Rgba::new(width, height, pixels, max_px)
}

fn frame_size(width: u32, height: u32, max_px: u32, frames: usize) -> (u32, u32) {
    let (w, h) = rune::image::scaled_dimensions(width, height, max_px);
    let budget = (ANIMATION_MAX_BYTES / frames) as f64;
    let bytes = f64::from(w) * f64::from(h) * 4.0;
    if bytes <= budget {
        return (w, h);
    }
    let scale = (budget / bytes).sqrt();
    let shrink = |side: u32| ((f64::from(side) * scale).floor() as u32).max(1);
    (shrink(w), shrink(h))
}

fn decode_motion(bytes: &[u8], max_px: u32) -> Result<Option<Rgba>> {
    let limits = decode_motion_limits();
    let cache = rune::ImageCache::new(Arc::new(|| {}));
    let image = match target_animation_side(bytes, max_px, limits) {
        Some(side) => cache.load_scaled_with_limits(bytes.to_vec(), side as f32, 1.0, limits),
        None => cache.load_with_limits(bytes.to_vec(), limits),
    };
    image.wait().map_err(|e| anyhow!("{e}"))?;
    let Some(ends) = image.frame_ends().filter(|ends| ends.len() > 1) else {
        return Ok(None);
    };
    let ends: Vec<f64> = ends.iter().copied().take(ANIMATION_MAX_FRAMES).collect();
    let [width, height] = image.size().context("decoding the image")?;
    let (w, h) = frame_size(width, height, max_px, ends.len());
    let mut pixels = Vec::with_capacity(w as usize * h as usize * 4 * ends.len());
    for index in 0..ends.len() {
        let frame = image.frame_rgba(index).context("decoding a frame")?;
        let rgba = if (frame.width, frame.height) == (w, h) {
            frame.rgba
        } else {
            rune::image::downsample_rgba(frame.width, frame.height, &frame.rgba, w, h)
                .map_err(|e| anyhow!("{e}"))?
        };
        pixels.extend_from_slice(&rgba);
    }
    let mut start = 0.0;
    let delays = ends
        .iter()
        .map(|end| {
            let delay = ((end - start) * MS_PER_SECOND).round() as u32;
            start = *end;
            delay.max(MIN_DELAY_MS)
        })
        .collect();
    Rgba::animated(w, h, pixels, delays, max_px).map(Some)
}

pub fn apng(rgba: &Rgba) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, rgba.width, rgba.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fastest);
    encoder.set_animated(rgba.frame_count() as u32, LOOP_FOREVER)?;
    let mut writer = encoder.write_header()?;
    for (index, delay) in rgba.delays_ms.iter().enumerate() {
        let delay = u16::try_from(*delay).unwrap_or(u16::MAX);
        writer.set_frame_delay(delay, MS_PER_SECOND as u16)?;
        writer.write_image_data(rgba.frame(index))?;
    }
    writer.finish()?;
    Ok(out)
}

pub fn shown(rgba: Rgba) -> Result<Shown> {
    if rgba.frame_count() > 1 {
        return Ok(Shown::Animated(apng(&rgba)?));
    }
    Ok(Shown::Still(rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gif(frames: &[[u8; 4]], side: u16) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut out);
            encoder
                .set_repeat(image::codecs::gif::Repeat::Infinite)
                .unwrap();
            let frames = frames.iter().map(|color| {
                let buffer = image::RgbaImage::from_pixel(
                    u32::from(side),
                    u32::from(side),
                    image::Rgba(*color),
                );
                image::Frame::from_parts(buffer, 0, 0, image::Delay::from_numer_denom_ms(80, 1))
            });
            encoder.encode_frames(frames).unwrap();
        }
        out
    }

    #[test]
    fn animations_keep_every_frame_and_its_timing() {
        let bytes = gif(&[[255, 0, 0, 255], [0, 0, 255, 255], [0, 255, 0, 255]], 64);
        let moving = decode(&bytes, 32, true).unwrap();
        assert_eq!((moving.width, moving.height), (32, 32));
        assert_eq!(moving.delays_ms, [80, 80, 80]);
        assert_eq!(&moving.frame(1)[..4], &[0, 0, 255, 255]);
        let still = decode(&bytes, 32, false).unwrap();
        assert_eq!(still.frame_count(), 1);
    }

    #[test]
    fn long_animations_shrink_to_fit_the_budget() {
        let (w, h) = frame_size(4000, 2000, 3200, ANIMATION_MAX_FRAMES);
        assert!(
            u64::from(w) * u64::from(h) * 4 * ANIMATION_MAX_FRAMES as u64
                <= ANIMATION_MAX_BYTES as u64
        );
        assert_eq!(w / h, 2);
    }

    #[test]
    fn replayed_frames_play_back_as_an_animation() {
        let bytes = gif(&[[255, 0, 0, 255], [0, 0, 255, 255]], 16);
        let Shown::Animated(apng) = shown(decode(&bytes, 16, true).unwrap()).unwrap() else {
            panic!("expected an animation");
        };
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let image = cache.load_with_limits(apng, motion_limits());
        image.wait().unwrap();
        assert_eq!(image.frame_count(), 2);
        assert_eq!(image.frame_ends().unwrap(), [0.08, 0.16]);
    }

    #[test]
    fn words_in_drawings_are_drawn() {
        let svg = |family: &str| {
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="40"><text x="4" y="30" font-size="28" font-family="{family}" fill="#000">Hello</text></svg>"##
            )
        };
        for family in ["sans-serif", "Arial", "No Such Face", "monospace"] {
            let drawn = decode(svg(family).as_bytes(), 120, false).unwrap();
            let inked = drawn.pixels.chunks(4).filter(|px| px[3] > 128).count();
            assert!(inked > 100, "{family}: {inked}");
        }
    }

    #[test]
    fn png_motion_check_walks_chunks_only_before_image_data() {
        let chunk = |kind: &[u8; 4], data: &[u8]| {
            let mut out = Vec::with_capacity(12 + data.len());
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&0u32.to_be_bytes());
            out
        };
        let mut fake_text = PNG_MAGIC.to_vec();
        fake_text.extend_from_slice(&chunk(b"IHDR", &[0; 13]));
        fake_text.extend_from_slice(&chunk(b"tEXt", b"acTL"));
        fake_text.extend_from_slice(&chunk(b"IDAT", b"data"));
        assert!(!may_move(&fake_text));

        let mut after_idat = PNG_MAGIC.to_vec();
        after_idat.extend_from_slice(&chunk(b"IHDR", &[0; 13]));
        after_idat.extend_from_slice(&chunk(b"IDAT", b"data"));
        after_idat.extend_from_slice(&chunk(b"acTL", &[0; 8]));
        assert!(!may_move(&after_idat));

        let mut animated = PNG_MAGIC.to_vec();
        animated.extend_from_slice(&chunk(b"IHDR", &[0; 13]));
        animated.extend_from_slice(&chunk(b"acTL", &[0; 8]));
        animated.extend_from_slice(&chunk(b"IDAT", b"data"));
        assert!(may_move(&animated));

        let mut overflow = PNG_MAGIC.to_vec();
        overflow.extend_from_slice(&u32::MAX.to_be_bytes());
        overflow.extend_from_slice(b"IHDR");
        assert!(!may_move(&overflow));
    }

    #[test]
    fn animations_above_stream_threshold_keep_every_frame_and_dimensions() {
        let colors: Vec<[u8; 4]> = (0..60u8)
            .map(|i| {
                [
                    i.wrapping_mul(4),
                    255 - i.wrapping_mul(3),
                    i.wrapping_mul(7),
                    255,
                ]
            })
            .collect();
        let mut out = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut out);
            encoder
                .set_repeat(image::codecs::gif::Repeat::Infinite)
                .unwrap();
            let frames = colors.iter().map(|color| {
                let buffer = image::RgbaImage::from_pixel(640, 480, image::Rgba(*color));
                image::Frame::from_parts(buffer, 0, 0, image::Delay::from_numer_denom_ms(50, 1))
            });
            encoder.encode_frames(frames).unwrap();
        }
        assert_eq!(scan_frame_count(&out), Some(60));
        let moving = decode(&out, 2400, true).unwrap();
        assert_eq!((moving.width, moving.height), (640, 480));
        assert_eq!(moving.frame_count(), 60);
        assert_eq!(moving.delays_ms, vec![50; 60]);
    }

    #[test]
    fn oversized_and_corrupt_animations_are_rejected_cleanly() {
        assert!(decode(b"GIF89a", 64, true).is_err());
        assert!(decode(b"GIF89a\x01\x00\x01\x00\x00\x00\x00\x2c", 64, true).is_err());
        assert_eq!(scan_frame_count(b"GIF89a\x01\x00\x01\x00\x80"), None);
        assert_eq!(
            scan_frame_count(b"GIF89a\x01\x00\x01\x00\x00\x00\x00\x21"),
            Some(0)
        );
        assert_eq!(
            scan_frame_count(b"RIFF\x00\x00\x00\x00WEBP\xff\xff"),
            Some(0)
        );
        assert_eq!(scan_frame_count(PNG_MAGIC), Some(0));
        assert_eq!(scan_frame_count(b"not an image"), None);

        let mut giant_gif = b"GIF89a".to_vec();
        giant_gif.extend_from_slice(&(IMAGE_MAX_SIDE as u16).to_le_bytes());
        giant_gif.extend_from_slice(&(IMAGE_MAX_SIDE as u16).to_le_bytes());
        giant_gif.extend_from_slice(&[0x00, 0x00, 0x00, 0x3b]);
        assert!(decode(&giant_gif, 64, true).is_err());

        let (w, h) = frame_size(800, 600, 2400, 120);
        assert!(u64::from(w) * u64::from(h) * 4 * 120 <= ANIMATION_MAX_BYTES as u64);
        assert!(
            Rgba::animated(
                1024,
                1024,
                vec![0; 1024 * 1024 * 4 * 33],
                vec![50; 33],
                1024
            )
            .is_err()
        );
        assert!(
            Rgba::animated(
                1,
                1,
                vec![0; 4 * (ANIMATION_MAX_FRAMES + 1)],
                vec![50; ANIMATION_MAX_FRAMES + 1],
                1
            )
            .is_err()
        );
    }
}
