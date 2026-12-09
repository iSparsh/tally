use std::sync::Arc;

use anyhow::{Context, Result};
use tally_core::thumbnails::{IMAGE_MAX_ALLOC, IMAGE_MAX_PIXELS, IMAGE_MAX_SIDE};
use tally_core::worker::Rgba;

fn limits() -> rune::ImageLimits {
    rune::ImageLimits::new()
        .with_max_source_side(IMAGE_MAX_SIDE)
        .with_max_source_pixels(IMAGE_MAX_PIXELS)
        .with_max_source_alloc(IMAGE_MAX_ALLOC)
        .with_first_frame_only(true)
}

const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];
const BOM: char = '\u{feff}';

fn looks_like_svg(bytes: &[u8]) -> bool {
    bytes.starts_with(GZIP_MAGIC)
        || String::from_utf8_lossy(&bytes[..bytes.len().min(64)])
            .trim_start_matches(BOM)
            .trim_start()
            .starts_with('<')
}

pub fn decode(bytes: &[u8], max_px: u32) -> Result<Rgba> {
    if looks_like_svg(bytes) {
        let (width, height, pixels) =
            rune::image::svg_rgba(bytes, max_px).map_err(|e| anyhow::anyhow!("{e}"))?;
        return Rgba::new(width, height, pixels, max_px);
    }
    let cache = rune::ImageCache::new(Arc::new(|| {}));
    let image = cache.load_scaled_with_limits(bytes.to_vec(), max_px as f32, 1.0, limits());
    image.wait().map_err(|e| anyhow::anyhow!("{e}"))?;
    let (width, height, pixels) = image.to_rgba().context("decoding the image")?;
    Rgba::new(width, height, pixels, max_px)
}
