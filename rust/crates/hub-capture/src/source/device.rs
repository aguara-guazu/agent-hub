//! A device of Core Audio that is heard.

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_core_audio::{
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectPropertySelector, kAudioDevicePropertyNominalSampleRate,
    kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioObjectUnknown,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};

use crate::track::{Line, Source, mono};

pub fn check(step: &str, status: i32) -> Result<(), String> {
    match status {
        0 => Ok(()),
        status => Err(format!("{step}: OSStatus {status}")),
    }
}

fn property<T: Copy + Default>(
    object: AudioObjectID,
    selector: AudioObjectPropertySelector,
) -> Option<T> {
    let address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut value = T::default();
    let mut size = u32::try_from(size_of::<T>()).ok()?;
    // SAFETY: the pointers are of values that live until the end of the call, and `size` is the
    // one of `value`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    (status == 0).then_some(value)
}

fn default_input() -> Option<AudioObjectID> {
    #[allow(clippy::cast_sign_loss)]
    let system = kAudioObjectSystemObject as AudioObjectID;
    let id = property(system, kAudioHardwarePropertyDefaultInputDevice);
    id.filter(|id| *id != kAudioObjectUnknown)
}

/// Listens until it is dropped.
pub struct Listening {
    pub device: AudioObjectID,
    reads: AudioDeviceIOProcID,
    line: *mut Line,
}

unsafe extern "C-unwind" fn read(
    _: AudioObjectID,
    _: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    _: NonNull<AudioTimeStamp>,
    _: NonNull<AudioBufferList>,
    _: NonNull<AudioTimeStamp>,
    line: *mut c_void,
) -> i32 {
    // SAFETY: `line` is the one of `Listening`, that frees it after this function is removed. The
    // list and its first buffer live until this returns.
    let (line, list) = unsafe { (&*line.cast::<Line>(), input.as_ref()) };
    let buffer = &list.mBuffers[0];
    if list.mNumberBuffers == 0 || buffer.mData.is_null() {
        return 0;
    }
    let channels = (buffer.mNumberChannels as usize).max(1);
    let size = buffer.mDataByteSize as usize / size_of::<f32>();
    // SAFETY: a device that others may use gives its samples as `f32`, `size` of them.
    let samples = unsafe { std::slice::from_raw_parts(buffer.mData.cast::<f32>(), size) };
    line.hear(mono(samples, channels));
    0
}

impl Listening {
    pub fn new(device: AudioObjectID, line: Line) -> Result<Self, String> {
        let mut listening = Self {
            device,
            reads: None,
            line: Box::into_raw(Box::new(line)),
        };
        let reads = NonNull::from(&mut listening.reads);
        // SAFETY: `read` has the signature that is asked, and what it is given outlives it.
        check("listen", unsafe {
            AudioDeviceCreateIOProcID(device, Some(read), listening.line.cast(), reads)
        })?;
        // SAFETY: the function was just added to this device.
        check("start", unsafe {
            AudioDeviceStart(device, listening.reads)
        })?;
        Ok(listening)
    }

    pub fn rate(&self) -> Option<u32> {
        let rate: f64 = property(self.device, kAudioDevicePropertyNominalSampleRate)?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(rate as u32)
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        // SAFETY: the function belongs to this device, and nobody else removes it.
        let removed = self.reads.is_none()
            || unsafe {
                AudioDeviceStop(self.device, self.reads);
                AudioDeviceDestroyIOProcID(self.device, self.reads) == 0
            };
        // One that could not be removed may still be called, and then what it reads stays.
        if removed {
            // SAFETY: it came from `Box::into_raw`, and who read it was removed.
            drop(unsafe { Box::from_raw(self.line) });
        }
    }
}

struct Microphone(Listening);

impl Source for Microphone {
    fn rate(&self) -> Option<u32> {
        let is_chosen = default_input() == Some(self.0.device);
        self.0.rate().filter(|_| is_chosen)
    }
}

pub fn microphone(line: Line) -> Result<Box<dyn Source>, String> {
    let device = default_input().ok_or("there is no microphone")?;
    Ok(Box::new(Microphone(Listening::new(device, line)?)))
}
