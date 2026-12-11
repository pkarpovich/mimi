use super::message::RATE;

/// MAX_GAP is the longest silence, in frames, one block may ask a track to fill in.
pub const MAX_GAP: i64 = 12 * 3600 * RATE as i64;

const MAX_FILE_NAME: usize = 64;

/// Placement is what a block does to a track that has written up to some frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Append { silence: i64, skip: usize },
    Stale,
    TooFar,
}

/// place lays a block of `frames` starting at `pos` after a track that ends at `end`.
pub fn place(end: Option<i64>, pos: i64, frames: usize) -> Placement {
    if frames == 0 {
        return Placement::Stale;
    }
    let Some(end) = end else {
        return Placement::Append {
            silence: 0,
            skip: 0,
        };
    };
    if pos >= end {
        let silence = pos - end;
        if silence > MAX_GAP {
            return Placement::TooFar;
        }
        return Placement::Append { silence, skip: 0 };
    }
    let overlap = end - pos;
    let Ok(skip) = usize::try_from(overlap) else {
        return Placement::Stale;
    };
    if skip >= frames {
        return Placement::Stale;
    }
    Placement::Append { silence: 0, skip }
}

/// shift is how many frames the page's `pos = 0` lies after the start of the session.
pub fn shift(epoch_ms: f64, started_ms: i64) -> i64 {
    ((epoch_ms - started_ms as f64) * f64::from(RATE) / 1000.0).round() as i64
}

/// milliseconds turns a frame on the session's scale into milliseconds after its start.
pub fn milliseconds(frames: i64) -> i64 {
    ((frames as f64) * 1000.0 / f64::from(RATE)).round() as i64
}

/// seconds is how long `frames` play for.
pub fn seconds(frames: i64) -> f64 {
    frames as f64 / f64::from(RATE)
}

/// file_name turns a page's track key into a file name: ASCII letters, digits, `-` and `_`.
pub fn file_name(track: &str) -> String {
    let mut name = String::new();
    for character in track.chars() {
        if name.len() == MAX_FILE_NAME {
            break;
        }
        if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
            name.push(character);
            continue;
        }
        name.push('_');
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_block_starts_the_track_where_it_lies() {
        assert_eq!(
            place(None, 902_400, 4800),
            Placement::Append {
                silence: 0,
                skip: 0
            }
        );
    }

    #[test]
    fn a_block_right_after_the_end_is_appended_as_it_is() {
        assert_eq!(
            place(Some(4800), 4800, 4800),
            Placement::Append {
                silence: 0,
                skip: 0
            }
        );
    }

    #[test]
    fn a_gap_before_a_block_is_filled_with_silence() {
        assert_eq!(
            place(Some(4800), 14_400, 4800),
            Placement::Append {
                silence: 9600,
                skip: 0
            }
        );
    }

    #[test]
    fn a_gap_of_exactly_the_limit_is_filled_and_a_longer_one_is_refused() {
        assert_eq!(
            place(Some(0), MAX_GAP, 4800),
            Placement::Append {
                silence: MAX_GAP,
                skip: 0
            }
        );
        assert_eq!(place(Some(0), MAX_GAP + 1, 4800), Placement::TooFar);
    }

    #[test]
    fn a_block_that_overlaps_the_end_keeps_only_what_is_new() {
        assert_eq!(
            place(Some(4800), 3600, 4800),
            Placement::Append {
                silence: 0,
                skip: 1200
            }
        );
    }

    #[test]
    fn a_block_wholly_before_the_end_is_stale() {
        assert_eq!(place(Some(9600), 0, 4800), Placement::Stale);
        assert_eq!(place(Some(9600), 4800, 4800), Placement::Stale);
    }

    #[test]
    fn a_block_of_no_frames_is_stale_wherever_it_lies() {
        assert_eq!(place(None, 0, 0), Placement::Stale);
        assert_eq!(place(Some(0), 4800, 0), Placement::Stale);
    }

    #[test]
    fn the_shift_counts_frames_from_the_session_start_to_the_page_epoch() {
        assert_eq!(shift(1_000_000.0, 999_000), 48_000);
        assert_eq!(
            shift(999_000.0, 1_000_000),
            -48_000,
            "a page that started before the session puts its epoch before frame zero"
        );
        assert_eq!(shift(1_000_000.5, 1_000_000), 24);
    }

    #[test]
    fn frames_convert_to_milliseconds_and_seconds_at_48_khz() {
        assert_eq!(milliseconds(48_000), 1000);
        assert_eq!(milliseconds(-4800), -100);
        assert_eq!(
            milliseconds(24),
            1,
            "half a millisecond rounds away from zero"
        );
        assert_eq!(seconds(72_000), 1.5);
    }

    #[test]
    fn a_track_key_becomes_a_safe_file_name() {
        assert_eq!(file_name("101334367"), "101334367");
        assert_eq!(file_name("1:3"), "1_3");
        assert_eq!(file_name("../etc/passwd"), "___etc_passwd");
        assert_eq!(file_name("Ann-B_2"), "Ann-B_2");
        assert_eq!(
            file_name("Анна"),
            "____",
            "one underscore per character, not per byte"
        );
        assert_eq!(file_name(&"7".repeat(100)).len(), MAX_FILE_NAME);
    }
}
