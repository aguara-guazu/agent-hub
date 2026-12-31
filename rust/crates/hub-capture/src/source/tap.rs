//! What the computer plays, on macOS 14.2 and later: a tap of every process, inside a device that
//! has nothing else. Without permission it gives silence.

use std::ffi::CStr;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread as _, Message};
use objc2_core_audio::{
    AudioHardwareCreateAggregateDevice, AudioHardwareDestroyAggregateDevice, AudioObjectID,
    CATapDescription, kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey,
    kAudioAggregateDeviceUIDKey, kAudioSubTapUIDKey,
};
use objc2_core_foundation::CFDictionary;
use objc2_foundation::{
    NSArray, NSDictionary, NSNumber, NSOperatingSystemVersion, NSProcessInfo, NSString,
};

use super::device::{Listening, check};
use crate::track::{Line, Source};

type Create = unsafe extern "C-unwind" fn(*const CATapDescription, *mut AudioObjectID) -> i32;
type Destroy = unsafe extern "C-unwind" fn(AudioObjectID) -> i32;

pub fn is_supported() -> bool {
    NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(NSOperatingSystemVersion {
        majorVersion: 14,
        minorVersion: 2,
        patchVersion: 0,
    })
}

/// A function that an earlier macOS lacks: linked as the others, the app would not open there.
fn function(name: &CStr) -> Result<NonNull<libc::c_void>, String> {
    // SAFETY: the name ends in zero, and Core Audio stays loaded while the process lives.
    let found = NonNull::new(unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) });
    found.ok_or_else(|| format!("{}: not in this macOS", name.to_string_lossy()))
}

struct Tap {
    id: AudioObjectID,
    destroy: Destroy,
}

impl Tap {
    fn new(description: &CATapDescription) -> Result<Self, String> {
        let create = function(c"AudioHardwareCreateProcessTap")?;
        let destroy = function(c"AudioHardwareDestroyProcessTap")?;
        // SAFETY: the signatures of `AudioHardwareTapping.h`.
        let (create, destroy) = unsafe {
            (
                std::mem::transmute::<NonNull<libc::c_void>, Create>(create),
                std::mem::transmute::<NonNull<libc::c_void>, Destroy>(destroy),
            )
        };
        let mut id = 0;
        // SAFETY: both pointers live until the end of the call.
        check("tap", unsafe { create(description, &raw mut id) })?;
        Ok(Self { id, destroy })
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        // SAFETY: this process created it.
        unsafe { (self.destroy)(self.id) };
    }
}

struct Aggregate(AudioObjectID);

impl Drop for Aggregate {
    fn drop(&mut self) {
        // SAFETY: this process created it.
        unsafe { AudioHardwareDestroyAggregateDevice(self.0) };
    }
}

/// They end in this order.
struct Played {
    listening: Listening,
    _aggregate: Aggregate,
    _tap: Tap,
}

impl Source for Played {
    fn rate(&self) -> Option<u32> {
        self.listening.rate()
    }
}

fn key(name: &CStr) -> Retained<NSString> {
    NSString::from_str(&name.to_string_lossy())
}

fn object<T: Message>(value: &T) -> &AnyObject {
    // SAFETY: every message receiver is an object.
    unsafe { &*std::ptr::from_ref(value).cast::<AnyObject>() }
}

fn aggregate(description: &CATapDescription) -> Result<Aggregate, String> {
    // SAFETY: a property of an object that is alive.
    let uid = unsafe { description.UUID() }.UUIDString();
    let entry: Retained<NSDictionary<NSString, AnyObject>> =
        NSDictionary::from_slices(&[&*key(kAudioSubTapUIDKey)], &[object(&*uid)]);
    let taps = NSArray::from_retained_slice(&[entry]);
    let yes = NSNumber::new_bool(true);
    let name = NSString::from_str("Agent Hub");
    let own = NSString::from_str(&format!("io.craftech.agenthub.recording.{uid}"));
    let keys = [
        key(kAudioAggregateDeviceNameKey),
        key(kAudioAggregateDeviceUIDKey),
        key(kAudioAggregateDeviceTapListKey),
        key(kAudioAggregateDeviceTapAutoStartKey),
        key(kAudioAggregateDeviceIsPrivateKey),
    ];
    let values = [
        object(&*name),
        object(&*own),
        object(&*taps),
        object(&*yes),
        object(&*yes),
    ];
    let properties: Retained<NSDictionary<NSString, AnyObject>> =
        NSDictionary::from_slices(&keys.each_ref().map(|key| &**key), &values);
    let mut device = 0;
    // SAFETY: a dictionary of Foundation is one of Core Foundation, and it lives until the end of
    // the call.
    check("device", unsafe {
        let properties = &*Retained::as_ptr(&properties).cast::<CFDictionary>();
        AudioHardwareCreateAggregateDevice(properties, NonNull::from(&mut device))
    })?;
    Ok(Aggregate(device))
}

pub fn open(line: Line) -> Result<Box<dyn Source>, String> {
    // SAFETY: the initializer of the class, over an object just allocated, and a property of it.
    let description = unsafe {
        let description = CATapDescription::initStereoGlobalTapButExcludeProcesses(
            CATapDescription::alloc(),
            &NSArray::new(),
        );
        description.setPrivate(true);
        description
    };
    let tap = Tap::new(&description)?;
    let aggregate = aggregate(&description)?;
    Ok(Box::new(Played {
        listening: Listening::new(aggregate.0, line)?,
        _aggregate: aggregate,
        _tap: tap,
    }))
}
