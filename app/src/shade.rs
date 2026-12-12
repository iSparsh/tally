use rune::Color;
use rune_kit::Kit;

const SELECTED_DARK: f32 = 0.30;
const SELECTED_LIGHT: f32 = 0.24;
const TILE_DARK: f32 = 0.18;
const DROP_STRENGTH: f32 = 0.5;

fn accent(k: &Kit, amount: f32) -> Color {
    k.c.bg_base.mix(k.c.bg_accent, amount)
}

pub fn selected(k: &Kit) -> Color {
    accent(
        k,
        if k.dark {
            SELECTED_DARK
        } else {
            SELECTED_LIGHT
        },
    )
}

pub fn selected_tile(k: &Kit) -> Color {
    accent(k, if k.dark { TILE_DARK } else { SELECTED_LIGHT })
}

pub fn selected_idle(k: &Kit) -> Color {
    k.c.pressed
}

pub fn drop_target(k: &Kit) -> Color {
    accent(
        k,
        DROP_STRENGTH
            * if k.dark {
                SELECTED_DARK
            } else {
                SELECTED_LIGHT
            },
    )
}

pub fn active_row(k: &Kit) -> Color {
    selected(k)
}
