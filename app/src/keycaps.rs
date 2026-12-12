use rune::{
    Color, El, LoopSpec, Shadow, Spring, SpringPair, TextStyle, Transition, col, el, row, text,
};
use rune_kit::Kit;

const KEY_RIM: f32 = 0.5;
const KEY_GAP: f32 = 3.0;
const TRAY_PADDING: f32 = 3.0;
const LISTEN_GAP: f32 = 8.0;
const DOT: f32 = 8.0;
const PULSE: LoopSpec = LoopSpec::opacity(2.0, 0.0, 1.0, 0.45);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KeySize {
    Small,
}

impl KeySize {
    pub const fn height(self) -> f32 {
        22.0
    }

    pub const fn min_width(self) -> f32 {
        self.height()
    }

    fn skirt(self) -> f32 {
        1.5
    }

    fn travel(self) -> f32 {
        self.skirt() - KEY_RIM
    }

    fn face_radius(self, k: &Kit) -> f32 {
        k.radius.sm
    }

    pub fn legend(self, k: &Kit) -> TextStyle {
        k.ty.small.lh(14.0)
    }

    pub const fn face_padding(self) -> f32 {
        6.0
    }
}

struct KeyMaterial {
    cap_top: Color,
    cap_bottom: Color,
    face: Color,
    ink: Color,
    contact: f32,
    cast: f32,
}

impl KeyMaterial {
    fn new(k: &Kit) -> Self {
        let c = &k.c;
        if k.dark {
            Self {
                cap_top: c.layer_03.mix(c.layer_04, 0.35),
                cap_bottom: c.bg_deep,
                face: c.bg_base.mix(c.layer_01, 0.6),
                ink: c.text_base.mix(c.text_faint, 0.15),
                contact: 0.8,
                cast: 0.5,
            }
        } else {
            Self {
                cap_top: c.white,
                cap_bottom: c.layer_04.mix(c.text_faint, 0.28).mix(c.warning.fg, 0.05),
                face: c.layer_02.mix(c.warning.bg, 0.35),
                ink: c.text_base.mix(c.text_muted, 0.15),
                contact: 0.2,
                cast: 0.12,
            }
        }
    }
}

fn well(k: &Kit) -> (Color, Color, Color, f32) {
    let c = &k.c;
    if k.dark {
        (
            c.bg_deep,
            c.bg_base.mix(c.layer_01, 0.7),
            k.light(0.07),
            0.6,
        )
    } else {
        (
            c.layer_04.mix(c.layer_03, 0.35),
            c.layer_03.mix(c.layer_02, 0.6),
            k.dark_a(0.07),
            0.14,
        )
    }
}

fn press(k: &Kit, down: bool) -> Spring {
    match k.motion.press {
        Some((enter, exit)) => {
            let anim = if down { enter } else { exit };
            Spring::new(anim.curve.logical_duration(), 0.0)
        }
        None if down => k.motion.control,
        None => k.motion.overlay,
    }
}

fn roll(k: &Kit) -> Transition {
    Transition::push(rune::Edge::Bottom)
        .springs(SpringPair::new(k.motion.disclosure, k.motion.disclosure))
}

pub fn tray_radius(k: &Kit) -> f32 {
    KeySize::Small.face_radius(k) + KEY_RIM + TRAY_PADDING
}

pub fn listening(k: &Kit, key: impl Into<String>, label: &str, held: &[String]) -> El {
    let size = KeySize::Small;
    let prompt = if held.is_empty() {
        text(label.to_owned())
            .key("prompt")
            .font(size.legend(k))
            .color(k.c.text_base)
    } else {
        row()
            .key("held")
            .gap(KEY_GAP)
            .children(held.iter().map(|part| cap(k, part, size, true)))
    };
    well_row(k, key)
        .h(size.height() + 2.0 * TRAY_PADDING)
        .pl(TRAY_PADDING + size.face_padding())
        .gap(LISTEN_GAP)
        .child(
            el().key("dot")
                .size(DOT, DOT)
                .radius(DOT / 2.0)
                .fill(k.c.danger.fg)
                .looping(PULSE)
                .a11y_hidden(),
        )
        .child(prompt)
        .child(
            cap(k, "Esc", size, false)
                .key("escape")
                .label("Esc to cancel"),
        )
}

