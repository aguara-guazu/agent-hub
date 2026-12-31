//! The notifications of the system, with what their click does.

pub type Click = Box<dyn Fn() + Send + Sync>;

/// An error means that it is not shown.
pub fn show(title: &str, body: &str, click: Option<Click>) -> Result<(), String> {
    system::show(title, body, click)
}

/// Before the first one.
pub fn prepare() {
    #[cfg(target_os = "macos")]
    system::prepare();
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod system {
    use std::collections::VecDeque;
    use std::sync::{Mutex, PoisonError};

    use block2::{DynBlock, RcBlock};
    use objc2::rc::Retained;
    use objc2::runtime::{Bool, ProtocolObject};
    use objc2::{AnyThread, define_class, msg_send};
    use objc2_foundation::{NSBundle, NSError, NSObject, NSObjectProtocol, NSString, NSUUID};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
        UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
        UNNotificationRequest, UNNotificationResponse, UNUserNotificationCenter,
        UNUserNotificationCenterDelegate,
    };

    use super::Click;

    /// The last ones: one that stays in the notification center still takes a click.
    const KEPT: usize = 20;
    static CLICKS: Mutex<VecDeque<(String, Click)>> = Mutex::new(VecDeque::new());

    fn clicked(id: &str) {
        let mut clicks = CLICKS.lock().unwrap_or_else(PoisonError::into_inner);
        let at = clicks.iter().position(|(known, _)| known == id);
        let click = at.and_then(|at| clicks.remove(at));
        drop(clicks);
        if let Some((_, click)) = click {
            click();
        }
    }

    define_class!(
        // SAFETY: the superclass has no rules for those that inherit it, and there is no `Drop`.
        #[unsafe(super(NSObject))]
        struct Listener;

        unsafe impl NSObjectProtocol for Listener {}

        unsafe impl UNUserNotificationCenterDelegate for Listener {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _: &UNUserNotificationCenter,
                _: &UNNotification,
                done: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                let banner = UNNotificationPresentationOptions::Banner;
                done.call((banner | UNNotificationPresentationOptions::List,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive(
                &self,
                _: &UNUserNotificationCenter,
                response: &UNNotificationResponse,
                done: &DynBlock<dyn Fn()>,
            ) {
                // SAFETY: a constant of the framework.
                let click = unsafe { UNNotificationDefaultActionIdentifier };
                if &*response.actionIdentifier() == click {
                    clicked(&response.notification().request().identifier().to_string());
                }
                done.call(());
            }
        }
    );

    /// Out of a bundle the center raises an exception.
    fn has_center() -> bool {
        NSBundle::mainBundle().bundleIdentifier().is_some()
    }

    /// Clicks on the notifications of an earlier start arrive as soon as the app opens.
    pub fn prepare() {
        if !has_center() {
            return;
        }
        // SAFETY: the initializer of `NSObject`, over an object just allocated.
        let listener: Retained<Listener> = unsafe { msg_send![Listener::alloc(), init] };
        let center = UNUserNotificationCenter::currentNotificationCenter();
        center.setDelegate(Some(ProtocolObject::from_ref(&*listener)));
        // The center does not keep it, and it is needed while the process lives.
        std::mem::forget(listener);
    }

    pub fn show(title: &str, body: &str, click: Option<Click>) -> Result<(), String> {
        if !has_center() {
            return Err("this process is not an app of the system".to_owned());
        }
        let id = NSUUID::UUID().UUIDString();
        if let Some(click) = click {
            let mut clicks = CLICKS.lock().unwrap_or_else(PoisonError::into_inner);
            clicks.push_back((id.to_string(), click));
            if clicks.len() > KEPT {
                clicks.pop_front();
            }
        }
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        let request =
            UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
        // The system asks the person only the first time.
        let allowed = RcBlock::new(move |allowed: Bool, _: *mut NSError| {
            if allowed.as_bool() {
                UNUserNotificationCenter::currentNotificationCenter()
                    .addNotificationRequest_withCompletionHandler(&request, None);
            }
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert,
                &allowed,
            );
        Ok(())
    }
}

#[cfg(windows)]
mod system {
    use tauri_winrt_notification::Toast;

    use super::Click;

    /// `appId`: the shortcut of the installer carries it, and Windows asks for it.
    const APP: &str = "io.craftech.agenthub";

    pub fn show(title: &str, body: &str, click: Option<Click>) -> Result<(), String> {
        let mut toast = Toast::new(APP).title(title).text1(body);
        if let Some(click) = click {
            toast = toast.on_activated(move |_| {
                click();
                Ok(())
            });
        }
        toast.show().map_err(|error| error.to_string())
    }
}

#[cfg(target_os = "linux")]
mod system {
    use notify_rust::Notification;

    use super::Click;

    pub fn show(title: &str, body: &str, click: Option<Click>) -> Result<(), String> {
        let mut notification = Notification::new();
        notification
            .appname(crate::facts::APP_NAME)
            .icon("agent-hub")
            .summary(title)
            .body(body);
        if click.is_some() {
            notification.action("default", "default");
        }
        // It asks the bus and waits for its answer, and then for the click.
        let shown = std::thread::Builder::new().name("notification".to_owned());
        let shown = shown.spawn(move || {
            let Ok(shown) = notification.show() else {
                return;
            };
            if let Some(click) = click {
                shown.wait_for_action(|action| {
                    if action == "default" {
                        click();
                    }
                });
            }
        });
        shown.map(|_| ()).map_err(|error| error.to_string())
    }
}
