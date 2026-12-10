use std::f64::consts::TAU;

const SAMPLE_RATE: f64 = 16_000.0;
const WINDOW: usize = 320;
const HOP: usize = 160;
const BINS: usize = WINDOW / 2 + 1;
pub(crate) const FILTERS: usize = 64;

pub struct Mel {
    window: [f64; WINDOW],
    cos: [f64; WINDOW],
    sin: [f64; WINDOW],
    filters: [[f64; BINS]; FILTERS],
}

impl Mel {
    pub fn new() -> Self {
        let mut window = [0.0; WINDOW];
        let mut cos = [0.0; WINDOW];
        let mut sin = [0.0; WINDOW];
        for (n, ((window, cos), sin)) in window.iter_mut().zip(&mut cos).zip(&mut sin).enumerate() {
            let angle = TAU * n as f64 / WINDOW as f64;
            *window = 0.5 - 0.5 * angle.cos();
            *cos = angle.cos();
            *sin = angle.sin();
        }

        let top = to_mel(SAMPLE_RATE / 2.0);
        let mut points = [0.0; FILTERS + 2];
        for (index, point) in points.iter_mut().enumerate() {
            *point = to_hertz(top * index as f64 / (FILTERS + 1) as f64);
        }

        let mut filters = [[0.0; BINS]; FILTERS];
        for (m, filter) in filters.iter_mut().enumerate() {
            for (k, weight) in filter.iter_mut().enumerate() {
                let frequency = SAMPLE_RATE * k as f64 / WINDOW as f64;
                let rising = (frequency - points[m]) / (points[m + 1] - points[m]);
                let falling = (points[m + 2] - frequency) / (points[m + 2] - points[m + 1]);
                *weight = rising.min(falling).max(0.0);
            }
        }

        Self {
            window,
            cos,
            sin,
            filters,
        }
    }

    /// Frame appends the 64 log-mel values of one window of 16 kHz audio.
    pub fn frame(&self, samples: &[f32; WINDOW], out: &mut Vec<f32>) {
        let mut windowed = [0.0; WINDOW];
        for ((windowed, sample), window) in windowed.iter_mut().zip(samples).zip(&self.window) {
            *windowed = f64::from(*sample) * window;
        }

        let mut power = [0.0; BINS];
        for (k, power) in power.iter_mut().enumerate() {
            let mut real = 0.0;
            let mut imaginary = 0.0;
            for (n, sample) in windowed.iter().enumerate() {
                let phase = k * n % WINDOW;
                real += sample * self.cos[phase];
                imaginary += sample * self.sin[phase];
            }
            *power = real * real + imaginary * imaginary;
        }

        for filter in &self.filters {
            let mut sum = 0.0;
            for (weight, power) in filter.iter().zip(&power) {
                sum += weight * power;
            }
            out.push(sum.clamp(1e-9, 1e9).ln() as f32);
        }
    }
}

impl Default for Mel {
    fn default() -> Self {
        Self::new()
    }
}

fn to_mel(hertz: f64) -> f64 {
    2595.0 * (1.0 + hertz / 700.0).log10()
}

fn to_hertz(mel: f64) -> f64 {
    700.0 * (10f64.powf(mel / 2595.0) - 1.0)
}

/// Framer cuts a stream of 16 kHz audio into overlapping windows and keeps their log-mel.
#[derive(Default)]
pub struct Framer {
    mel: Mel,
    samples: Vec<f32>,
    frames: Vec<f32>,
}

impl Framer {
    /// Push answers how many frames these samples finished.
    pub fn push(&mut self, samples: &[f32]) -> usize {
        self.samples.extend_from_slice(samples);
        let mut start = 0;
        let mut finished = 0;
        while let Some(window) = self.samples[start..].first_chunk::<WINDOW>() {
            self.mel.frame(window, &mut self.frames);
            start += HOP;
            finished += 1;
        }
        self.samples.drain(..start);
        finished
    }

    /// Take removes the oldest frames, filter 0 first within each, or all of them if fewer wait.
    pub fn take(&mut self, frames: usize) -> Vec<f32> {
        let count = frames.min(self.pending());
        self.frames.drain(..count * FILTERS).collect()
    }

    pub fn pending(&self) -> usize {
        self.frames.len() / FILTERS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIGNAL: &[u8] = include_bytes!("../tests/data/signal.f32");
    const GOLDEN: &[u8] = include_bytes!("../tests/data/mel.f32");

    fn floats(bytes: &[u8]) -> Vec<f32> {
        let mut values = Vec::new();
        for chunk in bytes.as_chunks::<4>().0 {
            values.push(f32::from_le_bytes(*chunk));
        }
        values
    }

    fn framed(samples: &[f32], piece: usize) -> Vec<f32> {
        let mut framer = Framer::default();
        for samples in samples.chunks(piece) {
            framer.push(samples);
        }
        framer.take(framer.pending())
    }

    #[test]
    fn matches_the_torchaudio_log_mel() {
        let signal = floats(SIGNAL);
        let golden = floats(GOLDEN);
        let frames = framed(&signal, signal.len());

        assert_eq!(golden.len(), 199 * FILTERS);
        assert_eq!(frames.len(), golden.len());
        for (index, (found, expected)) in frames.iter().zip(&golden).enumerate() {
            assert!(
                (found - expected).abs() <= 2e-3,
                "frame {} filter {}: {found} instead of {expected}",
                index / FILTERS,
                index % FILTERS,
            );
        }
    }

    #[test]
    fn piece_sizes_do_not_change_the_frames() {
        let signal = floats(SIGNAL);
        let whole = framed(&signal, signal.len());

        for piece in [1, 7, 160, 319, 4096] {
            assert_eq!(framed(&signal, piece), whole, "pieces of {piece}");
        }
    }

    #[test]
    fn a_frame_waits_for_its_whole_window() {
        let mut framer = Framer::default();

        assert_eq!(framer.push(&[0.0; 319]), 0);
        assert_eq!(framer.push(&[0.0]), 1);
        assert_eq!(framer.push(&[0.0; 159]), 0);
        assert_eq!(framer.push(&[0.0]), 1);
        assert_eq!(framer.pending(), 2);
    }

    #[test]
    fn take_removes_the_oldest_frames() {
        let signal = floats(SIGNAL);
        let whole = framed(&signal, signal.len());
        let mut framer = Framer::default();
        framer.push(&signal);

        assert_eq!(framer.take(2), whole[..2 * FILTERS]);
        assert_eq!(framer.pending(), 197);
        assert_eq!(framer.take(500), whole[2 * FILTERS..]);
        assert_eq!(framer.pending(), 0);
    }
}
