//! Small questions to the system without an answer in the standard library.

use std::path::PathBuf;

/// `userInfo().homedir`: of the account, whatever `HOME` says.
#[cfg(unix)]
#[allow(unsafe_code)]
pub fn account_home() -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt as _;

    // SAFETY: the structure holds integers and pointers, valid as zeros.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    let mut texts = vec![0; 16 * 1024];
    // SAFETY: the four pointers live through the call, and `texts` goes with its length.
    let failed = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &raw mut entry,
            texts.as_mut_ptr(),
            texts.len(),
            &raw mut found,
        )
    };
    if failed != 0 || found.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: a text ended in zero inside `texts`, which is still alive.
    let home = unsafe { CStr::from_ptr(entry.pw_dir) };
    Some(OsStr::from_bytes(home.to_bytes()).into())
}

#[cfg(windows)]
pub fn account_home() -> Option<PathBuf> {
    std::env::home_dir()
}

/// `os.release()`.
#[cfg(unix)]
pub fn release() -> String {
    let name = rustix::system::uname();
    name.release().to_string_lossy().into_owned()
}

#[cfg(windows)]
pub fn release() -> String {
    hub_gateway::platform::release()
}

/// To the clipboard of the system.
#[cfg(not(target_os = "linux"))]
pub fn copy(text: &str) {
    let _ = arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text));
}

/// Leaves the text to the manager of the clipboard, since the app may end right after it.
#[cfg(target_os = "linux")]
pub fn copy(text: &str) {
    let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
    clipboard.set_text(text);
    clipboard.store();
}

/// Opens an address or a file in its program.
pub fn open(target: impl AsRef<std::ffi::OsStr>) -> Result<(), String> {
    open::that_detached(target).map_err(|error| error.to_string())
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub mod macos {
    //! The parts of `NSApplication` that Tauri does not give.

    use std::sync::OnceLock;

    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::{MainThreadMarker, sel};
    use objc2_app_kit::{
        NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSApplicationTerminateReply,
    };
    use objc2_foundation::NSString;

    type Asked = Box<dyn Fn() -> bool + Send + Sync>;

    static ASKED: OnceLock<Asked> = OnceLock::new();

    extern "C-unwind" fn should_terminate(
        _: &AnyObject,
        _: Sel,
        _: &AnyObject,
    ) -> NSApplicationTerminateReply {
        if ASKED.get().is_none_or(|asked| asked()) {
            NSApplicationTerminateReply::TerminateNow
        } else {
            NSApplicationTerminateReply::TerminateCancel
        }
    }

    /// `asked` runs when the system wants the app to end (the end of the session, another program,
    /// Command-Q), and says whether it may end now. Without it Tauri ends at once, with the core
    /// and the daemon running.
    pub fn before_terminate(asked: impl Fn() -> bool + Send + Sync + 'static) {
        let Some(thread) = MainThreadMarker::new() else {
            return;
        };
        let Some(delegate) = NSApplication::sharedApplication(thread).delegate() else {
            return;
        };
        let _ = ASKED.set(Box::new(asked));
        let delegate: &AnyObject = delegate.as_ref();
        let class: *const AnyClass = delegate.class();
        // SAFETY: the function has the arguments of the selector, that are the ones of the types:
        // an unsigned integer from an object, a selector and an object. The class is the one of a
        // live object, and adding a method that it lacks changes no other.
        unsafe {
            let function = std::mem::transmute::<
                extern "C-unwind" fn(&AnyObject, Sel, &AnyObject) -> NSApplicationTerminateReply,
                Imp,
            >(should_terminate);
            objc2::ffi::class_addMethod(
                class.cast_mut(),
                sel!(applicationShouldTerminate:),
                function,
                c"Q@:@".as_ptr(),
            );
        }
    }

    /// Only in the main thread. Return is the default button and Escape the one that cancels.
    pub fn alert(dialog: &hub_desktop::lifecycle::Dialog, thread: MainThreadMarker) -> usize {
        // An app without a place in the Dock does not come to the front on its own.
        NSApplication::sharedApplication(thread).activate();
        let alert = NSAlert::new(thread);
        alert.setAlertStyle(NSAlertStyle::Informational);
        alert.setMessageText(&NSString::from_str(&dialog.message));
        alert.setInformativeText(&NSString::from_str(&dialog.detail));
        for (at, label) in dialog.buttons.iter().enumerate() {
            let button = alert.addButtonWithTitle(&NSString::from_str(label));
            let key = match at {
                at if at == dialog.default => "\r",
                at if at == dialog.cancel => "\u{1b}",
                _ => "",
            };
            button.setKeyEquivalent(&NSString::from_str(key));
        }
        let answer = alert.runModal() - NSAlertFirstButtonReturn;
        usize::try_from(answer).unwrap_or(dialog.cancel)
    }
}
