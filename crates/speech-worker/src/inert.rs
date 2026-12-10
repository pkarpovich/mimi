use speech_protocol::{Lanes, Rate};

use crate::engine::{Engine, EngineError, Unit};

struct Shape {
    rate: u64,
    lanes: Lanes,
}

/// Inert recognizes nothing: it answers one unit per second of audio per lane.
#[derive(Default)]
pub struct Inert {
    shape: Option<Shape>,
    held: u64,
    end: u64,
}

fn push_units(units: &mut Vec<Unit>, lanes: Lanes, start: u64, end: u64) {
    let Some(frames @ 1..) = end.checked_sub(start) else {
        return;
    };
    for lane in 0..lanes.get() {
        units.push(Unit {
            lane,
            start,
            end,
            text: format!("{frames} frames"),
        });
    }
}

impl Engine for Inert {
    fn name(&self) -> &'static str {
        "inert"
    }

    fn start(&mut self, rate: Rate, lanes: Lanes) -> Result<(), EngineError> {
        self.shape = Some(Shape {
            rate: u64::from(rate.get()),
            lanes,
        });
        self.held = 0;
        self.end = 0;
        Ok(())
    }

    fn pcm(&mut self, end: u64, _: &[f32]) -> Result<Vec<Unit>, EngineError> {
        let Some(Shape { rate, lanes }) = &self.shape else {
            return Err(EngineError::NotStarted);
        };
        self.end = end;
        let mut units = Vec::new();
        while let Some(stop) = self.held.checked_add(*rate)
            && stop <= end
        {
            push_units(&mut units, *lanes, self.held, stop);
            self.held = stop;
        }
        Ok(units)
    }

    fn flush(&mut self) -> Result<Vec<Unit>, EngineError> {
        let Some(Shape { rate: _, lanes }) = &self.shape else {
            return Err(EngineError::NotStarted);
        };
        let mut units = Vec::new();
        push_units(&mut units, *lanes, self.held, self.end);
        self.held = self.end;
        Ok(units)
    }

    fn reset(&mut self, position: u64) -> Result<(), EngineError> {
        self.held = position;
        self.end = position;
        Ok(())
    }
}
