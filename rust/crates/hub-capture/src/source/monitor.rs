//! What the computer plays on Linux, through the programs of its sound server.

use hub_desktop::monitor::{Monitor, Programs, open};
use tokio::runtime::Handle;

use crate::track::{Line, Source};

/// The one that the programs are asked for.
const RATE: u32 = 16_000;

struct Playing(#[allow(dead_code)] Monitor);

impl Source for Playing {
    fn rate(&self) -> Option<u32> {
        Some(RATE)
    }
}

/// A piece may end in the middle of a sample.
fn samples(odd: &mut Vec<u8>, bytes: &[u8]) -> Vec<f32> {
    odd.extend(bytes);
    let (pairs, rest) = odd.as_chunks::<2>();
    let samples = pairs
        .iter()
        .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32_768.0);
    let (samples, rest) = (samples.collect(), rest.to_vec());
    *odd = rest;
    samples
}

/// Called where there are tasks: the programs are read by one.
pub fn opener() -> impl Fn(Line) -> Result<Box<dyn Source>, String> + Send {
    let tasks = Handle::try_current();
    move |line| {
        let tasks = tasks.as_ref().map_err(ToString::to_string)?;
        let _entered = tasks.enter();
        let (lost, mut odd) = (line.clone(), Vec::new());
        let heard = move |bytes: &[u8]| line.hear(samples(&mut odd, bytes));
        let ended = move || {
            lost.broken("Output monitor unavailable (parec / pw-record)".to_owned());
        };
        let monitor = open(Programs::default(), heard, ended);
        Ok(Box::new(Playing(monitor)))
    }
}
