use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};

use resvg::tiny_skia::{
    FillRule, FilterQuality, Mask, PathBuilder, Pixmap, PixmapPaint, Rect, Transform,
};
use resvg::usvg;
use resvg::usvg::fontdb::Database;
use rune::{Color, DragImage, Icon, Image};
use rune_kit::Kit;

const CARD: f32 = 88.0;
const PAD: f32 = 8.0;
pub const VISUAL: f32 = 48.0;
const VISUAL_TOP: f32 = 10.0;
const LABEL_SIZE: f32 = 11.0;
const LABEL_BASELINE: f32 = CARD - 12.0;
const LABEL_EM_WIDTH: f32 = 0.54;
const BADGE: f32 = 20.0;
const BADGE_TEXT: f32 = 11.0;
const BORDER: f32 = 1.0;
const STACK_MAX: usize = 2;
const FAN_STEP: f32 = 4.0;
const FAN_PIVOT: f32 = 1.8;
const MARGIN: f32 = 16.0;
const CANVAS: f32 = CARD + MARGIN * 2.0;
const FONT_FAMILIES: &str = "Inter, 'Noto Sans', 'DejaVu Sans', sans-serif";
const BUNDLED_LETTERS: std::ops::Range<char> = '\0'..'\u{500}';
const BUNDLED_PUNCTUATION: std::ops::Range<char> = '\u{2010}'..'\u{2030}';

#[derive(Clone, Copy)]
pub struct CardStyle {
    fill: Color,
    stack: Color,
    border: Color,
    text: Color,
    icon: Color,
    badge: Color,
    badge_text: Color,
    radius: f32,
    image_radius: f32,
}

impl CardStyle {
    pub fn from_kit(k: &Kit) -> Self {
        Self {
            fill: k.c.layer_01,
            stack: k.c.layer_02,
            border: k.c.border_muted,
            text: k.c.text_base,
            icon: k.c.icon_base,
            badge: k.c.bg_accent,
            badge_text: k.c.submit_fg,
            radius: k.radius.lg,
            image_radius: k.radius.sm,
        }
    }
}

