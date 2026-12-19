pub struct Timeline {
    pub current_time: f64,
    pub playing: bool,
    pub zoom: f64,
}

impl Timeline {
    pub fn new() -> Self {
        Self { current_time: 0.0, playing: false, zoom: 1.0 }
    }

    pub fn seek(&mut self, time: f64, duration: f64) {
        self.current_time = time.clamp(0.0, duration);
    }

    pub fn toggle_play(&mut self) {
        self.playing = !self.playing;
    }

    pub fn step_forward(&mut self, fps: f64, duration: f64) {
        self.seek(self.current_time + 1.0 / fps, duration);
    }

    pub fn step_backward(&mut self, fps: f64, duration: f64) {
        self.seek(self.current_time - 1.0 / fps, duration);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_clamps_to_the_composition() {
        let mut timeline = Timeline::new();
        timeline.seek(4.0, 10.0);
        assert_eq!(timeline.current_time, 4.0);
        timeline.seek(-2.0, 10.0);
        assert_eq!(timeline.current_time, 0.0);
        timeline.seek(12.0, 10.0);
        assert_eq!(timeline.current_time, 10.0);
    }

    #[test]
    fn frame_steps_respect_bounds_and_toggle_playback() {
        let mut timeline = Timeline::new();
        timeline.step_forward(30.0, 1.0);
        assert!((timeline.current_time - 1.0 / 30.0).abs() < 1e-12);

        timeline.step_backward(30.0, 1.0);
        assert!(timeline.current_time.abs() < 1e-12);
        timeline.step_backward(30.0, 1.0);
        assert_eq!(timeline.current_time, 0.0);

        assert!(!timeline.playing);
        timeline.toggle_play();
        assert!(timeline.playing);
        timeline.toggle_play();
        assert!(!timeline.playing);
    }
}