use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, OnceLock},
};

use hbb_common::config::APP_NAME;
use hbb_common::{log, ResultType};

static NOTIFICATIONS: OnceLock<Option<Arc<NotificationQueue>>> = OnceLock::new();
static SHARING: SharingNotifications = SharingNotifications::new(queue_notification);

#[derive(Default)]
struct NotificationQueue {
    pending: Mutex<VecDeque<bool>>,
    ready: Condvar,
}

impl NotificationQueue {
    fn push(&self, active: bool) {
        let mut pending = self.pending.lock().unwrap();
        // Keep the next undelivered transition and the current state. A slow
        // desktop notifier must not drop the final stop or replay a long burst.
        if pending.len() == 2 {
            pending.pop_back();
        }
        if pending.back() != Some(&active) {
            pending.push_back(active);
        }
        self.ready.notify_one();
    }

    fn next(&self, sharing_announced: bool) -> Option<bool> {
        let mut pending = self
            .ready
            .wait_while(self.pending.lock().unwrap(), |queue| queue.is_empty())
            .unwrap();
        if pending.back() == Some(&true) {
            // A queued reconnect supersedes an undelivered stop. Send the
            // current start if the desktop still needs to announce sharing.
            pending.clear();
            return (!sharing_announced).then_some(true);
        }
        pending.pop_front()
    }

    fn run(&self) {
        let mut sharing_announced = false;
        loop {
            if let Some(active) = self.next(sharing_announced) {
                match show_activity(active) {
                    Ok(()) => sharing_announced = active,
                    Err(err) => log::warn!("Could not show screen sharing notification: {err}"),
                }
            }
        }
    }
}

struct SharingNotifications {
    active: Mutex<usize>,
    notify: fn(bool),
}

impl SharingNotifications {
    const fn new(notify: fn(bool)) -> Self {
        Self {
            active: Mutex::new(0),
            notify,
        }
    }

    fn start(&self) -> DesktopSharing<'_> {
        let mut active = self.active.lock().unwrap();
        *active += 1;
        if *active == 1 {
            (self.notify)(true);
        }
        DesktopSharing(self)
    }
}

pub(crate) struct DesktopSharing<'a>(&'a SharingNotifications);

impl DesktopSharing<'static> {
    pub(crate) fn start() -> Self {
        SHARING.start()
    }
}

impl Drop for DesktopSharing<'_> {
    fn drop(&mut self) {
        let mut active = self.0.active.lock().unwrap();
        *active -= 1;
        if *active == 0 {
            (self.0.notify)(false);
        }
    }
}

fn queue_notification(active: bool) {
    let queue = NOTIFICATIONS.get_or_init(|| {
        let queue = Arc::new(NotificationQueue::default());
        let worker_queue = queue.clone();
        let worker = std::thread::Builder::new()
            .name("host-notifications".into())
            .spawn(move || worker_queue.run());
        match worker {
            Ok(_) => Some(queue),
            Err(err) => {
                log::warn!("Could not start screen sharing notifications: {err}");
                None
            }
        }
    });
    if let Some(queue) = queue {
        queue.push(active);
    }
}

fn show_activity(active: bool) -> ResultType<()> {
    let app = APP_NAME.read().unwrap().clone();
    let status = if active { "Connected" } else { "Disconnected" };
    let text = format!(
        "{} · {}",
        crate::lang::translate("Share screen".into()),
        crate::lang::translate(status.into()),
    );
    show(&app, &text, active)
}

