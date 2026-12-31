//! The permission of the microphone.

use std::sync::Mutex;

use block2::RcBlock;
use objc2::runtime::Bool;
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
use tokio::sync::oneshot;

/// The answer of the person, or the one that they gave before.
pub async fn microphone() -> bool {
    let answer = {
        // SAFETY: a constant of the framework.
        let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
            return false;
        };
        // SAFETY: the kind of media is one of the two that have a permission.
        let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(audio) };
        if status != AVAuthorizationStatus::NotDetermined {
            return status == AVAuthorizationStatus::Authorized;
        }
        let (tell, answer) = oneshot::channel();
        let tell = Mutex::new(Some(tell));
        let answered = RcBlock::new(move |allowed: Bool| {
            let tell = tell.lock().ok().and_then(|mut tell| tell.take());
            if let Some(tell) = tell {
                let _ = tell.send(allowed.as_bool());
            }
        });
        // SAFETY: as above, and the system keeps the block until it calls it.
        unsafe {
            AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &answered);
        }
        answer
    };
    answer.await.unwrap_or(false)
}