pub enum Visual {
    Picture(Image),
    Icon(&'static Icon),
}

pub fn image(
    style: CardStyle,
    visual: Visual,
    name: &str,
    count: usize,
    scale: f32,
) -> Option<DragImage> {
    let scale = scale.max(1.0);
    let side = (CANVAS * scale).round() as u32;
    let mut pixmap = Pixmap::new(side, side)?;
    let icon = match &visual {
        Visual::Icon(icon) => Some(*icon),
        Visual::Picture(_) => None,
    };
    let angles = fan(count);
    let front = angles.last().copied().unwrap_or(0.0);
    render_svg(
        &mut pixmap,
        &card_svg(&style, icon, name, &angles),
        name,
        scale,
    )?;
    if let Visual::Picture(picture) = &visual {
        draw_picture(&mut pixmap, picture, style.image_radius, scale, front)?;
    }
    if count > 1 {
        render_svg(&mut pixmap, &badge_svg(&style, count, front), "", scale)?;
    }
    let png = encode(&pixmap)?;
    let mut hotspot = resvg::tiny_skia::Point::from_xy(CARD / 2.0, VISUAL_TOP + VISUAL / 2.0);
    card_transform(front).map_point(&mut hotspot);
    Some(
        DragImage::png(png)
            .size(CANVAS, CANVAS)
            .hotspot(hotspot.x, hotspot.y),
    )
}

fn encode(pixmap: &Pixmap) -> Option<Vec<u8>> {
    let mut rgba = pixmap.data().to_vec();
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3] as u16;
        if a > 0 && a < 255 {
            for c in &mut px[..3] {
                *c = ((*c as u16 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, pixmap.width(), pixmap.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fastest);
    encoder.set_filter(png::Filter::NoFilter);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&rgba).ok()?;
    writer.finish().ok()?;
    Some(out)
}

fn fan(count: usize) -> Vec<f32> {
    let cards = 1 + count.saturating_sub(1).min(STACK_MAX);
    let middle = (cards - 1) as f32 / 2.0;
    (0..cards).map(|i| FAN_STEP * (i as f32 - middle)).collect()
}

fn card_transform(angle: f32) -> Transform {
    Transform::from_translate(MARGIN, MARGIN).pre_concat(Transform::from_rotate_at(
        angle,
        CARD / 2.0,
        CARD * FAN_PIVOT,
    ))
}

fn card_group(angle: f32) -> String {
    let t = card_transform(angle);
    format!(
        r#"<g transform="matrix({} {} {} {} {} {})">"#,
        t.sx, t.ky, t.kx, t.sy, t.tx, t.ty
    )
}

fn render_svg(pixmap: &mut Pixmap, svg: &str, text: &str, scale: f32) -> Option<()> {
    let options = usvg::Options {
        fontdb: fonts_for(text),
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_str(svg, &options).ok()?;
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(())
}

fn bundled(text: &str) -> bool {
    text.chars()
        .all(|c| BUNDLED_LETTERS.contains(&c) || BUNDLED_PUNCTUATION.contains(&c))
}

fn bundled_fonts() -> Database {
    let mut db = Database::new();
    for &font in rune_theme_opencode::FONTS {
        db.load_font_source(usvg::fontdb::Source::Binary(Arc::new(font)));
    }
    db
}

fn fonts_for(text: &str) -> Arc<Database> {
    static BUNDLED: LazyLock<Arc<Database>> = LazyLock::new(|| Arc::new(bundled_fonts()));
    static INSTALLED: LazyLock<Arc<Database>> = LazyLock::new(|| {
        let mut db = bundled_fonts();
        db.load_system_fonts();
        Arc::new(db)
    });
    if bundled(text) {
        BUNDLED.clone()
    } else {
        INSTALLED.clone()
    }
}

pub fn prepare(name: &str) {
    if !bundled(name) {
        let name = name.to_owned();
        std::thread::spawn(move || drop(fonts_for(&name)));
    }
}

fn open_svg() -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{CANVAS}" height="{CANVAS}" viewBox="0 0 {CANVAS} {CANVAS}">"#
    )
}

fn card_rect(style: &CardStyle, fill: Color) -> String {
    let inset = BORDER / 2.0;
    format!(
        r#"<rect x="{inset}" y="{inset}" width="{w}" height="{w}" rx="{r}" fill="{fill}" stroke="{stroke}" stroke-width="{BORDER}"/>"#,
        w = CARD - BORDER,
        r = style.radius,
        fill = css(fill),
        stroke = css(style.border),
    )
}

fn card_svg(style: &CardStyle, icon: Option<&Icon>, name: &str, angles: &[f32]) -> String {
    let mut svg = open_svg();
    let Some((&front, behind)) = angles.split_last() else {
        return svg + "</svg>";
    };
    for &angle in behind {
        svg.push_str(&card_group(angle));
        svg.push_str(&card_rect(style, style.stack));
        svg.push_str("</g>");
    }
    svg.push_str(&card_group(front));
    svg.push_str(&card_rect(style, style.fill));
    if let Some(icon) = icon {
        let x = (CARD - VISUAL) / 2.0;
        let _ = write!(
            svg,
            r#"<g style="color:{color}" color="{color}" fill="{color}"><svg x="{x}" y="{VISUAL_TOP}" width="{VISUAL}" height="{VISUAL}" {view}>{body}</svg></g>"#,
            color = css(style.icon),
            view = icon_view_box(icon),
            body = icon_body(icon),
        );
    }
    let _ = write!(
        svg,
        r#"<text x="{center}" y="{LABEL_BASELINE}" text-anchor="middle" font-family="{FONT_FAMILIES}" font-size="{LABEL_SIZE}" fill="{fill}">{label}</text>"#,
        center = CARD / 2.0,
        fill = css(style.text),
        label = escape(&shorten(name, label_chars())),
    );
    svg.push_str("</g></svg>");
    svg
}

fn badge_svg(style: &CardStyle, count: usize, angle: f32) -> String {
    let label = if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    };
    let width = BADGE.max(BADGE_TEXT * LABEL_EM_WIDTH * label.len() as f32 + PAD);
    let x = CARD - PAD / 2.0 - width;
    let y = PAD / 2.0;
    format!(
        r#"{open}{group}<rect x="{x}" y="{y}" width="{width}" height="{BADGE}" rx="{r}" fill="{fill}"/><text x="{cx}" y="{baseline}" text-anchor="middle" font-family="{FONT_FAMILIES}" font-size="{BADGE_TEXT}" font-weight="600" fill="{text}">{label}</text></g></svg>"#,
        open = open_svg(),
        group = card_group(angle),
        r = BADGE / 2.0,
        fill = css(style.badge),
        cx = x + width / 2.0,
        baseline = y + BADGE / 2.0 + BADGE_TEXT * 0.36,
        text = css(style.badge_text),
    )
}