fn well_row(k: &Kit, key: impl Into<String>) -> El {
    let (top, bottom, rim, well) = well(k);
    let radius = tray_radius(k);
    row()
        .key(key)
        .padding(TRAY_PADDING)
        .gap(KEY_GAP)
        .center_y()
        .radius(radius)
        .continuous_corners()
        .clip_rounded(radius)
        .fill(bottom)
        .gradient(top, bottom)
        .border(KEY_RIM, rim)
        .box_shadow(Shadow {
            y: 1.0,
            blur: 2.5,
            color: k.dark_a(well),
            inset: true,
            ..Shadow::default()
        })
}

pub fn tray(k: &Kit, key: impl Into<String>, size: KeySize, parts: &[String]) -> El {
    let (top, bottom, rim, well) = well(k);
    let radius = size.face_radius(k) + KEY_RIM + TRAY_PADDING;
    row()
        .key(key)
        .padding(TRAY_PADDING)
        .gap(KEY_GAP)
        .center_y()
        .radius(radius)
        .continuous_corners()
        .clip_rounded(radius)
        .fill(bottom)
        .gradient(top, bottom)
        .border(KEY_RIM, rim)
        .box_shadow(Shadow {
            y: 1.0,
            blur: 2.5,
            color: k.dark_a(well),
            inset: true,
            ..Shadow::default()
        })
        .children(
            parts
                .iter()
                .map(|part| cap(k, part, size, false).transition(roll(k))),
        )
}

pub fn cap(k: &Kit, label: &str, size: KeySize, down: bool) -> El {
    let m = KeyMaterial::new(k);
    let pressed = if down { 1.0 } else { 0.0 };
    let travel = size.travel() * pressed;
    let face_height = size.height() - KEY_RIM - size.skirt();
    let cast = |y: f32, blur: f32, strength: f32| Shadow {
        y,
        blur,
        color: k.dark_a(m.cast * strength),
        ..Shadow::default()
    };
    let cap = col()
        .key("cap")
        .px(KEY_RIM)
        .pt(KEY_RIM)
        .pb(size.skirt() - travel)
        .radius(size.face_radius(k) + KEY_RIM)
        .continuous_corners()
        .fill(m.cap_bottom)
        .gradient(m.cap_top, m.cap_bottom)
        .shadow(0.5, 0.5, k.dark_a(m.contact))
        .box_shadow(cast(size.skirt(), 2.0 * size.skirt(), 1.0 - pressed))
        .box_shadow(cast(KEY_RIM, 2.0, pressed))
        .child(
            row()
                .key("face")
                .min_w(size.min_width() - 2.0 * KEY_RIM)
                .h(face_height)
                .px(size.face_padding())
                .center()
                .radius(size.face_radius(k))
                .continuous_corners()
                .fill(m.face)
                .gradient(
                    k.light(0.03 - 0.03 * pressed),
                    k.dark_a(0.02 + 0.06 * pressed),
                )
                .child(text(label).key("label").font(size.legend(k)).color(m.ink)),
        );
    col()
        .key(label)
        .h(size.height())
        .pt(travel)
        .motion(press(k, down))
        .child(cap)
}

pub fn placeholder(k: &Kit, label: &str) -> El {
    let size = KeySize::Small;
    let radius = size.face_radius(k) + KEY_RIM + TRAY_PADDING;
    let chip = row()
        .key("off")
        .h(size.height() + 2.0 * TRAY_PADDING)
        .px(TRAY_PADDING + size.face_padding())
        .center()
        .radius(radius)
        .continuous_corners()
        .fill(k.c.layer_02)
        .border(KEY_RIM, k.c.border_muted)
        .child(text(label).font(size.legend(k)).color(k.c.text_faint));
    k.elevate(chip, &k.elevation.elements)
}
