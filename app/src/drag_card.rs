use rune::{
    Align, Color, Cx, DragImage, El, Env, Icon, Image, Runtime, SurfaceFit, TextStyle, el, row,
    text,
};
use rune_kit::Kit;

const CARD: f32 = 88.0;
const PAD: f32 = 8.0;
pub const VISUAL: f32 = 48.0;
const VISUAL_TOP: f32 = 10.0;
const LABEL_TOP: f32 = 64.0;
const BADGE: f32 = 20.0;
const BADGE_MOST: usize = 99;
const BORDER: f32 = 1.0;
const STACK_MAX: usize = 2;
const FAN_STEP: f32 = 4.0;
const PIVOT: (f32, f32) = (CARD * 0.5, CARD * 1.8);
const MARGIN: f32 = 16.0;
const CANVAS: f32 = CARD + MARGIN * 2.0;
const OVERSAMPLE: f32 = 2.0;
const CHANNEL: f32 = 255.0;
const FACE: &str = "face";
const SHEET: &str = "sheet";

#[derive(Clone, Copy)]
pub struct CardStyle {
    fill: Color,
    stack: Color,
    border: Color,
    text: Color,
    label: TextStyle,
    count: TextStyle,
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
            label: k.ty.text_xsmall,
            count: k.ty.text_xsmall_medium,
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

struct Card {
    style: CardStyle,
    visual: Visual,
    name: String,
    count: usize,
}

pub fn image(
    style: CardStyle,
    visual: Visual,
    name: &str,
    count: usize,
    scale: f32,
) -> Option<DragImage> {
    let card = Card {
        style,
        visual,
        name: name.to_owned(),
        count,
    };
    let scale = scale.max(1.0);
    let env = Env::new(false, scale * OVERSAMPLE);
    let mut table = Runtime::new(card, laid_out, (CARD * 2.0, CARD), env);
    let (sans, mono) = rune_theme_opencode::FAMILIES;
    table.set_font_families(sans, mono);
    table.frame(0.0);
    let angles = fan(count);
    let (front, behind) = angles.split_last()?;
    let mut canvas = Canvas::new(scale);
    if !behind.is_empty() {
        let sheet = table.capture_subtree_pixels(SHEET).ok()?.to_rgba()?;
        for angle in behind {
            canvas.lay(&sheet, *angle);
        }
    }
    let face = table.capture_subtree_pixels(FACE).ok()?.to_rgba()?;
    canvas.lay(&face, *front);
    let (x, y) = turned((CARD / 2.0, VISUAL_TOP + VISUAL / 2.0), *front);
    Some(
        canvas
            .image()?
            .size(CANVAS, CANVAS)
            .hotspot(MARGIN + x, MARGIN + y),
    )
}

struct Canvas {
    side: usize,
    scale: f32,
    pixels: Vec<[f32; 4]>,
}

impl Canvas {
    fn new(scale: f32) -> Self {
        let side = (CANVAS * scale).round() as usize;
        Self {
            side,
            scale,
            pixels: vec![[0.0; 4]; side * side],
        }
    }

    fn lay(&mut self, (width, height, rgba): &(u32, u32, Vec<u8>), angle: f32) {
        let (width, height) = (*width as usize, *height as usize);
        let texels = rgba.as_chunks::<4>().0;
        let texel = |x: isize, y: isize| {
            let inside = (0..width as isize).contains(&x) && (0..height as isize).contains(&y);
            if !inside {
                return [0.0; 4];
            }
            let [r, g, b, a] = texels[y as usize * width + x as usize].map(f32::from);
            let cover = a / CHANNEL;
            [r * cover, g * cover, b * cover, a]
        };
        let finer = self.scale * OVERSAMPLE;
        for (at, under) in self.pixels.iter_mut().enumerate() {
            let place = |i: usize| (i as f32 + 0.5) / self.scale - MARGIN;
            let (x, y) = turned((place(at % self.side), place(at / self.side)), -angle);
            let (x, y) = (x * finer - 0.5, y * finer - 0.5);
            let (left, top) = (x.floor(), y.floor());
            let (dx, dy) = (x - left, y - top);
            let (left, top) = (left as isize, top as isize);
            let corners = [
                (texel(left, top), (1.0 - dx) * (1.0 - dy)),
                (texel(left + 1, top), dx * (1.0 - dy)),
                (texel(left, top + 1), (1.0 - dx) * dy),
                (texel(left + 1, top + 1), dx * dy),
            ];
            let over: [f32; 4] =
                std::array::from_fn(|c| corners.iter().map(|(px, share)| px[c] * share).sum());
            let shows = 1.0 - over[3] / CHANNEL;
            *under = std::array::from_fn(|c| over[c] + under[c] * shows);
        }
    }

