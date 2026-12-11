use speech_protocol::Rate;

const TOKEN_SAMPLES: u128 = 640;
const SAMPLE_RATE: u128 = 16_000;

/// Placer puts the units of one lane on the recorder's timeline, none of them empty or overlapping.
#[derive(Debug)]
pub struct Placer {
    rate: Rate,
    base: u64,
    received: u64,
    previous_end: u64,
}

impl Placer {
    /// New places token frame 0 at `base`, a position in frames of `rate`.
    pub fn new(rate: Rate, base: u64) -> Self {
        Self {
            rate,
            base,
            received: base,
            previous_end: base,
        }
    }

    /// Fed notes that the audio up to `end` has reached the engine.
    pub fn fed(&mut self, end: u64) {
        self.received = end;
    }

    /// Place answers the positions of a unit from token frame `first` to `last`, if it has room.
    pub fn place(&mut self, first: u64, last: u64) -> Option<(u64, u64)> {
        let start = self.at(u128::from(first)).max(self.previous_end);
        let end = self
            .at(u128::from(last) + 1)
            .max(start.saturating_add(1))
            .min(self.received);
        if start >= end {
            return None;
        }

        self.previous_end = end;
        Some((start, end))
    }

    fn at(&self, frame: u128) -> u64 {
        let offset = frame * TOKEN_SAMPLES * u128::from(self.rate.get()) / SAMPLE_RATE;
        let offset = u64::try_from(offset).unwrap_or(u64::MAX);
        self.base.saturating_add(offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placer(hz: u32, base: u64, fed: u64) -> Placer {
        let mut placer = Placer::new(Rate::new(hz).expect("a protocol rate"), base);
        placer.fed(fed);
        placer
    }

    #[test]
    fn the_first_frame_covers_one_token_of_audio() {
        let mut placer = placer(48_000, 0, 48_000);

        assert_eq!(placer.place(0, 0), Some((0, 1920)));
    }

    #[test]
    fn a_unit_on_the_previous_last_frame_starts_at_the_previous_end() {
        let mut placer = placer(48_000, 0, 48_000);

        assert_eq!(placer.place(0, 2), Some((0, 5760)));
        assert_eq!(placer.place(2, 2), Some((5760, 5761)));
        assert_eq!(placer.place(2, 3), Some((5761, 7680)));
    }

    #[test]
    fn the_least_audio_the_engine_can_have_received_leaves_room() {
        let mut placer = placer(48_000, 0, 5760 + 480);

        assert_eq!(placer.place(0, 2), Some((0, 5760)));
        assert_eq!(placer.place(2, 2), Some((5760, 5761)));
    }

    #[test]
    fn an_end_past_what_was_fed_is_cut_to_it() {
        let mut placer = placer(48_000, 0, 1000);

        assert_eq!(placer.place(0, 0), Some((0, 1000)));
    }

    #[test]
    fn a_unit_with_no_room_left_is_refused_and_moves_nothing() {
        let mut placer = placer(48_000, 0, 1920);

        assert_eq!(placer.place(0, 0), Some((0, 1920)));
        assert_eq!(placer.place(1, 1), None);

        placer.fed(48_000);
        assert_eq!(placer.place(0, 1), Some((1920, 3840)));
    }

    #[test]
    fn a_base_after_a_gap_shifts_every_position() {
        let mut placer = placer(48_000, 96_000, 200_000);

        assert_eq!(placer.place(0, 0), Some((96_000, 97_920)));
        assert_eq!(placer.place(5, 6), Some((105_600, 109_440)));
    }

    #[test]
    fn a_token_frame_at_44100_hz_is_1764_frames() {
        let mut placer = placer(44_100, 0, u64::MAX);

        for frame in 0..10_000 {
            let expected = (frame * 1764, (frame + 1) * 1764);
            assert_eq!(placer.place(frame, frame), Some(expected));
        }
    }

    #[test]
    fn the_largest_frame_numbers_do_not_overflow() {
        let mut placer = placer(192_000, 96_000, u64::MAX);

        assert_eq!(placer.place(u64::MAX - 1, u64::MAX), None);
        assert_eq!(placer.place(0, u64::MAX), Some((96_000, u64::MAX)));
        assert_eq!(placer.place(u64::MAX, u64::MAX), None);
    }
}
