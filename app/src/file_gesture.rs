use gpui_kit::{Bounds, Pixels, Point};

/// A waveform click becomes a file drag only after deliberate movement.
#[derive(Clone, Copy)]
pub struct FileGesture {
    pub id: i64,
    pub start: Point<Pixels>,
    pub waveform: Option<Bounds<Pixels>>,
}
impl FileGesture {
    pub fn crossed_threshold(&self, position: Point<Pixels>) -> bool {
        let distance = position - self.start;
        f32::from(distance.x).abs().max(f32::from(distance.y).abs()) >= 6.
    }
    pub fn click_fraction(&self, position: Point<Pixels>) -> Option<f64> {
        let bounds = self.waveform?;
        if self.crossed_threshold(position)
            || !bounds.contains(&position)
            || bounds.size.width <= gpui_kit::px(0.)
        {
            return None;
        }
        Some(
            (f32::from(position.x - bounds.origin.x) / f32::from(bounds.size.width)).clamp(0., 1.)
                as f64,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{point, px, size};
    #[test]
    fn waveform_click_tolerates_jitter_but_movement_becomes_a_file_drag() {
        let gesture = FileGesture {
            id: 1,
            start: point(px(140.), px(20.)),
            waveform: Some(Bounds::new(
                point(px(100.), px(10.)),
                size(px(200.), px(30.)),
            )),
        };
        assert!(!gesture.crossed_threshold(point(px(144.), px(22.))));
        assert_eq!(
            gesture.click_fraction(point(px(140.), px(20.))),
            Some(0.2f32 as f64)
        );
        assert!(gesture.crossed_threshold(point(px(146.), px(20.))));
        assert_eq!(gesture.click_fraction(point(px(146.), px(20.))), None);
        assert_eq!(gesture.click_fraction(point(px(140.), px(41.))), None);
        let file_name = FileGesture {
            waveform: None,
            ..gesture
        };
        assert_eq!(file_name.click_fraction(file_name.start), None);
    }
}
