//! The devices of each system.

#[cfg(not(target_os = "macos"))]
mod cpal;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod device;
#[cfg(target_os = "linux")]
mod monitor;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod permission;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod screen;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod tap;

use crate::track::Input;

/// Asks the person the first time, on macOS. The other systems answer when the device opens.
pub async fn microphone_allowed() -> bool {
    #[cfg(target_os = "macos")]
    {
        permission::microphone().await
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

pub fn microphone() -> Input {
    #[cfg(target_os = "macos")]
    let open = device::microphone;
    #[cfg(not(target_os = "macos"))]
    let open = cpal::microphone;
    Input {
        open: Box::new(open),
        waits: false,
    }
}

/// What the computer plays, never the microphone.
pub fn system() -> Input {
    #[cfg(target_os = "macos")]
    let open = |line| match tap::is_supported() {
        true => tap::open(line),
        false => screen::open(line),
    };
    #[cfg(windows)]
    let open = cpal::played;
    #[cfg(target_os = "linux")]
    let open = monitor::opener();
    Input {
        open: Box::new(open),
        // An output that is suspended may take minutes to give its first sample.
        waits: cfg!(target_os = "linux"),
    }
}
