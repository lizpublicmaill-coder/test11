use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type LayerId = Uuid;
pub type EffectId = String;

fn default_volume() -> f64 {
    1.0
}

fn default_master_volume() -> f64 {
    1.0
}

/// UI default for text layers. The renderer falls back to its bundled /
/// system font when this family cannot be resolved.
pub const DEFAULT_FONT_FAMILY: &str = "Segoe UI";
/// UI default horizontal alignment for text layers.
pub const DEFAULT_TEXT_ALIGN: &str = "center";
/// UI default line-height multiplier for text layers.
pub const DEFAULT_LINE_HEIGHT: f64 = 1.2;

fn default_speed() -> f64 {
    1.0
}
/// Slowest and fastest playback speed a layer may use.
pub const MIN_SPEED: f64 = 0.1;
pub const MAX_SPEED: f64 = 8.0;

/// Clamp a requested speed into the supported range, falling back to normal
/// speed for non-finite values (e.g. a NaN that slipped in from JSON).
pub fn clamp_speed(speed: f64) -> f64 {
    if speed.is_finite() {
        speed.clamp(MIN_SPEED, MAX_SPEED)
    } else {
        1.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl std::ops::Add for Point {
    type Output = Point;
    fn add(self, other: Point) -> Point {
        Point { x: self.x + other.x, y: self.y + other.y }
    }
}

impl std::ops::Sub for Point {
    type Output = Point;
    fn sub(self, other: Point) -> Point {
        Point { x: self.x - other.x, y: self.y - other.y }
    }
}

impl std::ops::Mul<f64> for Point {
    type Output = Point;
    fn mul(self, scalar: f64) -> Point {
        Point { x: self.x * scalar, y: self.y * scalar }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EasingType {
    Linear,
    EaseInQuad, EaseOutQuad, EaseInOutQuad,
    EaseInCubic, EaseOutCubic, EaseInOutCubic,
    EaseInExpo, EaseOutExpo, EaseInOutExpo,
    EaseInBack, EaseOutBack, EaseInOutBack,
    EaseInElastic, EaseOutElastic, EaseInOutElastic,
    EaseInBounce, EaseOutBounce, EaseInOutBounce,
}

impl EasingType {
    /// Resolve an easing curve from its serialized name.
    ///
    /// Matching is case-insensitive so project files and the UI can use the
    /// historical `EaseInOutQuad` spelling. Unknown names fall back to
    /// [`EasingType::Linear`], which keeps transitions predictable.
    pub fn from_name(name: &str) -> EasingType {
        match name.trim().to_ascii_lowercase().as_str() {
            "linear" => EasingType::Linear,
            "easeinquad" => EasingType::EaseInQuad,
            "easeoutquad" => EasingType::EaseOutQuad,
            "easeinoutquad" => EasingType::EaseInOutQuad,
            "easeincubic" => EasingType::EaseInCubic,
            "easeoutcubic" => EasingType::EaseOutCubic,
            "easeinoutcubic" => EasingType::EaseInOutCubic,
            "easeinexpo" => EasingType::EaseInExpo,
            "easeoutexpo" => EasingType::EaseOutExpo,
            "easeinoutexpo" => EasingType::EaseInOutExpo,
            "easeinback" => EasingType::EaseInBack,
            "easeoutback" => EasingType::EaseOutBack,
            "easeinoutback" => EasingType::EaseInOutBack,
            "easeinelastic" => EasingType::EaseInElastic,
            "easeoutelastic" => EasingType::EaseOutElastic,
            "easeinoutelastic" => EasingType::EaseInOutElastic,
            "easeinbounce" => EasingType::EaseInBounce,
            "easeoutbounce" => EasingType::EaseOutBounce,
            "easeinoutbounce" => EasingType::EaseInOutBounce,
            _ => EasingType::Linear,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Keyframe<T> {
    pub time: f64,
    pub value: T,
    pub easing: EasingType,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LayerAnimation {
    pub position: Vec<Keyframe<Point>>,
    pub scale: Vec<Keyframe<Point>>,
    pub rotation: Vec<Keyframe<f64>>,
    pub opacity: Vec<Keyframe<f64>>,
    /// Keyframes for arbitrary scalar parameters, keyed by target string.
    ///
    /// Supported targets:
    /// - `"volume"` — the layer's audio gain.
    /// - `"effect:<effectId>:<param>"` — a project-level effect parameter
    ///   applied to this layer's composition.
    /// - `"layerEffect:<effectId>:<param>"` — a parameter of an effect that
    ///   is attached to this layer.
    ///
    /// Older projects omit the field and load with an empty map.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub params: std::collections::HashMap<String, Vec<Keyframe<f64>>>,
}

/// True when `target` names a generic animated parameter.
///
/// Built-in transform properties are handled separately; this only accepts
/// `volume` and the two effect-parameter prefixes.
pub fn is_valid_param_target(target: &str) -> bool {
    if target == "volume" {
        return true;
    }
    for prefix in ["effect:", "layerEffect:"] {
        if let Some(rest) = target.strip_prefix(prefix) {
            let mut parts = rest.splitn(2, ':');
            let id = parts.next().unwrap_or("");
            let param = parts.next().unwrap_or("");
            return !id.is_empty() && !param.is_empty() && !param.contains(':');
        }
    }
    false
}

impl LayerAnimation {
    /// Keyframes for a generic parameter target, or an empty slice.
    pub fn param_keyframes(&self, target: &str) -> &[Keyframe<f64>] {
        self.params
            .get(target)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Mutable keyframe list for a generic parameter target.
    ///
    /// The entry is created on first use, so callers can insert directly.
    pub fn param_keyframes_mut(&mut self, target: &str) -> &mut Vec<Keyframe<f64>> {
        self.params.entry(target.to_string()).or_default()
    }

    /// Sample a generic parameter at `local_time` seconds.
    ///
    /// Returns `None` when the target has no keyframes, letting callers keep
    /// their static value.
    pub fn sample_param(&self, target: &str, local_time: f64) -> Option<f64> {
        let frames = self.params.get(target)?;
        crate::animation::evaluate_keyframe(frames, local_time)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LayerType {
    Video, Image, Text, Shape, Audio, Null,
    /// A layer that renders another composition (`precomp_id`).
    Precomp,
}

/// A per-layer alpha mask.
///
/// Position and size are expressed in normalised layer-box space: `(0, 0)` is
/// the box's top-left corner and `(1, 1)` its bottom-right corner. The mask
/// inherits the layer's scale and rotation, with `rotation` adding an extra
/// rotation around the mask's own centre.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Mask {
    /// Disabled masks are ignored by the compositor.
    pub enabled: bool,
    /// `"rectangle"` or `"ellipse"`. Unknown values fall back to rectangle.
    pub kind: String,
    /// Mask centre in normalised layer-box space.
    pub x: f64,
    pub y: f64,
    /// Width/height as a fraction of the layer box.
    pub w: f64,
    pub h: f64,
    /// Extra rotation in degrees around the mask centre.
    pub rotation: f64,
    /// Soft edge width in composition pixels.
    pub feather: f64,
    /// Mask strength, `0.0..=1.0`.
    pub opacity: f64,
    /// Invert the coverage so the outside of the shape is kept.
    pub inverted: bool,
}

impl Default for Mask {
    fn default() -> Self {
        Self {
            enabled: true,
            kind: "rectangle".to_string(),
            x: 0.5,
            y: 0.5,
            w: 1.0,
            h: 1.0,
            rotation: 0.0,
            feather: 0.0,
            opacity: 1.0,
            inverted: false,
        }
    }
}

/// Shortest and longest clip transition, in seconds.
pub const MIN_TRANSITION_DURATION: f64 = 0.05;
pub const MAX_TRANSITION_DURATION: f64 = 5.0;

fn default_transition_kind() -> String {
    "fade".to_string()
}

fn default_transition_duration() -> f64 {
    0.5
}

/// A transition on one edge of a clip.
///
/// `kind` is one of `fade`, `dipToBlack`, `wipeLeft`, `wipeRight`, `wipeUp`,
/// `wipeDown`, or `iris`; unknown values render as `fade`. `easing` reuses the
/// [`EasingType`] names and defaults to linear when unset. `duration` is
/// clamped to `0.05..=min(5.0, layer.duration)` when the frame is rendered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransitionSpec {
    #[serde(default = "default_transition_kind")]
    pub kind: String,
    #[serde(default = "default_transition_duration")]
    pub duration: f64,
    #[serde(default)]
    pub easing: Option<String>,
}

impl Default for TransitionSpec {
    fn default() -> Self {
        Self {
            kind: default_transition_kind(),
            duration: default_transition_duration(),
            easing: None,
        }
    }
}

impl TransitionSpec {
    /// Transition length clamped to the supported range and the layer length.
    ///
    /// Non-finite durations fall back to the minimum so a corrupt project can
    /// never produce a NaN progress value.
    pub fn clamped_duration(&self, layer_duration: f64) -> f64 {
        let upper = if layer_duration.is_finite() {
            layer_duration.clamp(MIN_TRANSITION_DURATION, MAX_TRANSITION_DURATION)
        } else {
            MAX_TRANSITION_DURATION
        };
        if self.duration.is_finite() {
            self.duration.clamp(MIN_TRANSITION_DURATION, upper)
        } else {
            MIN_TRANSITION_DURATION
        }
    }

    /// Easing curve for this transition, defaulting to linear.
    pub fn easing_type(&self) -> EasingType {
        self.easing
            .as_deref()
            .map(EasingType::from_name)
            .unwrap_or(EasingType::Linear)
    }

    /// True when the compositor renders this spec as a plain alpha fade.
    ///
    /// Only alpha fades can dissolve between two overlapping clips: dip-to-black
    /// and the wipe/iris kinds change colour or coverage and keep their
    /// single-clip edge-effect behaviour. Unknown kinds render as `fade` in the
    /// compositor, so they count as a fade here too.
    pub fn is_fade(&self) -> bool {
        !matches!(
            self.kind.trim().to_ascii_lowercase().as_str(),
            "diptoblack" | "wipeleft" | "wiperight" | "wipeup" | "wipedown" | "iris"
        )
    }
}

/// Which edge of a clip a transition belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionEdge {
    In,
    Out,
}

/// Progress of a clip transition at `elapsed` seconds into the layer.
///
/// Returns `1.0` (the identity value) when the edge has no transition, which
/// is why layers without transitions render exactly as they did before the
/// feature existed. Within the transition window the value ramps linearly from
/// `0.0` to `1.0` for an in edge and from `1.0` to `0.0` for an out edge.
pub fn transition_progress(
    elapsed: f64,
    layer_duration: f64,
    spec: Option<&TransitionSpec>,
    edge: TransitionEdge,
) -> f64 {
    let Some(spec) = spec else {
        return 1.0;
    };
    let duration = spec.clamped_duration(layer_duration);
    let layer_duration = if layer_duration.is_finite() {
        layer_duration.max(0.0)
    } else {
        0.0
    };
    let elapsed = if elapsed.is_finite() { elapsed } else { 0.0 };
    let raw = match edge {
        TransitionEdge::In => elapsed / duration,
        TransitionEdge::Out => (layer_duration - elapsed) / duration,
    };
    raw.clamp(0.0, 1.0)
}

/// Linear clip fade envelope at `local_time` seconds into a clip of
/// `duration` seconds.
///
/// Both fades are clamped to the clip length. Outside the clip the envelope is
/// silent; inside, the gain ramps linearly from `0.0` to `1.0` over `fade_in`
/// seconds and back to `0.0` over the last `fade_out` seconds. When the two
/// ramps overlap (short clip, long fades) they multiply, which keeps the
/// envelope continuous instead of jumping at the crossing point.
pub fn fade_envelope(local_time: f64, duration: f64, fade_in: f64, fade_out: f64) -> f64 {
    let duration = if duration.is_finite() { duration.max(0.0) } else { 0.0 };
    let local_time = if local_time.is_finite() { local_time } else { 0.0 };
    if duration <= 0.0 || local_time < 0.0 || local_time > duration {
        return 0.0;
    }
    let fade_in = if fade_in.is_finite() { fade_in.clamp(0.0, duration) } else { 0.0 };
    let fade_out = if fade_out.is_finite() { fade_out.clamp(0.0, duration) } else { 0.0 };
    let rise = if fade_in > 0.0 { (local_time / fade_in).clamp(0.0, 1.0) } else { 1.0 };
    let fall = if fade_out > 0.0 {
        ((duration - local_time) / fade_out).clamp(0.0, 1.0)
    } else {
        1.0
    };
    (rise * fall).clamp(0.0, 1.0)
}

/// Stereo pan gains for `pan` in `-1.0` (hard left) `..= 1.0` (hard right).
///
/// This is a linear balance law rather than an equal-power law: the centre
/// position is `(1.0, 1.0)`, so adding a pan of `0.0` to an existing project
/// leaves its mix unchanged. Turning fully to one side keeps that side at
/// unity and fades the other side to silence, matching a stereo balance
/// control. Non-finite values fall back to centre.
pub fn pan_gains(pan: f64) -> (f64, f64) {
    let pan = if pan.is_finite() { pan.clamp(-1.0, 1.0) } else { 0.0 };
    if pan <= 0.0 {
        (1.0, 1.0 + pan)
    } else {
        (1.0 - pan, 1.0)
    }
}

/// Tolerance used when comparing timeline times, in seconds.
pub const TIMELINE_EPSILON: f64 = 1e-6;

/// Length of the overlap between two half-open timeline windows.
///
/// Non-finite inputs collapse to zero so a corrupt project can never produce a
/// NaN overlap. Touching windows (one ends exactly where the other starts) have
/// an overlap of `0.0`.
pub fn timeline_overlap(a_start: f64, a_end: f64, b_start: f64, b_end: f64) -> f64 {
    if ![a_start, a_end, b_start, b_end]
        .iter()
        .all(|value| value.is_finite())
    {
        return 0.0;
    }
    (a_end.min(b_end) - a_start.max(b_start)).max(0.0)
}

/// Alpha coverage for a cross-dissolve at `progress` of the fade edge.
///
/// The compositor multiplies the incoming (or outgoing) layer's alpha by this
/// value. When another clip is already in the backdrop, the uncovered part of
/// that clip shows through, which is exactly a linear cross-dissolve. Without a
/// partner the same ramp fades to the composition background, which is the
/// historical single-clip behaviour. Kept pure so the alpha decision can be
/// tested without a GPU; non-finite progress fades from nothing.
pub fn cross_dissolve_coverage(progress: f64) -> f64 {
    if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Layer {
    pub id: LayerId,
    pub name: String,
    pub layer_type: LayerType,
    pub enabled: bool,
    pub locked: bool,
    pub visible: bool,
    pub start_time: f64,
    pub duration: f64,
    pub animation: LayerAnimation,
    pub blend_mode: BlendMode,
    pub x: f64, pub y: f64, pub z: f64,
    pub width: f64, pub height: f64,
    pub rotation_z: f64,
    pub media_path: Option<String>,
    /// Seconds into the source media where this clip starts playing.
    #[serde(default)]
    pub media_offset: f64,
    /// Full length of the source media in seconds, when known.
    #[serde(default)]
    pub media_duration: Option<f64>,
    /// Playback gain for this layer's audio, where `1.0` is unity.
    #[serde(default = "default_volume")]
    pub volume: f64,
    /// Linear fade-in length in seconds from the clip's in point. Clamped to
    /// the clip length when the gain is evaluated. Older projects default to
    /// no fade.
    #[serde(default)]
    pub fade_in: f64,
    /// Linear fade-out length in seconds before the clip's out point. Clamped
    /// to the clip length when the gain is evaluated.
    #[serde(default)]
    pub fade_out: f64,
    /// Stereo balance, `-1.0` hard left to `1.0` hard right. `0.0` is centre
    /// and leaves both channels at unity, so older projects mix unchanged.
    #[serde(default)]
    pub pan: f64,
    /// Silences this layer's audio without changing its stored volume.
    #[serde(default)]
    pub muted: bool,
    /// Audition flag. When any layer is soloed, only soloed layers are mixed.
    #[serde(default)]
    pub solo: bool,
    /// Playback speed / time-remap factor. `1.0` is normal speed. Values are
    /// clamped to `0.1..=8.0` when read. Audio is resampled by the mixer, so
    /// changing the speed also shifts pitch (expected for this editor).
    #[serde(default = "default_speed")]
    pub speed: f64,
    pub text_content: Option<String>,
    pub font_size: Option<f64>,
    pub color: Option<String>,
    pub shape_type: Option<String>,
    pub fill: Option<String>,
    /// Font family used to rasterize text layers. `None` keeps the renderer's
    /// historical default so older projects load unchanged.
    #[serde(default)]
    pub font_family: Option<String>,
    /// Synthetic bold weight for text layers.
    #[serde(default)]
    pub bold: bool,
    /// Synthetic italic (shear) for text layers.
    #[serde(default)]
    pub italic: bool,
    /// `"left"`, `"center"`, or `"right"`. `None` keeps the legacy centred
    /// layout.
    #[serde(default)]
    pub text_align: Option<String>,
    /// Line-height multiplier relative to the font size. `None` keeps the
    /// font's natural line spacing.
    #[serde(default)]
    pub line_height: Option<f64>,
    /// Extra tracking between glyphs in composition pixels. `0.0` keeps the
    /// font's natural advance, so older projects render unchanged.
    #[serde(default)]
    pub letter_spacing: f64,
    /// When set, long lines wrap to the layer's width instead of running off
    /// frame. Defaults to off so existing titles keep their exact layout.
    #[serde(default)]
    pub text_wrap: bool,
    /// Outline colour for text. Only used when `stroke_width > 0`.
    #[serde(default)]
    pub stroke_color: Option<String>,
    /// Outline thickness in composition pixels; `0`/`None` disables it.
    #[serde(default)]
    pub stroke_width: Option<f64>,
    /// Drop-shadow colour for text.
    #[serde(default)]
    pub shadow_color: Option<String>,
    /// Drop-shadow blur radius in composition pixels.
    #[serde(default)]
    pub shadow_blur: Option<f64>,
    /// Drop-shadow offset in composition pixels.
    #[serde(default)]
    pub shadow_offset: Option<Point>,
    /// Effects that apply to this layer only. Older projects without this
    /// field load with an empty list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<ActiveEffect>,
    /// Optional alpha mask. Older projects without this field load unmasked.
    #[serde(default)]
    pub mask: Option<Mask>,
    /// Transition applied as the layer enters its timeline window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_in: Option<TransitionSpec>,
    /// Transition applied as the layer leaves its timeline window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_out: Option<TransitionSpec>,
    /// Optional grouping id. Layers sharing a value move and select together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// Optional link id shared by linked A/V partners (e.g. a video clip and
    /// its extracted audio). Unlike `group_id`, linked layers stay in lockstep
    /// when moved, trimmed or split. `None` means the layer is unlinked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_group: Option<String>,
    /// Composition rendered by a `Precomp` layer. Older projects and ordinary
    /// layers omit this field and load with `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precomp_id: Option<Uuid>,
    /// Optional colour tag (`#rrggbb`) for colour-coding clips on the timeline.
    /// The compositor ignores it; `None` keeps the layer-type palette, so older
    /// projects render and serialize unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_color: Option<String>,
}

/// Partition keyframes around `cut` (layer-local seconds).
///
/// Keys before the cut stay in the left half unchanged; keys at/after it move
/// into the right half and shift back by `cut` so both halves keep evaluating
/// against their own local time. Times are clamped to zero so a corrupt key
/// can never produce a negative local time.
fn split_keyframes<T: Clone>(keys: &[Keyframe<T>], cut: f64) -> (Vec<Keyframe<T>>, Vec<Keyframe<T>>) {
    let mut left = Vec::new();
    let mut right = Vec::new();
    for key in keys {
        let mut copy = key.clone();
        if key.time < cut {
            copy.time = copy.time.max(0.0);
            left.push(copy);
        } else {
            copy.time = (copy.time - cut).max(0.0);
            right.push(copy);
        }
    }
    (left, right)
}

impl Layer {
    pub fn new(name: &str, layer_type: LayerType) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.to_string(),
            layer_type,
            enabled: true,
            locked: false,
            visible: true,
            start_time: 0.0,
            duration: 5.0,
            animation: LayerAnimation::default(),
            blend_mode: BlendMode::Normal,
            x: 0.0,
            y: 0.0,
            z: 0.0,
            width: 1920.0,
            height: 1080.0,
            rotation_z: 0.0,
            media_path: None,
            media_offset: 0.0,
            media_duration: None,
            volume: default_volume(),
            fade_in: 0.0,
            fade_out: 0.0,
            pan: 0.0,
            muted: false,
            solo: false,
            speed: default_speed(),
            text_content: None,
            font_size: None,
            color: None,
            shape_type: None,
            fill: None,
            font_family: None,
            bold: false,
            italic: false,
            text_align: None,
            line_height: None,
            letter_spacing: 0.0,
            text_wrap: false,
            stroke_color: None,
            stroke_width: None,
            shadow_color: None,
            shadow_blur: None,
            shadow_offset: None,
            effects: Vec::new(),
            mask: None,
            transition_in: None,
            transition_out: None,
            group_id: None,
            link_group: None,
            precomp_id: None,
            label_color: None,
        }
    }

    /// Progress of the transition on `edge` at `elapsed` seconds into the clip.
    pub fn transition_progress(&self, elapsed: f64, edge: TransitionEdge) -> f64 {
        let spec = match edge {
            TransitionEdge::In => self.transition_in.as_ref(),
            TransitionEdge::Out => self.transition_out.as_ref(),
        };
        transition_progress(elapsed, self.duration, spec, edge)
    }

    /// End of this layer's timeline window (exclusive).
    pub fn timeline_end(&self) -> f64 {
        self.start_time + self.duration.max(0.0)
    }

    /// True for layer types the compositor draws as picture content.
    ///
    /// Audio and null layers are skipped: they can never be the visible
    /// backdrop of a dissolve.
    pub fn is_visual(&self) -> bool {
        matches!(
            self.layer_type,
            LayerType::Video
                | LayerType::Image
                | LayerType::Text
                | LayerType::Shape
                | LayerType::Precomp
        )
    }

    /// True when the layer participates in rendering at all.
    pub fn is_drawable(&self) -> bool {
        self.enabled && self.visible
    }

    /// Frames covered by this layer at the given fps.
    pub fn frame_span(&self, fps: f64) -> (f64, f64) {
        (self.start_time * fps, (self.start_time + self.duration) * fps)
    }

    /// Source time played by this layer at `timeline_time`.
    ///
    /// The local playhead is clamped to the layer's on-timeline window so
    /// callers never read before the source in point or past its out point.
    /// Playback speed stretches timeline time into source time, so one second
    /// of timeline consumes `speed` seconds of the source.
    pub fn source_time_at(&self, timeline_time: f64) -> f64 {
        self.source_time(timeline_time)
    }

    /// Map a timeline time into the source: `media_offset + (t - start) * speed`.
    ///
    /// `t` is clamped to the layer's window and the result is clamped to the
    /// known source length when `media_duration` is set, so a decode request can
    /// never run past the end of the file.
    pub fn source_time(&self, timeline_time: f64) -> f64 {
        let local = (timeline_time - self.start_time).clamp(0.0, self.duration.max(0.0));
        self.source_time_from_local(local)
    }

    /// Map a local offset from the layer's in point into source time.
    ///
    /// `source = media_offset + local * speed`, with `local` clamped to the
    /// layer's duration and the result clamped to the known source length.
    pub fn source_time_from_local(&self, local_seconds: f64) -> f64 {
        let local = local_seconds.clamp(0.0, self.duration.max(0.0));
        let source = self.media_offset.max(0.0) + local * self.effective_speed();
        match self.media_duration.filter(|seconds| *seconds > 0.0) {
            // Stay strictly inside the source so the decoder keeps a frame.
            Some(length) => source.min((length - 1e-6).max(0.0)),
            None => source,
        }
    }

    /// Speed clamped to the supported range.
    pub fn effective_speed(&self) -> f64 {
        clamp_speed(self.speed)
    }

    /// Source range `(in, out)` consumed by this layer.
    ///
    /// The layer occupies `duration` seconds on the timeline but consumes
    /// `duration * speed` seconds of the source. The out point is clamped to
    /// `media_duration` when it is known.
    pub fn source_span(&self) -> (f64, f64) {
        let start = self.media_offset.max(0.0);
        let mut end = start + self.duration.max(0.0) * self.effective_speed();
        if let Some(length) = self.media_duration.filter(|seconds| *seconds > 0.0) {
            end = end.min(length);
        }
        (start, end)
    }

    /// Audio gain after muting, clamped to a sane mixer range.
    pub fn effective_gain(&self) -> f64 {
        if self.muted {
            0.0
        } else {
            self.volume.clamp(0.0, 4.0)
        }
    }

    /// Effective gain at `local_time` seconds into a clip of `duration`
    /// seconds, after the volume, mute flag and fade ramps.
    ///
    /// `duration` is the clip's on-timeline length, so fades always resolve in
    /// the same time base as the mixer. Muted layers stay at `0.0`.
    pub fn effective_gain_at(&self, local_time: f64, duration: f64) -> f64 {
        self.effective_gain()
            * fade_envelope(local_time, duration, self.fade_in, self.fade_out)
    }

    /// Left/right pan gains for this layer's [`Layer::pan`].
    pub fn pan_gains(&self) -> (f64, f64) {
        pan_gains(self.pan)
    }

    /// Split this clip at a timeline time strictly inside its window.
    ///
    /// Video, audio, image, text and shape layers can be split. The left half
    /// keeps this layer's id and start time; the right half gets a fresh id,
    /// starts at `time` and keeps the original end. Video/audio halves advance
    /// `media_offset` by the consumed source time (`local * speed`) so both
    /// halves play the same source region as the original clip. Effects, mask,
    /// transitions, group id and link group are copied to both halves.
    ///
    /// Animation keyframes are stored in layer-local seconds, so keys at/after
    /// the cut move into the right half and are shifted back by the cut offset.
    /// Returns `None` when the layer cannot be split (wrong type, non-finite
    /// time, or a cut outside/at the clip edges).
    pub fn split_at(&self, time: f64) -> Option<(Layer, Layer)> {
        if !matches!(
            self.layer_type,
            LayerType::Video
                | LayerType::Audio
                | LayerType::Image
                | LayerType::Text
                | LayerType::Shape
        ) {
            return None;
        }
        if !time.is_finite() || !self.start_time.is_finite() || !self.duration.is_finite() {
            return None;
        }
        // Pieces must be non-empty; a cut on (or a hair inside) an edge would
        // create a zero-length clip.
        const MIN_PIECE: f64 = 1e-6;
        let end = self.start_time + self.duration;
        if time <= self.start_time + MIN_PIECE || time >= end - MIN_PIECE {
            return None;
        }

        let left_duration = time - self.start_time;
        let right_duration = end - time;
        let local_cut = left_duration;

        let mut left = self.clone();
        left.duration = left_duration;

        let mut right = self.clone();
        right.id = Uuid::new_v4();
        right.start_time = time;
        right.duration = right_duration;
        // Only media layers consume source time; images/text/shapes split by
        // timeline position alone.
        if matches!(self.layer_type, LayerType::Video | LayerType::Audio) {
            right.media_offset =
                self.media_offset.max(0.0) + local_cut * self.effective_speed();
        }

        let (left_position, right_position) =
            split_keyframes(&self.animation.position, local_cut);
        let (left_scale, right_scale) = split_keyframes(&self.animation.scale, local_cut);
        let (left_rotation, right_rotation) =
            split_keyframes(&self.animation.rotation, local_cut);
        let (left_opacity, right_opacity) =
            split_keyframes(&self.animation.opacity, local_cut);
        let mut left_params = std::collections::HashMap::new();
        let mut right_params = std::collections::HashMap::new();
        for (target, keys) in &self.animation.params {
            let (left_keys, right_keys) = split_keyframes(keys, local_cut);
            if !left_keys.is_empty() {
                left_params.insert(target.clone(), left_keys);
            }
            if !right_keys.is_empty() {
                right_params.insert(target.clone(), right_keys);
            }
        }
        left.animation = LayerAnimation {
            position: left_position,
            scale: left_scale,
            rotation: left_rotation,
            opacity: left_opacity,
            params: left_params,
        };
        right.animation = LayerAnimation {
            position: right_position,
            scale: right_scale,
            rotation: right_rotation,
            opacity: right_opacity,
            params: right_params,
        };

        Some((left, right))
    }

    /// Clamp a requested source in/out window to the known source length.
    ///
    /// The offset never goes negative and the returned duration always stays
    /// positive. When `source_duration` is `None` the request is only
    /// normalised, because the source length is unknown.
    pub fn clamp_trim(
        offset: f64,
        duration: f64,
        source_duration: Option<f64>,
    ) -> (f64, f64) {
        const MIN_DURATION: f64 = 0.05;
        let offset = offset.max(0.0);
        let duration = duration.max(MIN_DURATION);
        match source_duration.filter(|seconds| *seconds > 0.0) {
            Some(source) => {
                let offset = offset.min((source - MIN_DURATION).max(0.0));
                let duration = duration.min((source - offset).max(MIN_DURATION));
                (offset, duration)
            }
            None => (offset, duration),
        }
    }
}

/// Pick the clip that a fade edge dissolves into, if any.
///
/// `below` is the slice of layers the compositor draws *before* `layer`, i.e.
/// the layers behind it in z-order. The dissolve is deliberately restricted to
/// clips that are already in the composited backdrop:
///
/// 1. Only enabled, visible visual layers qualify.
/// 2. The edited layer's spec on `edge` must be an alpha [`fade`](TransitionSpec::is_fade).
///    All other kinds keep their single-clip edge effect.
/// 3. The candidate must cover the transitioned edge instant and overlap the
///    edited clip by a positive amount on that side:
///    * in edge: `candidate.start <= layer.start < candidate.end`;
///    * out edge: `candidate.start < layer.end <= candidate.end`.
/// 4. The nearest candidate wins (the front-most matching layer in `below`).
///
/// Because only lower layers are considered, a dissolve can only brighten a
/// clip that is *above* the partner. This is the two-clip case: the later clip
/// fades in over the continuing lower clip. A fade on a lower clip that is
/// completely covered by an opaque upper clip cannot be seen through that clip,
/// and no z-order change is attempted here.
pub fn dissolve_partner<'a>(
    layer: &Layer,
    edge: TransitionEdge,
    below: &'a [Layer],
) -> Option<&'a Layer> {
    let spec = match edge {
        TransitionEdge::In => layer.transition_in.as_ref(),
        TransitionEdge::Out => layer.transition_out.as_ref(),
    }?;
    if !spec.is_fade() {
        return None;
    }
    let instant = match edge {
        TransitionEdge::In => layer.start_time,
        TransitionEdge::Out => layer.timeline_end(),
    };
    below.iter().rev().find(|candidate| {
        if candidate.id == layer.id || !candidate.is_drawable() || !candidate.is_visual() {
            return false;
        }
        let start = candidate.start_time;
        let end = candidate.timeline_end();
        if end - start <= TIMELINE_EPSILON {
            return false;
        }
        match edge {
            TransitionEdge::In => {
                start <= instant + TIMELINE_EPSILON && end > instant + TIMELINE_EPSILON
            }
            TransitionEdge::Out => {
                start < instant - TIMELINE_EPSILON && end >= instant - TIMELINE_EPSILON
            }
        }
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BlendMode {
    Normal, Multiply, Screen, Overlay,
    Darken, Lighten, ColorDodge, ColorBurn,
    HardLight, SoftLight, Difference, Exclusion,
    Hue, Saturation, Color, Luminosity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Composition {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration: f64,
    pub background_color: String,
    pub name: String,
    /// Master output gain applied after the per-layer mix. `1.0` is unity.
    #[serde(default = "default_master_volume")]
    pub master_volume: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveEffect {
    /// Per-instance identity, so the same effect can be stacked twice and each
    /// copy keeps its own parameters. Older projects omit the field and get a
    /// fresh id on load; the id is then persisted on the next save.
    #[serde(default = "Uuid::new_v4")]
    pub id: Uuid,
    pub effect_id: EffectId,
    pub params: std::collections::HashMap<String, serde_json::Value>,
    pub enabled: bool,
}

/// A named point on the main timeline.
///
/// Markers are composition-level notes (beats, sections, cut points). They are
/// stored on the `Project` rather than the `Composition` so they survive
/// pre-comp edits, and pre-viewers hide them because they use the main
/// timebase.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Marker {
    pub id: Uuid,
    /// Timeline position in seconds.
    pub time: f64,
    /// Optional display name; an empty name shows the timecode in the UI.
    #[serde(default)]
    pub name: String,
}

/// Maximum nesting depth for pre-compositions.
///
/// The compositor stops recursing once this many pre-comps are on the stack and
/// draws a dashed placeholder instead. This (together with the id stack)
/// protects against self-referential and excessively nested projects.
pub const MAX_PRECOMP_DEPTH: usize = 8;

/// A nestable composition referenced by a `Precomp` layer.
///
/// Pre-comps are stored once on the project and referenced by id, so a layer
/// can reuse the same composition without duplicating it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Precomp {
    pub id: Uuid,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub duration: f64,
    /// None/empty means transparent (the normal case for a nested comp).
    #[serde(default)]
    pub background_color: Option<String>,
    #[serde(default)]
    pub layers: Vec<Layer>,
    #[serde(default)]
    pub effects: Vec<ActiveEffect>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: LayerId,
    pub name: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub composition: Composition,
    pub layers: Vec<Layer>,
    pub effects: Vec<ActiveEffect>,
    /// Referenced pre-compositions. Older projects omit this field and load
    /// with an empty list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub precomps: Vec<Precomp>,
    /// Main-timeline markers. Older projects omit the field and load with none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<Marker>,
}

impl Project {
    pub fn new(name: &str) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.to_string(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
            updated_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
            composition: Composition {
                width: 1920, height: 1080, fps: 30.0, duration: 10.0,
                background_color: "#000000".to_string(),
                name: name.to_string(),
                master_volume: 1.0,
            },
            layers: Vec::new(),
            effects: Vec::new(),
            precomps: Vec::new(),
            markers: Vec::new(),
        }
    }

    /// Look up a pre-composition by id.
    pub fn precomp(&self, id: Uuid) -> Option<&Precomp> {
        self.precomps.iter().find(|precomp| precomp.id == id)
    }

    pub fn precomp_mut(&mut self, id: Uuid) -> Option<&mut Precomp> {
        self.precomps.iter_mut().find(|precomp| precomp.id == id)
    }

    pub fn layer(&self, id: LayerId) -> Option<&Layer> {
        self.layers.iter().find(|l| l.id == id)
    }

    pub fn layer_mut(&mut self, id: LayerId) -> Option<&mut Layer> {
        self.layers.iter_mut().find(|l| l.id == id)
    }

    /// Find a layer in the main composition or in any pre-composition.
    ///
    /// Pre-comps are stored as a flat list on the project and reference each
    /// other through layers, so one level of search covers every layer.
    pub fn layer_any(&self, id: LayerId) -> Option<&Layer> {
        self.layer(id).or_else(|| {
            self.precomps
                .iter()
                .find_map(|precomp| precomp.layers.iter().find(|l| l.id == id))
        })
    }

    pub fn layer_mut_any(&mut self, id: LayerId) -> Option<&mut Layer> {
        if let Some(layer) = self.layers.iter_mut().find(|l| l.id == id) {
            return Some(layer);
        }
        for precomp in &mut self.precomps {
            if let Some(layer) = precomp.layers.iter_mut().find(|l| l.id == id) {
                return Some(layer);
            }
        }
        None
    }

    /// Remove a layer from wherever it lives. Returns whether it was found.
    pub fn remove_layer_any(&mut self, id: LayerId) -> bool {
        if self.remove_layer(id) {
            return true;
        }
        for precomp in &mut self.precomps {
            let before = precomp.layers.len();
            precomp.layers.retain(|l| l.id != id);
            if precomp.layers.len() != before {
                return true;
            }
        }
        false
    }

    pub fn add_layer(&mut self, layer: Layer) -> Layer {
        self.layers.push(layer.clone());
        layer
    }

    pub fn remove_layer(&mut self, id: LayerId) -> bool {
        let before = self.layers.len();
        self.layers.retain(|l| l.id != id);
        self.layers.len() != before
    }

    pub fn touch(&mut self) {
        self.updated_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_layer() -> Layer {
        let mut layer = Layer::new("Clip", LayerType::Video);
        layer.start_time = 1.0;
        layer.duration = 5.0;
        layer.media_offset = 2.0;
        layer
    }

    #[test]
    fn source_time_includes_media_offset() {
        let layer = video_layer();
        // Before the layer starts the local playhead is clamped to zero.
        assert_eq!(layer.source_time_at(0.0), 2.0);
        // At the layer in point the source starts at its in point.
        assert_eq!(layer.source_time_at(1.0), 2.0);
        assert_eq!(layer.source_time_at(3.5), 4.5);
        // Past the layer out point the source stops at the out point.
        assert_eq!(layer.source_time_at(10.0), 7.0);
    }

    #[test]
    fn clamp_trim_respects_source_length() {
        // Negative offsets are pulled back to zero.
        assert_eq!(Layer::clamp_trim(-1.0, 2.0, None), (0.0, 2.0));
        // Unknown source length leaves the window alone.
        assert_eq!(Layer::clamp_trim(3.0, 4.0, None), (3.0, 4.0));
        // Source length limits offset + duration.
        assert_eq!(Layer::clamp_trim(3.0, 4.0, Some(6.0)), (3.0, 3.0));
        let (offset, duration) = Layer::clamp_trim(9.0, 2.0, Some(6.0));
        assert!((offset - 5.95).abs() < 1e-9);
        assert!((duration - 0.05).abs() < 1e-9);
        // The duration never collapses to zero or below.
        assert_eq!(Layer::clamp_trim(0.0, -2.0, Some(6.0)), (0.0, 0.05));
    }

    #[test]
    fn muted_layers_are_silent_and_volume_is_clamped() {
        let mut layer = video_layer();
        assert_eq!(layer.effective_gain(), 1.0);
        layer.volume = 2.5;
        assert_eq!(layer.effective_gain(), 2.5);
        layer.muted = true;
        assert_eq!(layer.effective_gain(), 0.0);
        layer.muted = false;
        layer.volume = 99.0;
        assert_eq!(layer.effective_gain(), 4.0);
    }

    #[test]
    fn fade_envelope_ramps_from_silence_to_full_and_back() {
        // 5 s clip with a 1 s fade-in and 2 s fade-out.
        assert_eq!(fade_envelope(-0.1, 5.0, 1.0, 2.0), 0.0);
        assert_eq!(fade_envelope(0.0, 5.0, 1.0, 2.0), 0.0);
        assert!((fade_envelope(0.5, 5.0, 1.0, 2.0) - 0.5).abs() < 1e-9);
        assert_eq!(fade_envelope(2.5, 5.0, 1.0, 2.0), 1.0);
        assert!((fade_envelope(4.0, 5.0, 1.0, 2.0) - 0.5).abs() < 1e-9);
        assert_eq!(fade_envelope(5.0, 5.0, 1.0, 2.0), 0.0);
        assert_eq!(fade_envelope(5.1, 5.0, 1.0, 2.0), 0.0);
        // No fades is the identity inside the clip.
        assert_eq!(fade_envelope(1.0, 5.0, 0.0, 0.0), 1.0);
        // Fades longer than the clip are clamped to its length.
        assert!((fade_envelope(2.5, 5.0, 100.0, 0.0) - 0.5).abs() < 1e-9);
        // A zero-length clip has no audible region.
        assert_eq!(fade_envelope(0.0, 0.0, 0.0, 0.0), 0.0);
    }

    #[test]
    fn layer_gain_at_applies_volume_fades_and_mute() {
        let mut layer = video_layer();
        layer.fade_in = 1.0;
        layer.fade_out = 1.0;
        layer.volume = 2.0;
        // Duration 5 s: fade in 0..1, fade out 4..5.
        assert_eq!(layer.effective_gain_at(-1.0, 5.0), 0.0);
        assert!((layer.effective_gain_at(0.5, 5.0) - 1.0).abs() < 1e-9);
        assert_eq!(layer.effective_gain_at(2.5, 5.0), 2.0);
        assert!((layer.effective_gain_at(4.5, 5.0) - 1.0).abs() < 1e-9);
        assert_eq!(layer.effective_gain_at(5.0, 5.0), 0.0);
        layer.muted = true;
        assert_eq!(layer.effective_gain_at(2.5, 5.0), 0.0);
    }

    #[test]
    fn pan_is_a_linear_balance_with_unity_centre() {
        assert_eq!(pan_gains(0.0), (1.0, 1.0));
        assert_eq!(pan_gains(-1.0), (1.0, 0.0));
        assert_eq!(pan_gains(1.0), (0.0, 1.0));
        assert_eq!(pan_gains(-0.5), (1.0, 0.5));
        assert_eq!(pan_gains(0.25), (0.75, 1.0));
        // Out-of-range pans clamp; non-finite values fall back to centre.
        assert_eq!(pan_gains(9.0), (0.0, 1.0));
        assert_eq!(pan_gains(f64::NAN), (1.0, 1.0));

        let mut layer = video_layer();
        layer.pan = -1.0;
        assert_eq!(layer.pan_gains(), (1.0, 0.0));
    }

    #[test]
    fn old_layer_json_defaults_audio_edit_fields() {
        let layer = video_layer();
        let json = serde_json::to_value(&layer).unwrap();
        // Older builds wrote layers without fade or pan fields.
        let mut old = json.as_object().unwrap().clone();
        old.remove("fadeIn");
        old.remove("fadeOut");
        old.remove("pan");
        let parsed: Layer = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert_eq!(parsed.fade_in, 0.0);
        assert_eq!(parsed.fade_out, 0.0);
        assert_eq!(parsed.pan, 0.0);
    }

    #[test]
    fn old_layer_json_defaults_trim_fields() {
        let mut layer = video_layer();
        layer.media_offset = 0.0;
        layer.media_duration = None;
        let json = serde_json::to_value(&layer).unwrap();
        // Remove the new fields to mimic a project written by an older build.
        let mut old = json.as_object().unwrap().clone();
        old.remove("mediaOffset");
        old.remove("mediaDuration");
        old.remove("volume");
        old.remove("muted");
        old.remove("speed");
        old.remove("effects");
        let parsed: Layer = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert_eq!(parsed.media_offset, 0.0);
        assert_eq!(parsed.media_duration, None);
        assert_eq!(parsed.volume, 1.0);
        assert_eq!(parsed.speed, 1.0);
        assert!(!parsed.muted);
        assert!(parsed.effects.is_empty());
    }

    #[test]
    fn old_layer_json_defaults_text_style_fields() {
        let layer = Layer::new("Title", LayerType::Text);
        let json = serde_json::to_value(&layer).unwrap();
        // Remove every styling field so the JSON matches a pre-styling project.
        let mut old = json.as_object().unwrap().clone();
        for key in [
            "fontFamily",
            "bold",
            "italic",
            "textAlign",
            "lineHeight",
            "strokeColor",
            "strokeWidth",
            "shadowColor",
            "shadowBlur",
            "shadowOffset",
        ] {
            old.remove(key);
        }
        let parsed: Layer = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert_eq!(parsed.font_family, None);
        assert!(!parsed.bold);
        assert!(!parsed.italic);
        assert_eq!(parsed.text_align, None);
        assert_eq!(parsed.line_height, None);
        assert_eq!(parsed.stroke_color, None);
        assert_eq!(parsed.stroke_width, None);
        assert_eq!(parsed.shadow_color, None);
        assert_eq!(parsed.shadow_blur, None);
        assert!(parsed.shadow_offset.is_none());
    }

    #[test]
    fn old_layer_json_defaults_group_id_to_none() {
        let layer = video_layer();
        let json = serde_json::to_value(&layer).unwrap();
        // Older builds wrote layers without a group id.
        let mut old = json.as_object().unwrap().clone();
        old.remove("groupId");
        let parsed: Layer = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert!(parsed.group_id.is_none());
    }

    #[test]
    fn group_id_round_trips_through_json() {
        let mut layer = video_layer();
        layer.group_id = Some("group-42".to_string());
        let json = serde_json::to_value(&layer).unwrap();
        assert_eq!(json["groupId"], "group-42");
        let parsed: Layer = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.group_id, layer.group_id);
    }

    #[test]
    fn old_layer_json_defaults_mask_to_none() {
        let layer = video_layer();
        let json = serde_json::to_value(&layer).unwrap();
        // Older builds wrote layers without a mask field.
        let mut old = json.as_object().unwrap().clone();
        old.remove("mask");
        let parsed: Layer = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert!(parsed.mask.is_none());
    }

    #[test]
    fn mask_round_trips_through_json() {
        let mut layer = video_layer();
        layer.mask = Some(Mask {
            enabled: false,
            kind: "ellipse".to_string(),
            x: 0.25,
            y: 0.75,
            w: 0.5,
            h: 0.4,
            rotation: 30.0,
            feather: 8.0,
            opacity: 0.6,
            inverted: true,
        });
        let json = serde_json::to_string(&layer).unwrap();
        let parsed: Layer = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.mask, layer.mask);
    }

    #[test]
    fn speed_maps_timeline_time_into_source() {
        let mut layer = video_layer();
        layer.speed = 2.0;
        // Two seconds of timeline consume four seconds of source.
        assert_eq!(layer.source_time_at(1.0), 2.0);
        assert_eq!(layer.source_time_at(2.0), 4.0);
        assert_eq!(layer.source_time_at(3.5), 7.0);
        // Past the layer out point the playhead is clamped to the last frame.
        assert_eq!(layer.source_time_at(20.0), 12.0);

        // Slower speeds consume less source per timeline second.
        layer.speed = 0.5;
        assert_eq!(layer.source_time_at(3.0), 3.0);

        // Speeds outside the supported range are clamped.
        layer.speed = 100.0;
        assert_eq!(layer.effective_speed(), MAX_SPEED);
        layer.speed = 0.0;
        assert_eq!(layer.effective_speed(), MIN_SPEED);
    }

    #[test]
    fn source_span_scales_with_speed_and_source_length() {
        let mut layer = video_layer();
        layer.media_offset = 1.0;
        layer.duration = 2.0;
        layer.speed = 2.0;
        assert_eq!(layer.source_span(), (1.0, 5.0));

        // The span never runs past the known source length.
        layer.media_duration = Some(4.0);
        assert_eq!(layer.source_span(), (1.0, 4.0));
        // The mapped source time is clamped to the same length.
        assert!((layer.source_time_at(10.0) - (4.0 - 1e-6)).abs() < 1e-9);
    }

    #[test]
    fn old_layer_json_defaults_transitions_to_none() {
        let layer = video_layer();
        let json = serde_json::to_value(&layer).unwrap();
        let mut old = json.as_object().unwrap().clone();
        old.remove("transitionIn");
        old.remove("transitionOut");
        let parsed: Layer = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert!(parsed.transition_in.is_none());
        assert!(parsed.transition_out.is_none());
    }

    #[test]
    fn transition_spec_round_trips_through_json() {
        let mut layer = video_layer();
        layer.transition_in = Some(TransitionSpec {
            kind: "wipeLeft".to_string(),
            duration: 1.25,
            easing: Some("EaseOutQuad".to_string()),
        });
        layer.transition_out = Some(TransitionSpec {
            kind: "dipToBlack".to_string(),
            duration: 0.75,
            easing: None,
        });

        let json = serde_json::to_value(&layer).unwrap();
        let parsed: Layer = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.transition_in, layer.transition_in);
        assert_eq!(parsed.transition_out, layer.transition_out);

        // The wire format is camelCase, matching the frontend interface.
        let spec = serde_json::to_value(&layer.transition_in).unwrap();
        assert_eq!(spec["kind"], "wipeLeft");
        assert_eq!(spec["duration"], 1.25);
        assert_eq!(spec["easing"], "EaseOutQuad");
    }

    #[test]
    fn transition_duration_and_progress_are_clamped() {
        let long = TransitionSpec {
            kind: "fade".to_string(),
            duration: 100.0,
            easing: None,
        };
        assert_eq!(long.clamped_duration(5.0), MAX_TRANSITION_DURATION);
        assert_eq!(long.clamped_duration(1.0), 1.0);

        let short = TransitionSpec {
            kind: "fade".to_string(),
            duration: 0.0,
            easing: None,
        };
        assert_eq!(short.clamped_duration(5.0), MIN_TRANSITION_DURATION);

        let nan = TransitionSpec {
            kind: "fade".to_string(),
            duration: f64::NAN,
            easing: None,
        };
        assert_eq!(nan.clamped_duration(5.0), MIN_TRANSITION_DURATION);

        let mut layer = video_layer(); // duration = 5.0
        layer.transition_in = Some(TransitionSpec {
            kind: "fade".to_string(),
            duration: 1.0,
            easing: None,
        });
        assert_eq!(layer.transition_progress(0.0, TransitionEdge::In), 0.0);
        assert_eq!(layer.transition_progress(0.5, TransitionEdge::In), 0.5);
        assert_eq!(layer.transition_progress(2.0, TransitionEdge::In), 1.0);
        assert_eq!(layer.transition_progress(-1.0, TransitionEdge::In), 0.0);
        // No transition on the out edge is the identity.
        assert_eq!(layer.transition_progress(0.0, TransitionEdge::Out), 1.0);

        layer.transition_out = Some(TransitionSpec {
            kind: "fade".to_string(),
            duration: 2.0,
            easing: None,
        });
        assert_eq!(layer.transition_progress(3.0, TransitionEdge::Out), 1.0);
        assert_eq!(layer.transition_progress(4.0, TransitionEdge::Out), 0.5);
        assert_eq!(layer.transition_progress(5.0, TransitionEdge::Out), 0.0);
    }

    fn fade_spec(kind: &str) -> TransitionSpec {
        TransitionSpec {
            kind: kind.to_string(),
            duration: 1.0,
            easing: None,
        }
    }

    fn visual(start: f64, duration: f64) -> Layer {
        let mut layer = Layer::new("Visual", LayerType::Video);
        layer.start_time = start;
        layer.duration = duration;
        layer
    }

    #[test]
    fn dissolve_partner_needs_a_fade_and_a_covering_lower_clip() {
        // The incoming clip starts at 4.0; the lower clip covers 0.0..6.0.
        let lower = visual(0.0, 6.0);
        let mut incoming = visual(4.0, 4.0);
        incoming.transition_in = Some(fade_spec("fade"));

        let lowers = [lower.clone()];
        let partner = dissolve_partner(&incoming, TransitionEdge::In, &lowers);
        assert_eq!(partner.map(|layer| layer.id), Some(lower.id));

        // Wipes and dip-to-black stay single-clip effects.
        incoming.transition_in = Some(fade_spec("dipToBlack"));
        assert!(dissolve_partner(&incoming, TransitionEdge::In, &[lower.clone()]).is_none());
        incoming.transition_in = Some(fade_spec("wipeLeft"));
        assert!(dissolve_partner(&incoming, TransitionEdge::In, &[lower.clone()]).is_none());

        // A lower clip that ends before the incoming start does not overlap.
        let early = visual(0.0, 3.9);
        incoming.transition_in = Some(fade_spec("fade"));
        assert!(dissolve_partner(&incoming, TransitionEdge::In, &[early]).is_none());

        // A clip that starts later is not in the backdrop.
        let late = visual(4.5, 2.0);
        assert!(dissolve_partner(&incoming, TransitionEdge::In, &[late]).is_none());

        // Disabled and non-visual lower layers are ignored.
        let mut disabled = lower.clone();
        disabled.enabled = false;
        assert!(dissolve_partner(&incoming, TransitionEdge::In, &[disabled]).is_none());
        let mut audio = lower.clone();
        audio.layer_type = LayerType::Audio;
        assert!(dissolve_partner(&incoming, TransitionEdge::In, &[audio]).is_none());

        // The nearest (front-most) candidate wins.
        let far = visual(0.0, 10.0);
        let near = visual(3.0, 3.0);
        let stack = [far, near.clone()];
        let partner = dissolve_partner(&incoming, TransitionEdge::In, &stack);
        assert_eq!(partner.map(|layer| layer.id), Some(near.id));
    }

    #[test]
    fn dissolve_partner_for_the_out_edge_mirrors_the_in_edge() {
        // The outgoing clip is 1.0..5.0 and fades out at its end. The lower clip
        // must cover the out instant.
        let mut outgoing = visual(1.0, 4.0);
        outgoing.transition_out = Some(fade_spec("fade"));
        let lower = visual(0.0, 6.0);
        assert!(dissolve_partner(&outgoing, TransitionEdge::Out, &[lower]).is_some());

        // A lower clip that only covers the start of the outgoing clip is not a
        // dissolve partner for the out edge.
        let short = visual(0.0, 2.5);
        assert!(dissolve_partner(&outgoing, TransitionEdge::Out, &[short]).is_none());
    }

    #[test]
    fn cross_dissolve_coverage_is_a_clamped_alpha_ramp() {
        assert_eq!(cross_dissolve_coverage(0.0), 0.0);
        assert_eq!(cross_dissolve_coverage(0.25), 0.25);
        assert_eq!(cross_dissolve_coverage(1.0), 1.0);
        assert_eq!(cross_dissolve_coverage(-3.0), 0.0);
        assert_eq!(cross_dissolve_coverage(9.0), 1.0);
        // Non-finite values fade from nothing instead of producing NaN alpha.
        assert_eq!(cross_dissolve_coverage(f64::NAN), 0.0);
    }

    #[test]
    fn timeline_overlap_is_clamped_and_finite_safe() {
        assert_eq!(timeline_overlap(0.0, 3.0, 2.0, 5.0), 1.0);
        assert_eq!(timeline_overlap(0.0, 3.0, 3.0, 5.0), 0.0);
        assert_eq!(timeline_overlap(0.0, 3.0, 4.0, 5.0), 0.0);
        assert_eq!(timeline_overlap(0.0, 3.0, 1.0, 2.0), 1.0);
        assert_eq!(timeline_overlap(f64::NAN, 3.0, 0.0, 2.0), 0.0);
    }

    #[test]
    fn old_layer_json_defaults_precomp_id_to_none() {
        let layer = video_layer();
        let json = serde_json::to_value(&layer).unwrap();
        // Older builds wrote layers without a pre-comp reference.
        let mut old = json.as_object().unwrap().clone();
        old.remove("precompId");
        let parsed: Layer = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert!(parsed.precomp_id.is_none());
    }

    #[test]
    fn precomp_round_trips_through_json() {
        let inner = video_layer();
        let precomp = Precomp {
            id: Uuid::new_v4(),
            name: "Inner".to_string(),
            width: 1280,
            height: 720,
            duration: 3.5,
            background_color: Some("#112233".to_string()),
            layers: vec![inner],
            effects: Vec::new(),
        };
        let json = serde_json::to_string(&precomp).unwrap();
        let parsed: Precomp = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.id, precomp.id);
        assert_eq!(parsed.name, "Inner");
        assert_eq!(parsed.width, 1280);
        assert_eq!(parsed.height, 720);
        assert_eq!(parsed.duration, 3.5);
        assert_eq!(parsed.background_color.as_deref(), Some("#112233"));
        assert_eq!(parsed.layers.len(), 1);
        assert_eq!(parsed.layers[0].id, precomp.layers[0].id);
    }

    #[test]
    fn precomp_layer_round_trips_through_json() {
        let precomp_id = Uuid::new_v4();
        let mut layer = Layer::new("Nested", LayerType::Precomp);
        layer.precomp_id = Some(precomp_id);
        let json = serde_json::to_string(&layer).unwrap();
        let parsed: Layer = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.precomp_id, Some(precomp_id));
        assert!(matches!(parsed.layer_type, LayerType::Precomp));
    }

    #[test]
    fn old_project_json_defaults_precomps_to_empty() {
        let project = Project::new("Test");
        let json = serde_json::to_value(&project).unwrap();
        let mut old = json.as_object().unwrap().clone();
        old.remove("precomps");
        let parsed: Project = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert!(parsed.precomps.is_empty());
    }

    #[test]
    fn old_project_json_defaults_markers_to_empty() {
        let project = Project::new("Test");
        let json = serde_json::to_value(&project).unwrap();
        let mut old = json.as_object().unwrap().clone();
        old.remove("markers");
        let parsed: Project = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert!(parsed.markers.is_empty());
    }

    #[test]
    fn markers_round_trip_through_json() {
        let mut project = Project::new("Test");
        project.markers.push(Marker {
            id: Uuid::new_v4(),
            time: 3.5,
            name: "Chorus".to_string(),
        });
        let json = serde_json::to_string(&project).unwrap();
        let parsed: Project = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.markers.len(), 1);
        assert_eq!(parsed.markers[0].time, 3.5);
        assert_eq!(parsed.markers[0].name, "Chorus");
    }

    #[test]
    fn layer_any_finds_nested_layers() {
        let mut project = Project::new("Test");
        let nested = video_layer();
        let nested_id = nested.id;
        project.precomps.push(Precomp {
            id: Uuid::new_v4(),
            name: "Inner".to_string(),
            width: 1920,
            height: 1080,
            duration: 5.0,
            background_color: None,
            layers: vec![nested],
            effects: Vec::new(),
        });
        assert_eq!(project.layer_any(nested_id).map(|l| l.id), Some(nested_id));
        assert!(project.layer(nested_id).is_none());
        project.layer_mut_any(nested_id).unwrap().name = "Renamed".to_string();
        assert_eq!(project.layer_any(nested_id).unwrap().name, "Renamed");
        assert!(project.remove_layer_any(nested_id));
        assert!(project.layer_any(nested_id).is_none());
        assert!(!project.remove_layer_any(nested_id));
    }

    #[test]
    fn easing_names_resolve_and_unknown_names_are_linear() {
        assert_eq!(EasingType::from_name("EaseInOutQuad"), EasingType::EaseInOutQuad);
        assert_eq!(EasingType::from_name(" easeoutback "), EasingType::EaseOutBack);
        assert_eq!(EasingType::from_name("not-a-curve"), EasingType::Linear);
        assert_eq!(
            TransitionSpec {
                kind: "fade".to_string(),
                duration: 1.0,
                easing: None,
            }
            .easing_type(),
            EasingType::Linear
        );
    }

    #[test]
    fn split_at_midpoint_keeps_ids_and_windows() {
        let mut layer = video_layer(); // start 1, duration 5, offset 2
        layer.media_duration = Some(20.0);
        layer.link_group = Some("av-1".to_string());
        let original_id = layer.id;

        let (left, right) = layer.split_at(3.5).expect("cut inside the clip");
        assert_eq!(left.id, original_id);
        assert_eq!(left.start_time, 1.0);
        assert!((left.duration - 2.5).abs() < 1e-9);
        assert_eq!(left.media_offset, 2.0);

        assert_ne!(right.id, original_id);
        assert_eq!(right.start_time, 3.5);
        assert!((right.duration - 2.5).abs() < 1e-9);
        // Speed 1: the right half resumes 2.5 source seconds later.
        assert!((right.media_offset - 4.5).abs() < 1e-9);
        assert_eq!(right.link_group, layer.link_group);
        assert_eq!(right.group_id, layer.group_id);

        // The two halves cover the original window without overlap or gaps.
        assert!((left.duration + right.duration - layer.duration).abs() < 1e-9);
    }

    #[test]
    fn split_at_speed_two_advances_media_offset_by_source_time() {
        let mut layer = video_layer(); // start 1, duration 5, offset 2
        layer.speed = 2.0;
        let (left, right) = layer.split_at(3.0).expect("cut inside the clip");
        // Two timeline seconds consumed four source seconds.
        assert!((left.duration - 2.0).abs() < 1e-9);
        assert_eq!(right.start_time, 3.0);
        assert!((right.duration - 3.0).abs() < 1e-9);
        assert!((right.media_offset - 6.0).abs() < 1e-9);
        // The split preserves the overall source span.
        assert!((right.source_span().1 - layer.source_span().1).abs() < 1e-9);
    }

    #[test]
    fn split_at_rebases_animation_keyframes() {
        let mut layer = video_layer(); // start 1, duration 5
        let easing = EasingType::Linear;
        // Local keyframe times: 0, 1, 2, 3, 4.
        layer.animation.opacity = (0..5)
            .map(|i| Keyframe {
                time: i as f64,
                value: i as f64 * 0.2,
                easing: easing.clone(),
            })
            .collect();
        layer.animation.rotation = vec![Keyframe {
            time: 3.0,
            value: 90.0,
            easing: easing.clone(),
        }];

        // Cut two timeline seconds in => local cut at 2.
        let (left, right) = layer.split_at(3.0).expect("cut inside the clip");
        let left_times: Vec<f64> = left.animation.opacity.iter().map(|k| k.time).collect();
        let right_times: Vec<f64> = right.animation.opacity.iter().map(|k| k.time).collect();
        assert_eq!(left_times, vec![0.0, 1.0]);
        assert_eq!(right_times, vec![0.0, 1.0, 2.0]);
        // Values travel with their keys, only the times are rebased.
        assert_eq!(right.animation.opacity[0].value, 0.4);
        assert_eq!(right.animation.opacity[2].value, 0.8);

        // A key exactly on the cut belongs to the right half at local 0.
        assert!(left.animation.rotation.is_empty());
        assert_eq!(right.animation.rotation.len(), 1);
        assert_eq!(right.animation.rotation[0].time, 1.0);
        assert_eq!(right.animation.rotation[0].value, 90.0);
    }

    #[test]
    fn split_outside_clip_returns_none() {
        let layer = video_layer(); // start 1, duration 5, ends at 6
        assert!(layer.split_at(0.5).is_none());
        assert!(layer.split_at(1.0).is_none());
        assert!(layer.split_at(6.0).is_none());
        assert!(layer.split_at(99.0).is_none());
        assert!(layer.split_at(f64::NAN).is_none());
    }

    #[test]
    fn split_supports_non_media_layers_without_media_offset() {
        for layer_type in [LayerType::Image, LayerType::Text, LayerType::Shape] {
            let mut layer = Layer::new("Graphic", layer_type);
            layer.start_time = 2.0;
            layer.duration = 4.0;
            layer.media_offset = 0.0;
            let (left, right) = layer.split_at(4.0).expect("graphic splits by time");
            assert_eq!(left.start_time, 2.0);
            assert_eq!(left.duration, 2.0);
            assert_eq!(right.start_time, 4.0);
            assert_eq!(right.duration, 2.0);
            assert_eq!(right.media_offset, 0.0);
        }
    }

    #[test]
    fn split_rejects_precomp_and_null_layers() {
        let mut precomp = Layer::new("Nested", LayerType::Precomp);
        precomp.start_time = 0.0;
        precomp.duration = 4.0;
        assert!(precomp.split_at(2.0).is_none());

        let mut null = Layer::new("Adjustment", LayerType::Null);
        null.start_time = 0.0;
        null.duration = 4.0;
        assert!(null.split_at(2.0).is_none());
    }

    #[test]
    fn old_layer_json_defaults_link_group_to_none() {
        let layer = video_layer();
        let json = serde_json::to_value(&layer).unwrap();
        let mut old = json.as_object().unwrap().clone();
        old.remove("linkGroup");
        let parsed: Layer = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert!(parsed.link_group.is_none());
    }

    #[test]
    fn link_group_round_trips_through_json() {
        let mut layer = video_layer();
        layer.link_group = Some("link-7".to_string());
        let json = serde_json::to_value(&layer).unwrap();
        assert_eq!(json["linkGroup"], "link-7");
        let parsed: Layer = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.link_group, layer.link_group);
    }
}
