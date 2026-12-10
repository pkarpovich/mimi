use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler as _};
use speech_protocol::Rate;

const OUTPUT_RATE: u32 = 16_000;
const BLOCK: usize = 1024;

/// Resampler turns one lane at the recorder's rate into 16 kHz audio with no delay of its own.
pub struct Resampler {
    kind: Kind,
}

enum Kind {
    Copy,
    Convert(Box<Converter>),
}

struct Converter {
    fft: Fft<f32>,
    rate: u32,
    pending: Vec<f32>,
    delay: usize,
    received: u64,
    given: u64,
}

impl Resampler {
    pub fn new(rate: Rate) -> Self {
        let rate = u32::from(rate);
        if rate == OUTPUT_RATE {
            return Self { kind: Kind::Copy };
        }

        let fft = Fft::new(
            rate as usize,
            OUTPUT_RATE as usize,
            BLOCK,
            1,
            FixedSync::Both,
        )
        .expect("a protocol rate and a block of frames are above zero");
        let delay = fft.output_delay();
        Self {
            kind: Kind::Convert(Box::new(Converter {
                fft,
                rate,
                pending: Vec::new(),
                delay,
                received: 0,
                given: 0,
            })),
        }
    }

    /// Push answers the 16 kHz audio that these samples completed.
    pub fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        match &mut self.kind {
            Kind::Copy => samples.to_vec(),
            Kind::Convert(converter) => converter.push(samples),
        }
    }

    /// Finish answers the rest of the stream, up to the length its input stands for.
    pub fn finish(&mut self) -> Vec<f32> {
        match &mut self.kind {
            Kind::Copy => Vec::new(),
            Kind::Convert(converter) => converter.finish(),
        }
    }
}

impl Converter {
    fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        self.received += samples.len() as u64;
        self.pending.extend_from_slice(samples);

        let mut out = Vec::new();
        while self.pending.len() >= self.fft.input_frames_next() {
            self.block(&mut out);
        }
        self.given += out.len() as u64;
        out
    }

    fn finish(&mut self) -> Vec<f32> {
        let expected = self.received * u64::from(OUTPUT_RATE) / u64::from(self.rate);
        let missing = (expected - self.given) as usize;

        let mut out = Vec::new();
        while out.len() < missing {
            self.pending.resize(self.fft.input_frames_next(), 0.0);
            self.block(&mut out);
        }
        out.truncate(missing);
        self.given = expected;
        out
    }

    fn block(&mut self, out: &mut Vec<f32>) {
        let taken = self.fft.input_frames_next();
        let made = self.fft.output_frames_next();
        let mut block = vec![0.0; made];

        let input = InterleavedSlice::new(&self.pending[..taken], 1, taken)
            .expect("the slice holds the frames it names");
        let mut output = InterleavedSlice::new_mut(&mut block, 1, made)
            .expect("the slice holds the frames it names");
        self.fft
            .process_into_buffer(&input, &mut output, None)
            .expect("both buffers have the sizes the resampler asked for");
        self.pending.drain(..taken);

        let skipped = self.delay.min(made);
        self.delay -= skipped;
        out.extend_from_slice(&block[skipped..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resampler(rate: u32) -> Resampler {
        Resampler::new(Rate::new(rate).expect("a protocol rate"))
    }

    fn resampled(rate: u32, samples: &[f32], piece: usize) -> Vec<f32> {
        let mut resampler = resampler(rate);
        let mut out = Vec::new();
        for samples in samples.chunks(piece) {
            out.extend(resampler.push(samples));
        }
        out.extend(resampler.finish());
        out
    }

    fn tone(rate: u32, frames: usize) -> Vec<f32> {
        let mut samples = Vec::new();
        for n in 0..frames {
            let angle = std::f64::consts::TAU * 440.0 * n as f64 / f64::from(rate);
            samples.push(angle.sin() as f32);
        }
        samples
    }

    #[test]
    fn the_output_length_follows_the_input_whatever_the_pieces() {
        for rate in [48_000, 44_100, 24_000, 16_000] {
            let signal = tone(rate, rate as usize * 3);
            let small = resampled(rate, &signal, 512);
            let large = resampled(rate, &signal, 4096);

            assert_eq!(small.len(), 48_000, "{rate} Hz");
            assert_eq!(small, large, "{rate} Hz");
        }
    }

    #[test]
    fn a_partial_output_frame_is_dropped() {
        for (rate, frames, expected) in [
            (48_000, 2, 0),
            (48_000, 100, 33),
            (44_100, 1, 0),
            (44_100, 4411, 1600),
            (8_000, 3, 6),
            (192_000, 25, 2),
        ] {
            let out = resampled(rate, &tone(rate, frames), frames);

            assert_eq!(out.len(), expected, "{frames} frames at {rate} Hz");
        }
    }

    #[test]
    fn the_output_is_the_input_without_a_delay() {
        for rate in [48_000, 44_100, 24_000, 8_000] {
            let out = resampled(rate, &tone(rate, rate as usize), 512);
            let expected = tone(16_000, out.len());
            let quarter_sample = (std::f64::consts::TAU * 440.0 / 16_000.0 / 4.0) as f32;

            for n in 400..out.len() - 400 {
                assert!(
                    (out[n] - expected[n]).abs() < quarter_sample,
                    "{rate} Hz, sample {n}: {} instead of {}",
                    out[n],
                    expected[n],
                );
            }
        }
    }

    #[test]
    fn an_impulse_stays_at_its_time() {
        for rate in [48_000, 44_100, 24_000, 8_000] {
            let mut signal = vec![0.0; rate as usize / 5];
            signal[rate as usize / 10] = 1.0;

            let out = resampled(rate, &signal, 512);

            let mut peak = 0;
            for (n, sample) in out.iter().enumerate() {
                if sample.abs() > out[peak].abs() {
                    peak = n;
                }
            }
            assert!(peak.abs_diff(1600) <= 2, "{rate} Hz, the peak is at {peak}");
        }
    }

    #[test]
    fn sixteen_kilohertz_is_copied() {
        let signal = tone(16_000, 1000);
        let mut resampler = resampler(16_000);

        assert_eq!(resampler.push(&signal), signal);
        assert_eq!(resampler.finish(), Vec::<f32>::new());
    }

    #[test]
    fn no_output_comes_before_its_input() {
        for rate in [48_000, 44_100, 24_000] {
            let mut resampler = resampler(rate);
            let signal = tone(rate, rate as usize);
            let mut received = 0;
            let mut given = 0;
            for samples in signal.chunks(480) {
                received += samples.len() as u64;
                given += resampler.push(samples).len() as u64;

                assert!(given <= received * 16_000 / u64::from(rate), "{rate} Hz");
            }
        }
    }
}