#[cfg(target_os = "windows")]
fn show(app: &str, text: &str, _active: bool) -> ResultType<()> {
    use tauri_winrt_notification::Toast;

    // Use the same notifier identity as the portable launcher's update notifications.
    Toast::new(Toast::POWERSHELL_APP_ID)
        .title(app)
        .text1(text)
        .show()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn show(app: &str, text: &str, _active: bool) -> ResultType<()> {
    use dbus::arg::{PropMap, Variant};
    use std::time::Duration;

    let connection = dbus::blocking::Connection::new_session()?;
    if crate::platform::linux::is_flatpak() {
        let portal = connection.with_proxy(
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            Duration::from_secs(2),
        );
        let mut notification = PropMap::new();
        notification.insert("title".into(), Variant(Box::new(app.to_owned())));
        notification.insert("body".into(), Variant(Box::new(text.to_owned())));
        // Use a distinct ID so the portal presents each transition separately.
        let id = hbb_common::uuid::Uuid::new_v4().to_string();
        let _: () = portal.method_call(
            "org.freedesktop.portal.Notification",
            "AddNotification",
            (id, notification),
        )?;
        return Ok(());
    }
    let notifications = connection.with_proxy(
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        Duration::from_secs(2),
    );
    let _: (u32,) = notifications.method_call(
        "org.freedesktop.Notifications",
        "Notify",
        (
            app,
            0u32,
            "subnetdesk",
            app,
            text,
            Vec::<String>::new(),
            PropMap::new(),
            -1i32,
        ),
    )?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn show(app: &str, text: &str, active: bool) -> ResultType<()> {
    crate::platform::show_host_notification(app, text, active)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_sessions_notify_only_when_sharing_starts_or_ends() {
        static EVENTS: Mutex<Vec<bool>> = Mutex::new(Vec::new());
        let notifications = SharingNotifications::new(|active| {
            EVENTS.lock().unwrap().push(active);
        });

        let first = notifications.start();
        let second = notifications.start();
        drop(first);
        let reconnected = notifications.start();
        drop(second);
        assert_eq!(*EVENTS.lock().unwrap(), [true]);

        drop(reconnected);
        assert_eq!(*EVENTS.lock().unwrap(), [true, false]);
    }

    #[test]
    fn slow_delivery_preserves_the_first_start_and_latest_stop() {
        let queue = NotificationQueue::default();
        queue.push(true);
        for _ in 0..32 {
            queue.push(false);
            queue.push(true);
        }
        queue.push(false);
        assert_eq!(*queue.pending.lock().unwrap(), VecDeque::from([true, false]));
    }

    #[test]
    fn slow_delivery_does_not_leave_an_old_start_as_the_final_notice() {
        let queue = NotificationQueue::default();
        for _ in 0..10 {
            queue.push(false);
            queue.push(true);
        }
        queue.push(false);
        assert_eq!(*queue.pending.lock().unwrap(), VecDeque::from([false]));
    }

    #[test]
    fn a_reconnect_drops_an_intermediate_stop_before_delivery() {
        let queue = NotificationQueue::default();
        queue.push(true);
        queue.push(false);
        queue.push(true);
        assert_eq!(*queue.pending.lock().unwrap(), VecDeque::from([true]));
    }

    #[test]
    fn a_reconnect_skips_an_undelivered_stop_after_sharing_was_announced() {
        let queue = NotificationQueue::default();
        queue.push(true);
        assert_eq!(queue.next(false), Some(true));

        queue.push(false);
        queue.push(true);
        assert_eq!(queue.next(true), None);
        assert!(queue.pending.lock().unwrap().is_empty());

        queue.push(false);
        assert_eq!(queue.next(true), Some(false));
        queue.push(true);
        queue.push(false);
        assert_eq!(queue.next(false), Some(true));
        assert_eq!(queue.next(true), Some(false));
    }

    #[test]
    fn a_reconnect_announces_the_active_session_after_a_failed_start_notice() {
        let queue = NotificationQueue::default();
        queue.push(true);
        assert_eq!(queue.next(false), Some(true));

        // The start was rejected while the viewer disconnected and reconnected.
        queue.push(false);
        queue.push(true);
        assert_eq!(queue.next(false), Some(true));
        assert!(queue.pending.lock().unwrap().is_empty());

        queue.push(false);
        assert_eq!(queue.next(true), Some(false));
    }
}