fn draw_picture(
    pixmap: &mut Pixmap,
    picture: &Image,
    radius: f32,
    scale: f32,
    angle: f32,
) -> Option<()> {
    let (width, height, mut rgba) = picture.pixels().to_rgba()?;
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3] as u16;
        for c in &mut px[..3] {
            *c = ((*c as u16 * a + 127) / 255) as u8;
        }
    }
    let source = Pixmap::from_vec(rgba, resvg::tiny_skia::IntSize::from_wh(width, height)?)?;
    let fit = (VISUAL / width as f32).min(VISUAL / height as f32);
    let (w, h) = (width as f32 * fit, height as f32 * fit);
    let x = (CARD - w) / 2.0;
    let y = VISUAL_TOP + (VISUAL - h) / 2.0;
    let place = Transform::from_scale(scale, scale).pre_concat(card_transform(angle));
    let mut mask = Mask::new(pixmap.width(), pixmap.height())?;
    let clip = rounded_rect(x, y, w, h, radius)?;
    mask.fill_path(&clip, FillRule::Winding, true, place);
    let paint = PixmapPaint {
        quality: FilterQuality::Bicubic,
        ..PixmapPaint::default()
    };
    let transform = place.pre_translate(x, y).pre_scale(fit, fit);
    pixmap.draw_pixmap(0, 0, source.as_ref(), &paint, transform, Some(&mask));
    Some(())
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<resvg::tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0);
    if r <= 0.0 {
        return Some(PathBuilder::from_rect(Rect::from_xywh(x, y, w, h)?));
    }
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn icon_view_box(icon: &Icon) -> String {
    match icon.view_box() {
        Some([x, y, w, h]) => format!(r#"viewBox="{x} {y} {w} {h}""#),
        None => format!(r#"viewBox="0 0 {v} {v}""#, v = icon.view),
    }
}

fn icon_body(icon: &Icon) -> &str {
    let body = icon.body.trim();
    if !body.starts_with("<svg") {
        return body;
    }
    let start = body.find('>').map_or(0, |i| i + 1);
    let end = body.rfind("</svg>").unwrap_or(body.len());
    &body[start..end.max(start)]
}

fn label_chars() -> usize {
    ((CARD - PAD * 2.0) / (LABEL_SIZE * LABEL_EM_WIDTH)).floor() as usize
}

fn shorten(name: &str, max: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max {
        return name.to_string();
    }
    let keep = max.saturating_sub(1);
    let extension = name
        .rfind('.')
        .filter(|&i| i > 0)
        .map_or(0, |i| name[i..].chars().count());
    let tail = (keep / 2).max(extension + 2).min(keep.saturating_sub(2));
    let head = keep - tail;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(&chars[chars.len() - tail..]);
    out
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn css(c: Color) -> String {
    let to = |v: f32| (rune::color::srgb_encode(v.clamp(0.0, 1.0)) * 255.0).round() as u8;
    format!(
        "rgba({},{},{},{})",
        to(c.r),
        to(c.g),
        to(c.b),
        c.a.clamp(0.0, 1.0)
    )
}
