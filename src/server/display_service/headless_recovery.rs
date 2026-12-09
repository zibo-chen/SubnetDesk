use std::time::{Duration, Instant};

const RETRY_INTERVAL: Duration = Duration::from_secs(10);

pub(super) fn has_capturable_virtual_display(
    capture_names: impl IntoIterator<Item = String>,
    virtual_names: &[String],
) -> bool {
    capture_names.into_iter().any(|capture| {
        virtual_names
            .iter()
            .any(|name| capture.trim_end_matches('\0').eq_ignore_ascii_case(name))
    })
}

/// Serialised by the display service, including the driver operation itself.
/// A successful plug can remain invisible while an RDP session is disconnected.
/// Keep waiting while the driver is still present in Windows.
#[derive(Default)]
pub(super) struct HeadlessRecovery {
    last_attempt: Option<Instant>,
    awaiting_display_checked_at: Option<Instant>,
}

impl HeadlessRecovery {
    pub(super) fn should_plug(
        &mut self,
        now: Instant,
        missing: bool,
        session_disconnected: bool,
        virtual_display_visible: impl FnOnce() -> bool,
        driver_missing: impl FnOnce() -> bool,
    ) -> bool {
        // Plugging in a monitor cannot reactivate a disconnected Windows session.
        if session_disconnected {
            return false;
        }
        if !missing {
            // A briefly restored RDP or physical display does not confirm that
            // Windows has started exposing the virtual output we requested.
            if self.awaiting_display_checked_at.is_some() && virtual_display_visible() {
                self.awaiting_display_checked_at = None;
            }
            return false;
        }
        if self
            .last_attempt
            .is_some_and(|last| now.duration_since(last) < RETRY_INTERVAL)
        {
            return false;
        }
        if let Some(last_check) = &mut self.awaiting_display_checked_at {
            if now.duration_since(*last_check) < RETRY_INTERVAL {
                return false;
            }
            *last_check = now;
            if !driver_missing() {
                return false;
            }
            self.awaiting_display_checked_at = None;
        }
        true
    }

    pub(super) fn plugged(&mut self, now: Instant, success: bool) {
        self.last_attempt = Some(now);
        self.awaiting_display_checked_at = success.then_some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn should_plug_without_display(
        recovery: &mut HeadlessRecovery,
        now: Instant,
        driver_missing: impl FnOnce() -> bool,
    ) -> bool {
        recovery.should_plug(now, true, false, || unreachable!(), driver_missing)
    }

    #[test]
    fn headless_creation_waits_for_windows_to_reactivate_the_session() {
        let mut recovery = HeadlessRecovery::default();
        let now = Instant::now();
        for elapsed in [Duration::ZERO, RETRY_INTERVAL, RETRY_INTERVAL * 2] {
            assert!(!recovery.should_plug(
                now + elapsed,
                true,
                true,
                || unreachable!(),
                || unreachable!(),
            ));
        }
        assert!(should_plug_without_display(
            &mut recovery,
            now + RETRY_INTERVAL * 2 + Duration::from_millis(100),
            || unreachable!(),
        ));
    }

    #[test]
    fn headless_startup_and_failed_driver_install_retry() {
        let mut recovery = HeadlessRecovery::default();
        let now = Instant::now();
        assert!(should_plug_without_display(
            &mut recovery,
            now,
            || unreachable!()
        ));
        recovery.plugged(now, false);
        assert!(!should_plug_without_display(
            &mut recovery,
            now + Duration::from_secs(9),
            || unreachable!()
        ));
        assert!(should_plug_without_display(
            &mut recovery,
            now + RETRY_INTERVAL,
            || unreachable!()
        ));
    }

    #[test]
    fn waiting_for_an_invisible_monitor_does_not_add_another() {
        let mut recovery = HeadlessRecovery::default();
        let now = Instant::now();
        assert!(should_plug_without_display(
            &mut recovery,
            now,
            || unreachable!()
        ));
        recovery.plugged(now, true);
        assert!(!recovery.should_plug(
            now + Duration::from_secs(1),
            false,
            true,
            || unreachable!(),
            || unreachable!(),
        ));
        for seconds in [1, 10, 30, 300] {
            assert!(!should_plug_without_display(
                &mut recovery,
                now + Duration::from_secs(seconds),
                || false
            ));
        }
        // Once the session can enumerate again, a later unplug is recoverable.
        assert!(!recovery.should_plug(
            now + Duration::from_secs(301),
            false,
            false,
            || true,
            || unreachable!()
        ));
        assert!(should_plug_without_display(
            &mut recovery,
            now + Duration::from_secs(302),
            || unreachable!()
        ));
    }

    #[test]
    fn unrelated_display_does_not_clear_pending_virtual_display() {
        let mut recovery = HeadlessRecovery::default();
        let now = Instant::now();
        recovery.plugged(now, true);

        // Windows reports the virtual monitor before the capture list sees it.
        let virtual_names = ["\\\\.\\DISPLAY2".to_owned()];
        assert!(!recovery.should_plug(
            now + RETRY_INTERVAL,
            false,
            false,
            || has_capturable_virtual_display(["\\\\.\\DISPLAY1\0".to_owned()], &virtual_names),
            || unreachable!(),
        ));
        assert!(!should_plug_without_display(
            &mut recovery,
            now + RETRY_INTERVAL * 2,
            || false
        ));
        assert!(should_plug_without_display(
            &mut recovery,
            now + RETRY_INTERVAL * 3,
            || true
        ));
    }

    #[test]
    fn matches_the_capturable_virtual_output_by_windows_device_name() {
        let virtual_names = ["\\\\.\\DISPLAY2".to_owned()];
        assert!(!has_capturable_virtual_display(
            ["\\\\.\\DISPLAY20\0".to_owned()],
            &virtual_names,
        ));
        assert!(has_capturable_virtual_display(
            ["\\\\.\\display2\0".to_owned()],
            &virtual_names,
        ));
    }

    #[test]
    fn invisible_monitor_can_be_recreated_after_its_driver_goes_away() {
        let mut recovery = HeadlessRecovery::default();
        let now = Instant::now();
        recovery.plugged(now, true);
        assert!(!should_plug_without_display(
            &mut recovery,
            now + RETRY_INTERVAL,
            || false
        ));
        assert!(!should_plug_without_display(
            &mut recovery,
            now + RETRY_INTERVAL + Duration::from_secs(1),
            || unreachable!()
        ));
        assert!(should_plug_without_display(
            &mut recovery,
            now + RETRY_INTERVAL * 2,
            || true
        ));
        recovery.plugged(now + RETRY_INTERVAL * 2, true);
        assert!(!should_plug_without_display(
            &mut recovery,
            now + RETRY_INTERVAL * 3,
            || false
        ));
    }

    #[test]
    fn physical_display_never_requests_a_virtual_monitor() {
        let mut recovery = HeadlessRecovery::default();
        assert!(!recovery.should_plug(
            Instant::now(),
            false,
            false,
            || unreachable!(),
            || unreachable!(),
        ));
    }
}
