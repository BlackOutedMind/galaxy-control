//! Takes Android's pointer acceleration out of the movement sent to devices.
//!
//! The desktop hands over movement that it accelerated already. Android would do
//! so once more, which makes quick movements shoot across the screen. That goes for Bluetooth and
//! for Multi Control, which hands movement to the same system.

use std::time::{Duration, Instant};

/// Android's acceleration (AccelerationCurve.cpp): up to a speed in mm/s, the
/// pointer moves at `gain * speed + offset`. Its sensitivity setting scales all
/// of it alike, so that does not matter here.
const CURVE: [(f32, f32, f32); 4] =
    [(32.002, 3.19, 0.0), (52.83, 4.79, -51.254), (119.124, 7.28, -182.737), (f32::INFINITY, 15.04, -1107.556)];
/// Android takes a mouse to have 800 steps per inch.
const MM_PER_STEP: f32 = 25.4 / 800.0;
/// A pause this long starts a new movement, for Android too.
const STOP: Duration = Duration::from_millis(500);
/// Speed is measured over about this long, in seconds.
const WINDOW: f32 = 0.03;

/// The part of a movement at `speed` mm/s to send, so that Android's result is
/// as if there was no acceleration.
fn share(speed: f32) -> f32 {
    if speed <= 0.0 {
        return 1.0;
    }
    let wanted = CURVE[0].1 * speed;
    let segment = CURVE.iter().find(|(limit, gain, offset)| limit.is_infinite() || wanted <= gain * limit + offset);
    let (_, gain, offset) = segment.expect("the last one has no limit");
    (wanted - offset) / gain / speed
}

pub struct Speed {
    factor: f32,
    /// In steps per second.
    speed: f32,
    last: Option<Instant>,
    /// Parts of steps not sent yet.
    rest: (f32, f32),
}

impl Speed {
    pub fn new(factor: f32) -> Self {
        Self { factor, speed: 0.0, last: None, rest: (0.0, 0.0) }
    }

    pub fn even_out(&mut self, x: i32, y: i32, now: Instant) -> (i32, i32) {
        let (x, y) = (x as f32 * self.factor, y as f32 * self.factor);
        match self.last.map(|last| now - last).filter(|pause| *pause < STOP) {
            Some(elapsed) => {
                let elapsed = elapsed.as_secs_f32().max(0.004);
                self.speed += (x.hypot(y) / elapsed - self.speed) * (elapsed / WINDOW).min(1.0);
            }
            None => (self.speed, self.rest) = (0.0, (0.0, 0.0)),
        }
        self.last = Some(now);
        let share = share(self.speed * MM_PER_STEP);
        let whole = |rest: &mut f32, value: f32| {
            let sum = *rest + value * share;
            *rest = sum.fract();
            sum.trunc() as i32
        };
        (whole(&mut self.rest.0, x), whole(&mut self.rest.1, y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Android makes of `speed` mm/s.
    fn android(speed: f32) -> f32 {
        let (_, gain, offset) = CURVE.iter().find(|(limit, ..)| speed <= *limit).unwrap();
        gain * speed + offset
    }

    #[test]
    fn cancels_androids_acceleration() {
        for speed in [5.0, 32.0, 40.0, 80.0, 150.0, 300.0, 1000.0] {
            let result = android(speed * share(speed)) / speed;
            assert!((result - CURVE[0].1).abs() < 0.05, "{result} at {speed}");
        }
        assert!(android(300.0) / 300.0 > 11.0, "without it, quick movements go more than three times as far");
    }

    #[test]
    fn keeps_slow_movement_whole() {
        let mut now = Instant::now();
        for (factor, expected) in [(1.0, 100), (0.5, 50)] {
            let mut speed = Speed::new(factor);
            let sum: i32 = (0..100)
                .map(|_| {
                    now += Duration::from_millis(10);
                    speed.even_out(1, 0, now).0
                })
                .sum();
            assert_eq!(sum, expected);
        }
    }
}
