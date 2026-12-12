use rune::El;
use rune_kit::Kit;

const RIM: f32 = 1.0;

struct Light {
    top: f32,
    bottom: f32,
    drop: f32,
    drop_y: f32,
    drop_blur: f32,
}

const SURFACE_DARK: Light = Light {
    top: 0.07,
    bottom: 0.30,
    drop: 0.35,
    drop_y: 1.0,
    drop_blur: 3.0,
};
const SURFACE_LIGHT: Light = Light {
    top: 0.0,
    bottom: 0.0,
    drop: 0.10,
    drop_y: 2.0,
    drop_blur: 8.0,
};

fn light(k: &Kit) -> &'static Light {
    if k.dark {
        &SURFACE_DARK
    } else {
        &SURFACE_LIGHT
    }
}

fn rimmed(k: &Kit, e: El, top: f32, bottom: f32, inverted: bool) -> El {
    if top <= 0.0 && bottom <= 0.0 {
        return e;
    }
    let (top, bottom) = (k.light(top), k.dark_a(bottom));
    if inverted {
        e.border_gradient(RIM, bottom, top)
    } else {
        e.border_gradient(RIM, top, bottom)
    }
}

pub fn raised(k: &Kit, e: El) -> El {
    let l = light(k);
    rimmed(k, e, l.top, l.bottom, false).shadow(l.drop_y, l.drop_blur, k.dark_a(l.drop))
}

pub fn sunken(k: &Kit, e: El) -> El {
    let l = light(k);
    rimmed(k, e, l.top, l.bottom, true)
}
