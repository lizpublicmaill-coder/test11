use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectDefinition {
    pub id: String,
    pub name: String,
    pub category: String,
    pub params: Vec<EffectParam>,
    pub shader_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectParam {
    pub id: String,
    pub label: String,
    pub param_type: ParamType,
    pub default: f64,
    pub min: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ParamType {
    Scalar,
    Bool,
    Color,
    Point,
}

/// Every effect id dispatched by `compositor::apply_effect_pass_with`.
/// Keep in sync with that match and the frontend effect catalog: the
/// compositor silently no-ops unknown ids, so a missing entry here would
/// otherwise be hard to spot.
pub const BUILTIN_EFFECTS: &[&str] = &[
    // Blur & sharpness
    "gaussian_blur", "motion_blur", "radial_blur", "sharpen",
    // Colour
    "brightness_contrast", "color_balance", "levels", "curves", "lut",
    "saturation", "vibrance", "hue_rotate", "temperature", "exposure",
    "grayscale", "sepia", "invert", "posterize", "solarize", "color_phase",
    "gradient_map", "shadow_highlight",
    // Stylise
    "noise", "film_grain", "pixelate", "mosaic", "edge_detect", "emboss",
    "threshold", "dither", "halftone", "scanlines", "crt", "glitch",
    "vhs", "datamosh", "old_film",
    // Light
    "glow", "bloom", "lens_flare", "vignette",
    // Distort
    "distort", "fish_eye", "warp", "twirl", "ripple", "glass",
    "kaleidoscope", "mirror", "spherize",
    // Composite
    "chromatic_aberration", "depth_of_field", "tilt_shift", "opacity",
    "tile_repeat",
    // Keying
    "chroma_key", "luma_key",
    // Beat / Move (time-driven)
    "blink", "pulse_opacity", "strobe_flash", "beat_glow", "oscillate", "spin",
];