    fn image(self) -> Option<DragImage> {
        let rgba: Vec<u8> = self
            .pixels
            .into_iter()
            .flat_map(|[r, g, b, a]| {
                let whole = if a > 0.0 { CHANNEL / a } else { 0.0 };
                [r * whole, g * whole, b * whole, a].map(|c| c.round() as u8)
            })
            .collect();
        DragImage::rgba(self.side as u32, self.side as u32, &rgba)
    }
}

fn fan(count: usize) -> Vec<f32> {
    let cards = 1 + count.saturating_sub(1).min(STACK_MAX);
    let middle = (cards - 1) as f32 / 2.0;
    (0..cards)
        .map(|i| (FAN_STEP * (i as f32 - middle)).to_radians())
        .collect()
}

fn turned((x, y): (f32, f32), angle: f32) -> (f32, f32) {
    let (sin, cos) = angle.sin_cos();
    let (x, y) = (x - PIVOT.0, y - PIVOT.1);
    (PIVOT.0 + x * cos - y * sin, PIVOT.1 + x * sin + y * cos)
}

fn laid_out(card: &Card, _: &mut Cx<Card>) -> El {
    row()
        .child(face(card).key(FACE))
        .child(sheet(&card.style, card.style.stack).key(SHEET))
}

fn sheet(style: &CardStyle, fill: Color) -> El {
    el().size(CARD, CARD)
        .radius(style.radius)
        .fill(fill)
        .border(BORDER, style.border)
}

fn face(card: &Card) -> El {
    let style = &card.style;
    let visual = match &card.visual {
        Visual::Picture(picture) => {
            let [w, h] = picture.intrinsic_size().unwrap_or([1.0; 2]);
            let fit = VISUAL / w.max(h).max(1.0);
            el().size(VISUAL, VISUAL).center().child(
                el().size(w * fit, h * fit)
                    .clip_rounded(style.image_radius)
                    .pixels_fit(picture.pixels(), SurfaceFit::Fit),
            )
        }
        Visual::Icon(icon) => rune::icon(*icon, VISUAL).color(style.icon),
    };
    let label = text(card.name.clone())
        .font(style.label)
        .color(style.text)
        .align(Align::Center)
        .w(CARD - PAD * 2.0)
        .max_lines(1)
        .elide_middle();
    let sheet = sheet(style, style.fill)
        .child(visual.absolute((CARD - VISUAL) / 2.0, VISUAL_TOP))
        .child(label.absolute(PAD, LABEL_TOP));
    if card.count < 2 {
        return sheet;
    }
    let corner = Some(PAD / 2.0);
    sheet.child(badge(style, card.count).pin(None, corner, corner, None))
}

fn badge(style: &CardStyle, count: usize) -> El {
    let label = if count > BADGE_MOST {
        format!("{BADGE_MOST}+")
    } else {
        count.to_string()
    };
    el().h(BADGE)
        .min_w(BADGE)
        .px(PAD / 2.0)
        .center()
        .radius(BADGE / 2.0)
        .fill(style.badge)
        .child(text(label).font(style.count).color(style.badge_text))
}
