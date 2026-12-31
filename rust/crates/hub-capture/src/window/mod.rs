//! `desktopCapturer` and `x11-speaker-window.py`: the windows of the other programs and the picture
//! of one of them.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos;
#[cfg(any(windows, test))]
mod once;
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows;

use hub_desktop::BoxFuture;
use hub_desktop::modules::transcriptions::speakers::screens::{Screens, Unavailable, Window};
use hub_desktop::modules::transcriptions::speakers::view::Frame;

#[cfg(target_os = "linux")]
use self::linux as system;
#[cfg(target_os = "macos")]
use self::macos as system;
#[cfg(windows)]
use self::windows as system;

/// The windows of this computer. Asking for them may make macOS ask the person for a permission.
pub struct SystemScreens;

/// The calls of the system wait, so they are made apart.
async fn apart<T: Send + 'static>(
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Result<T, Unavailable> {
    let done = tokio::task::spawn_blocking(work).await;
    done.ok().flatten().ok_or(Unavailable)
}

impl Screens for SystemScreens {
    fn windows(&self) -> BoxFuture<'_, Result<Vec<Window>, Unavailable>> {
        Box::pin(apart(system::windows))
    }

    fn picture(&self, id: u64) -> BoxFuture<'_, Result<Frame, Unavailable>> {
        Box::pin(apart(move || system::picture(id)))
    }
}
