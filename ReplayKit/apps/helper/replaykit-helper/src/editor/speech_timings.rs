// the pieces of speech the clip audio was cut into and where each one sits in the joined audio the engine listened to, with silence between them so no word is heard across a pause
use crate::locales;

#[derive(Clone, Copy, Debug)]
struct Range {
    source_start: f64,
    source_end: f64,
    processed_start: f64,
    processed_end: f64,
}

#[derive(Clone, Debug, Default)]
pub struct SpeechTimings {
    ranges: Vec<Range>,
}

impl SpeechTimings {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn count(&self) -> usize {
        self.ranges.len()
    }

    pub fn add(
        &mut self,
        source_start: f64,
        source_end: f64,
        processed_start: f64,
        processed_end: f64,
    ) -> Result<(), String> {
        let invalid_bounds = !source_end.is_finite()
            || !source_start.is_finite()
            || source_end <= source_start
            || !processed_end.is_finite()
            || !processed_start.is_finite()
            || processed_end <= processed_start;
        let non_monotonic = self
            .ranges
            .last()
            .is_some_and(|prev| source_start < prev.source_end || processed_start < prev.processed_end);
        if invalid_bounds || non_monotonic {
            return Err(locales::message(
                "editor.theSpeechDetectorReturnedInconsistentSpeech",
                &[],
            ));
        }
        if self.ranges.len() >= 20_000 {
            return Err(locales::message("editor.theSpeechMapIsTooLarge", &[]));
        }
        self.ranges.push(Range {
            source_start,
            source_end,
            processed_start,
            processed_end,
        });
        Ok(())
    }

    // the piece a word belongs to by where the engine heard its midpoint; words in a gap go to the nearer piece
    pub fn piece_at(&self, processed: f64) -> Result<usize, String> {
        if self.ranges.is_empty() || !processed.is_finite() {
            return Err(locales::message("editor.speechWordTimingsCouldNotBe", &[]));
        }
        let mut low = 0usize;
        let mut high = self.ranges.len();
        while low < high {
            let middle = (low + high) / 2;
            if self.ranges[middle].processed_start <= processed {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let mut index = low.saturating_sub(1);
        if processed > self.ranges[index].processed_end
            && index + 1 < self.ranges.len()
            && self.ranges[index + 1].processed_start - processed < processed - self.ranges[index].processed_end
        {
            index += 1;
        }
        Ok(index)
    }

    // converts a joined-audio timestamp into a clip-audio timestamp clamped within its piece
    pub fn to_source(&self, index: usize, processed: f64) -> f64 {
        let range = self.ranges[index];
        range.source_start
            + (processed - range.processed_start)
                .min(range.processed_end - range.processed_start)
                .max(0.0)
    }

    // the stretch of clip audio covered by piece index, in seconds of what was listened to
    pub fn source_range(&self, index: usize) -> Result<(f64, f64), String> {
        let Some(range) = self.ranges.get(index) else {
            return Err(locales::message("editor.unknownSpeechRange", &[]));
        };
        Ok((range.source_start, range.source_end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_pieces_and_gap_midpoints() {
        let mut t = SpeechTimings::new();
        t.add(1.0, 3.0, 0.0, 2.0).unwrap();
        t.add(10.0, 12.5, 4.0, 6.5).unwrap();
        assert_eq!(t.count(), 2);

        // inside first piece
        assert_eq!(t.piece_at(0.5).unwrap(), 0);
        assert!((t.to_source(0, 0.5) - 1.5).abs() < 1e-9);

        // inside gap, closer to first piece (2.0..4.0)
        assert_eq!(t.piece_at(2.5).unwrap(), 0);
        assert!((t.to_source(0, 2.5) - 3.0).abs() < 1e-9);

        // inside gap, closer to second piece
        assert_eq!(t.piece_at(3.6).unwrap(), 1);
        assert!((t.to_source(1, 3.6) - 10.0).abs() < 1e-9);

        // inside second piece
        assert_eq!(t.piece_at(5.0).unwrap(), 1);
        assert!((t.to_source(1, 5.0) - 11.0).abs() < 1e-9);
        assert_eq!(t.source_range(1).unwrap(), (10.0, 12.5));
    }

    #[test]
    fn rejects_invalid_or_overlapping_ranges() {
        let mut t = SpeechTimings::new();
        assert!(t.add(2.0, 2.0, 0.0, 1.0).is_err());
        assert!(t.piece_at(0.0).is_err());
        t.add(1.0, 3.0, 0.0, 2.0).unwrap();
        assert!(t.add(2.5, 4.0, 4.0, 5.5).is_err());
        assert!(t.add(4.0, 5.0, 1.5, 2.5).is_err());
        assert!(t.piece_at(f64::NAN).is_err());
        assert!(t.source_range(5).is_err());
    }
}
