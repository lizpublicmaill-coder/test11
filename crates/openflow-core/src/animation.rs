use crate::types::*;

pub fn evaluate_keyframe<T: Clone + std::ops::Add<Output = T> + std::ops::Sub<Output = T> + std::ops::Mul<f64, Output = T>>(
    keyframes: &[Keyframe<T>],
    time: f64,
) -> Option<T> {
    if keyframes.is_empty() { return None; }
    if keyframes.len() == 1 { return Some(keyframes[0].value.clone()); }

    let mut prev = &keyframes[0];
    let mut next = &keyframes[keyframes.len() - 1];

    for i in 0..keyframes.len() - 1 {
        if time >= keyframes[i].time && time <= keyframes[i + 1].time {
            prev = &keyframes[i];
            next = &keyframes[i + 1];
            break;
        }
    }

    if time <= prev.time { return Some(prev.value.clone()); }
    if time >= next.time { return Some(next.value.clone()); }

    let duration = next.time - prev.time;
    let t = if duration == 0.0 { 0.0 } else { (time - prev.time) / duration };
    let eased = apply_easing(t, &prev.easing);

    Some(prev.value.clone() + (next.value.clone() - prev.value.clone()) * eased)
}

/// Public easing entry point.
///
/// Keyframe interpolation and clip transitions share this function so both use
/// exactly the same curve maths. Input is clamped to `0..=1`.
pub fn ease(t: f64, easing: &EasingType) -> f64 {
    apply_easing(t.clamp(0.0, 1.0), easing)
}

fn apply_easing(t: f64, easing: &EasingType) -> f64 {
    match easing {
        EasingType::Linear => t,
        EasingType::EaseInQuad => t * t,
        EasingType::EaseOutQuad => t * (2.0 - t),
        EasingType::EaseInOutQuad => {
            if t < 0.5 {
                2.0 * t * t
            } else {
                -1.0 + (4.0 - 2.0 * t) * t
            }
        }
        EasingType::EaseInCubic => t * t * t,
        EasingType::EaseOutCubic => {
            let t = t - 1.0;
            t * t * t + 1.0
        }
        EasingType::EaseInOutCubic => {
            if t < 0.5 {
                4.0 * t * t * t
            } else {
                let t = 2.0 * t - 2.0;
                0.5 * t * t * t + 1.0
            }
        }
        EasingType::EaseInExpo => {
            if t <= 0.0 { 0.0 } else { (10.0 * t - 10.0).exp2() }
        }
        EasingType::EaseOutExpo => {
            if t >= 1.0 { 1.0 } else { 1.0 - (-10.0 * t).exp2() }
        }
        EasingType::EaseInOutExpo => {
            if t <= 0.0 {
                0.0
            } else if t >= 1.0 {
                1.0
            } else if t < 0.5 {
                (20.0 * t - 10.0).exp2() / 2.0
            } else {
                (2.0 - (-20.0 * t + 10.0).exp2()) / 2.0
            }
        }
        EasingType::EaseInBack => {
            const C1: f64 = 1.70158;
            const C3: f64 = C1 + 1.0;
            C3 * t * t * t - C1 * t * t
        }
        EasingType::EaseOutBack => {
            const C1: f64 = 1.70158;
            const C3: f64 = C1 + 1.0;
            let p = t - 1.0;
            1.0 + C3 * p * p * p + C1 * p * p
        }
        EasingType::EaseInOutBack => {
            const C1: f64 = 1.70158;
            const C2: f64 = C1 * 1.525;
            if t < 0.5 {
                let p = 2.0 * t;
                (p * p * ((C2 + 1.0) * p - C2)) / 2.0
            } else {
                let p = 2.0 * t - 2.0;
                (p * p * ((C2 + 1.0) * p + C2) + 2.0) / 2.0
            }
        }
        EasingType::EaseInElastic => {
            if t <= 0.0 {
                0.0
            } else if t >= 1.0 {
                1.0
            } else {
                let c4 = std::f64::consts::TAU / 3.0;
                -(2.0f64.powf(10.0 * t - 10.0) * ((10.0 * t - 10.75) * c4).sin())
            }
        }
        EasingType::EaseOutElastic => {
            if t <= 0.0 {
                0.0
            } else if t >= 1.0 {
                1.0
            } else {
                let c4 = std::f64::consts::TAU / 3.0;
                2.0f64.powf(-10.0 * t) * ((10.0 * t - 0.75) * c4).sin() + 1.0
            }
        }
        EasingType::EaseInOutElastic => {
            if t <= 0.0 {
                0.0
            } else if t >= 1.0 {
                1.0
            } else {
                let c5 = std::f64::consts::TAU / 4.5;
                if t < 0.5 {
                    -(2.0f64.powf(20.0 * t - 10.0) * ((20.0 * t - 11.125) * c5).sin()) / 2.0
                } else {
                    (2.0f64.powf(-20.0 * t + 10.0) * ((20.0 * t - 11.125) * c5).sin()) / 2.0 + 1.0
                }
            }
        }
        EasingType::EaseInBounce => 1.0 - ease_out_bounce(1.0 - t),
        EasingType::EaseOutBounce => ease_out_bounce(t),
        EasingType::EaseInOutBounce => {
            if t < 0.5 {
                (1.0 - ease_out_bounce(1.0 - 2.0 * t)) / 2.0
            } else {
                (1.0 + ease_out_bounce(2.0 * t - 1.0)) / 2.0
            }
        }
    }
}

