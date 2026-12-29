//! Stored vectors are little-endian binary16; query vectors stay binary32.

use half::f16;

/// Unit-length copy; a zero vector stays zero. The norm is accumulated in binary64.
pub fn normalized(values: &[f64]) -> Vec<f32> {
    let norm = values.iter().fold(0f64, |sum, x| sum + x * x).sqrt();
    values
        .iter()
        .map(|x| if norm > 0.0 { (x / norm) as f32 } else { 0.0 })
        .collect()
}

pub fn pack(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|x| f16::from_f32(*x).to_le_bytes())
        .collect()
}

pub fn unpack(blob: &[u8]) -> impl Iterator<Item = f32> + '_ {
    blob.as_chunks::<2>()
        .0
        .iter()
        .map(|pair| f16::from_le_bytes(*pair).to_f32())
}

/// Normalized storage form of an embedding.
pub fn stored(values: &[f64]) -> Vec<u8> {
    pack(&normalized(values))
}
