//! What a source hears, turned into the file of its track, and how loud it is.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler as _};

use crate::webm::{PACKET, RATE, Webm};

/// `audioBitsPerSecond` of 1.0.3.
const BITS: i32 = 32_000;
#[allow(clippy::cast_possible_truncation)]
const FRAME: usize = (RATE as u64 * PACKET / 1000) as usize;
/// The biggest packet that Opus recommends to expect.
const BIGGEST: usize = 4000;
/// Each tenth of a second the last samples of it are measured.
const MEASURED_EVERY: usize = RATE as usize / 10;
const MEASURED: usize = 2048;

/// The root of the mean of the squares, as `sample` of 1.0.3.
#[derive(Default)]
struct Meter {
    at: usize,
    squares: f64,
    loudest: Option<f64>,
}

impl Meter {
    fn hear(&mut self, samples: &[f32]) {
        for sample in samples {
            if self.at >= MEASURED_EVERY - MEASURED {
                self.squares += f64::from(*sample) * f64::from(*sample);
            }
            self.at += 1;
            if self.at == MEASURED_EVERY {
                #[allow(clippy::cast_precision_loss)]
                let level = (self.squares / MEASURED as f64).sqrt();
                self.loudest = Some(self.loudest.unwrap_or_default().max(level));
                (self.at, self.squares) = (0, 0.0);
            }
        }
    }
}

/// From the samples of each second that a device gives to the ones of Opus.
struct Converter {
    rate: u32,
    fft: Fft<f32>,
    waiting: Vec<f32>,
}

impl Converter {
    fn new(rate: u32) -> Result<Self, String> {
        let chunk = usize::try_from(rate / 50).unwrap_or_default().max(1);
        let fft = Fft::new(rate as usize, RATE as usize, chunk, 1, FixedSync::Input);
        Ok(Self {
            rate,
            fft: fft.map_err(|error| error.to_string())?,
            waiting: Vec::new(),
        })
    }

    fn convert(&mut self, samples: &[f32], converted: &mut Vec<f32>) -> Result<(), String> {
        self.waiting.extend(samples);
        loop {
            let needed = self.fft.input_frames_next();
            if self.waiting.len() < needed {
                return Ok(());
            }
            let chunk = InterleavedSlice::new(&self.waiting, 1, needed);
            let chunk = chunk.map_err(|error| error.to_string())?;
            let made = self.fft.process(&chunk, None);
            converted.extend(made.map_err(|error| error.to_string())?.take_data());
            self.waiting.drain(..needed);
        }
    }

    /// What is still inside comes out behind silence.
    fn end(&mut self, converted: &mut Vec<f32>) -> Result<(), String> {
        let silence = vec![0.0; 2 * self.fft.input_frames_max()];
        self.convert(&silence, converted)
    }
}

pub struct Voice {
    encoder: opus::Encoder,
    converter: Option<Converter>,
    file: Webm,
    /// Less than a packet.
    waiting: Vec<f32>,
    meter: Meter,
}

impl Voice {
    pub fn new() -> Result<Self, String> {
        let failed = |error: opus::Error| error.to_string();
        let mode = opus::Application::Audio;
        let mut encoder = opus::Encoder::new(RATE, opus::Channels::Mono, mode).map_err(failed)?;
        encoder
            .set_bitrate(opus::Bitrate::Bits(BITS))
            .map_err(failed)?;
        let skip = encoder.get_lookahead().map_err(failed)?;
        Ok(Self {
            encoder,
            converter: None,
            file: Webm::new(u16::try_from(skip).unwrap_or_default()),
            waiting: Vec::new(),
            meter: Meter::default(),
        })
    }

    /// `rate` may change with the device.
    pub fn hear(&mut self, samples: &[f32], rate: u32) -> Result<(), String> {
        if self.converter.as_ref().map_or(RATE, |known| known.rate) != rate {
            self.settle()?;
            self.converter = match rate {
                RATE => None,
                rate => Some(Converter::new(rate)?),
            };
        }
        let Some(converter) = &mut self.converter else {
            return self.encode(samples);
        };
        let mut converted = Vec::new();
        converter.convert(samples, &mut converted)?;
        self.encode(&converted)
    }

    fn settle(&mut self) -> Result<(), String> {
        let mut last = Vec::new();
        if let Some(converter) = &mut self.converter {
            converter.end(&mut last)?;
        }
        self.encode(&last)
    }

    fn encode(&mut self, samples: &[f32]) -> Result<(), String> {
        self.meter.hear(samples);
        self.waiting.extend(samples);
        let (frames, rest) = self.waiting.as_chunks::<FRAME>();
        for frame in frames {
            let packet = self.encoder.encode_vec_float(frame, BIGGEST);
            self.file.add(&packet.map_err(|error| error.to_string())?);
        }
        self.waiting = rest.to_vec();
        Ok(())
    }

    /// The loudest moment since the last time.
    pub fn loudest(&mut self) -> Option<f64> {
        self.meter.loudest.take()
    }

    pub fn take(&mut self) -> Vec<u8> {
        self.file.take()
    }

    /// With what was still waiting for a whole packet.
    pub fn end(mut self) -> Result<Vec<u8>, String> {
        self.settle()?;
        if !self.waiting.is_empty() {
            self.encode(&vec![0.0; FRAME - self.waiting.len()])?;
        }
        Ok(self.take())
    }
}