fn ease_out_bounce(t: f64) -> f64 {
    const N1: f64 = 7.5625;
    const D1: f64 = 2.75;
    if t < 1.0 / D1 {
        N1 * t * t
    } else if t < 2.0 / D1 {
        let t = t - 1.5 / D1;
        N1 * t * t + 0.75
    } else if t < 2.5 / D1 {
        let t = t - 2.25 / D1;
        N1 * t * t + 0.9375
    } else {
        let t = t - 2.625 / D1;
        N1 * t * t + 0.984375
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{EasingType, Keyframe, Point};

    fn scalar(time: f64, value: f64, easing: EasingType) -> Keyframe<f64> {
        Keyframe { time, value, easing }
    }

    #[test]
    fn empty_and_single_keyframes_hold_their_value() {
        assert_eq!(evaluate_keyframe::<f64>(&[], 3.0), None);

        let single = [scalar(1.0, 2.0, EasingType::Linear)];
        assert_eq!(evaluate_keyframe(&single, -5.0), Some(2.0));
        assert_eq!(evaluate_keyframe(&single, 5.0), Some(2.0));
    }

    #[test]
    fn linear_keyframes_interpolate_and_clamp_at_the_ends() {
        let keys = [
            scalar(0.0, 0.0, EasingType::Linear),
            scalar(2.0, 10.0, EasingType::Linear),
        ];
        assert_eq!(evaluate_keyframe(&keys, -1.0), Some(0.0));
        assert_eq!(evaluate_keyframe(&keys, 1.0), Some(5.0));
        assert_eq!(evaluate_keyframe(&keys, 3.0), Some(10.0));
    }

    #[test]
    fn easing_shapes_the_interpolation_curve() {
        let keys = [
            scalar(0.0, 0.0, EasingType::EaseInQuad),
            scalar(1.0, 10.0, EasingType::Linear),
        ];
        // EaseInQuad at t = 0.5 is 0.25, so the value is a quarter of the way.
        let value = evaluate_keyframe(&keys, 0.5).expect("two keyframes interpolate");
        assert!((value - 2.5).abs() < 1e-9);
    }

    #[test]
    fn every_easing_reaches_both_endpoints() {
        let variants = [
            EasingType::Linear,
            EasingType::EaseInQuad,
            EasingType::EaseOutQuad,
            EasingType::EaseInOutQuad,
            EasingType::EaseInCubic,
            EasingType::EaseOutCubic,
            EasingType::EaseInOutCubic,
            EasingType::EaseInExpo,
            EasingType::EaseOutExpo,
            EasingType::EaseInOutExpo,
            EasingType::EaseInBack,
            EasingType::EaseOutBack,
            EasingType::EaseInOutBack,
            EasingType::EaseInElastic,
            EasingType::EaseOutElastic,
            EasingType::EaseInOutElastic,
            EasingType::EaseInBounce,
            EasingType::EaseOutBounce,
            EasingType::EaseInOutBounce,
        ];
        for easing in variants {
            let start = apply_easing(0.0, &easing);
            let end = apply_easing(1.0, &easing);
            assert!(start.abs() < 1e-9, "{easing:?} should start at 0, got {start}");
            assert!((end - 1.0).abs() < 1e-9, "{easing:?} should end at 1, got {end}");
        }
    }

    #[test]
    fn point_keyframes_interpolate_componentwise() {
        let keys = [
            Keyframe {
                time: 0.0,
                value: Point { x: 0.0, y: 10.0 },
                easing: EasingType::Linear,
            },
            Keyframe {
                time: 4.0,
                value: Point { x: 8.0, y: -10.0 },
                easing: EasingType::Linear,
            },
        ];
        let mid = evaluate_keyframe(&keys, 2.0).expect("two keyframes interpolate");
        assert!((mid.x - 4.0).abs() < 1e-9);
        assert!(mid.y.abs() < 1e-9);
    }

    #[test]
    fn public_ease_clamps_input_and_matches_keyframe_curves() {
        assert_eq!(ease(-1.0, &EasingType::Linear), 0.0);
        assert_eq!(ease(2.0, &EasingType::Linear), 1.0);
        assert!((ease(0.5, &EasingType::EaseInQuad) - 0.25).abs() < 1e-9);
        assert!((ease(0.5, &EasingType::EaseInOutQuad) - 0.5).abs() < 1e-9);
    }
}