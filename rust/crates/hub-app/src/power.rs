//! `powerMonitor`: the computer wakes up, its screen is unlocked, or the session of the person ends.

use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moment {
    Woke,
    /// macOS and Windows.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Unlocked,
    /// Windows. The process is ended when what is told returns.
    #[cfg_attr(not(windows), allow(dead_code))]
    SessionEnds,
}

pub type Tell = Arc<dyn Fn(Moment) + Send + Sync>;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn watch(_: &tauri::WebviewWindow, tell: &Tell) {
    use std::ptr::NonNull;

    use block2::RcBlock;
    use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};
    use objc2_foundation::{NSDistributedNotificationCenter, NSNotification, NSString};

    let told = |moment: Moment| {
        let tell = tell.clone();
        RcBlock::new(move |_: NonNull<NSNotification>| tell(moment))
    };
    let unlocked = NSString::from_str("com.apple.screenIsUnlocked");
    // SAFETY: the name is a constant of the framework, and without a queue each block runs in the
    // thread that tells it. The blocks may go to any thread, and the observers live as long as the
    // process, that forgets them.
    unsafe {
        std::mem::forget(
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidWakeNotification),
                    None,
                    None,
                    &told(Moment::Woke),
                ),
        );
        std::mem::forget(
            NSDistributedNotificationCenter::defaultCenter()
                .addObserverForName_object_queue_usingBlock(
                    Some(&unlocked),
                    None,
                    None,
                    &told(Moment::Unlocked),
                ),
        );
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub fn watch(window: &tauri::WebviewWindow, tell: &Tell) {
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::RemoteDesktop::{
        NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
    };
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        PBT_APMRESUMEAUTOMATIC, WM_ENDSESSION, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE,
        WTS_SESSION_UNLOCK,
    };

    static TELL: OnceLock<Tell> = OnceLock::new();

    unsafe extern "system" fn listen(
        window: HWND,
        message: u32,
        what: WPARAM,
        more: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        let moment = match message {
            WM_POWERBROADCAST if what == PBT_APMRESUMEAUTOMATIC as usize => Some(Moment::Woke),
            WM_WTSSESSION_CHANGE if what == WTS_SESSION_UNLOCK as usize => Some(Moment::Unlocked),
            WM_ENDSESSION if what != 0 => Some(Moment::SessionEnds),
            _ => None,
        };
        if let (Some(moment), Some(tell)) = (moment, TELL.get()) {
            tell(moment);
        }
        // SAFETY: the arguments are the ones that the system gave to this function.
        unsafe { DefSubclassProc(window, message, what, more) }
    }

    let _ = TELL.set(tell.clone());
    if let Ok(handle) = window.hwnd() {
        // SAFETY: the window is of this thread, which is the one of its messages, and the function
        // lives as long as the process.
        unsafe {
            SetWindowSubclass(handle.0.cast(), Some(listen), 1, 0);
            WTSRegisterSessionNotification(handle.0.cast(), NOTIFY_FOR_THIS_SESSION);
        }
    }
}

/// `PrepareForSleep(false)` of logind. Without a bus nothing is told, and the clocks go on alone.
#[cfg(target_os = "linux")]
pub fn watch(_: &tauri::WebviewWindow, tell: &Tell) {
    let tell = tell.clone();
    let listening = std::thread::Builder::new().name("power".to_owned());
    let _ = listening.spawn(move || {
        let listen = || -> zbus::Result<()> {
            let bus = zbus::blocking::Connection::system()?;
            let logind = zbus::blocking::Proxy::new(
                &bus,
                "org.freedesktop.login1",
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
            )?;
            for signal in logind.receive_signal("PrepareForSleep")? {
                if !signal.body().deserialize::<bool>()? {
                    tell(Moment::Woke);
                }
            }
            Ok(())
        };
        let _ = listen();
    });
}
