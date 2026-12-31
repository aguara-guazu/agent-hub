//! What two models need to know of a sound: how much of each tone it has at each moment.

use std::f64::consts::PI;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

pub const RATE: usize = 16_000;

/// A scale of tones, from hertz and back.
pub struct Scale {
    pub to: fn(f64) -> f64,
    pub from: fn(f64) -> f64,
    /// Whether a wide band counts as much as a narrow one.
    pub even: bool,
}

/// The first bin of a band and how much it takes of each one from there.
struct Band(usize, Vec<f32>);

pub struct Ear {
    window: Vec<f64>,
    transform: Arc<dyn Fft<f64>>,
    bins: usize,
    bands: Vec<Band>,
}

impl Ear {
    /// `frame` samples are looked at each time, over a transform of `size`.
    pub fn new(frame: usize, size: usize, bands: usize, scale: &Scale) -> Self {
        let bins = size / 2 + 1;
        let highest = (RATE / 2) as f64;
        let (low, high) = ((scale.to)(0.0), (scale.to)(highest));
        let step = (high - low) / (bands + 1) as f64;
        let edge = |index: usize| (scale.from)(low + step * index as f64);
        let band = |index: usize| {
            let (from, peak, to) = (edge(index), edge(index + 1), edge(index + 2));
            let height = if scale.even { 2.0 / (to - from) } else { 1.0 };
            let takes = |bin: usize| {
                let tone = highest / (bins - 1) as f64 * bin as f64;
                let up = -(from - tone) / (peak - from);
                let down = (to - tone) / (to - peak);
                (up.min(down).max(0.0) * height) as f32
            };
            let takes: Vec<f32> = (0..bins).map(takes).collect();
            let first = takes.iter().position(|takes| *takes > 0.0);
            let last = takes.iter().rposition(|takes| *takes > 0.0);
            let some = first
                .zip(last)
                .and_then(|(first, last)| takes.get(first..=last));
            Band(first.unwrap_or_default(), some.unwrap_or_default().to_vec())
        };
        let turn = |index: usize| (2.0 * PI * index as f64 / frame as f64).cos();
        Self {
            window: (0..frame).map(|index| 0.5 - 0.5 * turn(index)).collect(),
            transform: FftPlanner::new().plan_fft_forward(size),
            bins,
            bands: (0..bands).map(band).collect(),
        }
    }

    /// How much of each band there is where `wave` starts. `force` is taken of the square of
    /// each bin, that is rounded where the versions before round it.
    pub fn hear(&self, wave: &[f64], force: fn(f32) -> f32) -> impl Iterator<Item = f32> {
        let mut bins = vec![Complex::new(0.0, 0.0); self.transform.len()];
        for (bin, (sample, weight)) in bins.iter_mut().zip(wave.iter().zip(&self.window)) {
            bin.re = sample * weight;
        }
        self.transform.process(&mut bins);
        let forces = bins.iter().take(self.bins);
        let forces: Vec<f32> = forces.map(|bin| force(bin.norm_sqr() as f32)).collect();
        self.bands.iter().map(move |Band(first, takes)| {
            let part = forces.iter().skip(*first);
            takes.iter().zip(part).map(|(a, b)| a * b).sum()
        })
    }
}
