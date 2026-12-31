//! `navigation.ts`: what the app asks the interface to open, from a notification or the tray. Only
//! the routes of a list, and one of them waits while the interface is not listening.

use std::sync::Mutex;

use crate::lock;

fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    let hex = |group: &str| {
        group
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12])
        && groups.iter().all(|group| hex(group))
}

fn is_name(text: &str) -> bool {
    (1..=80).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// No addresses, fragments nor other queries.
pub fn is_allowed(route: &str) -> bool {
    let after = |start: &str| route.strip_prefix(start);
    matches!(route, "/deliveries" | "/schedules" | "/settings" | "/home")
        || [
            "/assistants?notice=",
            "/assistants?project=",
            "/assistants/",
        ]
        .iter()
        .any(|start| after(start).is_some_and(is_uuid))
        || ["/deliveries/", "/schedules?focus="]
            .iter()
            .any(|start| after(start).is_some_and(is_name))
}

#[derive(Default)]
struct Listening {
    attached: bool,
    pending: Option<String>,
}

pub struct Navigation {
    send: Box<dyn Fn(&str) + Send + Sync>,
    state: Mutex<Listening>,
}

impl Navigation {
    pub fn new(send: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            send: Box::new(send),
            state: Mutex::default(),
        }
    }

    /// The interface said that it is ready since the page was last loaded.
    pub fn is_listening(&self) -> bool {
        lock(&self.state).attached
    }

    /// `false` when the route is not in the list. Only the last one waits.
    pub fn request(&self, route: &str) -> bool {
        if !is_allowed(route) {
            return false;
        }
        let mut state = lock(&self.state);
        if state.attached {
            drop(state);
            (self.send)(route);
        } else {
            state.pending = Some(route.to_owned());
        }
        true
    }

    /// The interface listens: gives the route that was waiting.
    pub fn attach(&self) -> Option<String> {
        let mut state = lock(&self.state);
        state.attached = true;
        state.pending.take()
    }

    /// The page loads again.
    pub fn detach(&self) {
        lock(&self.state).attached = false;
    }
}
