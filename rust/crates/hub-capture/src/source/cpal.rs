//! The devices of Windows and the microphone of Linux.

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{
    Data, Device, ErrorKind, FromSample, Sample as _, SampleFormat, SizedSample,
    SupportedStreamConfig,
};

use crate::track::{Line, Source, mono};

struct Playing {
    _stream: cpal::Stream,
    rate: u32,
}

impl Source for Playing {
    fn rate(&self) -> Option<u32> {
        Some(self.rate)
    }
}

fn read<T: SizedSample>(data: &Data, channels: usize) -> Vec<f32>
where
    f32: FromSample<T>,
{
    let samples = data.as_slice::<T>().unwrap_or_default();
    let samples: Vec<f32> = samples
        .iter()
        .map(|sample| f32::from_sample(*sample))
        .collect();
    mono(&samples, channels)
}

fn heard(data: &Data, channels: usize) -> Vec<f32> {
    match data.sample_format() {
        SampleFormat::F32 => read::<f32>(data, channels),
        SampleFormat::F64 => read::<f64>(data, channels),
        SampleFormat::I8 => read::<i8>(data, channels),
        SampleFormat::I16 => read::<i16>(data, channels),
        SampleFormat::I24 => read::<cpal::I24>(data, channels),
        SampleFormat::I32 => read::<i32>(data, channels),
        SampleFormat::U8 => read::<u8>(data, channels),
        SampleFormat::U16 => read::<u16>(data, channels),
        SampleFormat::U32 => read::<u32>(data, channels),
        _ => Vec::new(),
    }
}

fn listen(
    device: &Device,
    config: &SupportedStreamConfig,
    line: Line,
) -> Result<Box<dyn Source>, String> {
    let channels = usize::from(config.channels()).max(1);
    let broken = line.clone();
    let stream = device.build_input_stream_raw(
        config.config(),
        config.sample_format(),
        move |data, _| line.hear(heard(data, channels)),
        move |error| {
            // It goes on with these.
            let goes_on = matches!(
                error.kind(),
                ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied | ErrorKind::Xrun
            );
            if !goes_on {
                broken.broken(error.to_string());
            }
        },
        None,
    );
    let stream = stream.map_err(|error| error.to_string())?;
    stream.play().map_err(|error| error.to_string())?;
    Ok(Box::new(Playing {
        _stream: stream,
        rate: config.sample_rate(),
    }))
}

pub fn microphone(line: Line) -> Result<Box<dyn Source>, String> {
    let device = cpal::default_host().default_input_device();
    let device = device.ok_or("there is no microphone")?;
    let config = device.default_input_config();
    listen(&device, &config.map_err(|error| error.to_string())?, line)
}

/// An output that is heard gives what it plays.
#[cfg(windows)]
pub fn played(line: Line) -> Result<Box<dyn Source>, String> {
    let device = cpal::default_host().default_output_device();
    let device = device.ok_or("there is no output")?;
    let config = device.default_output_config();
    listen(&device, &config.map_err(|error| error.to_string())?, line)
}
