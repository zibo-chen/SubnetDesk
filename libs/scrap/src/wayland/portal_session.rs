use dbus::{
    blocking::{BlockingSender, Proxy, SyncConnection},
    message::MatchRule,
    Error, Message, Path,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, TryLockError,
    },
    time::Duration,
};

pub(super) const DESKTOP_PORTAL: &str = "org.freedesktop.portal.Desktop";
const SESSION_INTERFACE: &str = "org.freedesktop.portal.Session";

pub struct PortalConnection {
    bus: Mutex<SyncConnection>,
    closed: Arc<AtomicBool>,
    owner_lost: Arc<AtomicBool>,
    unique_name: String,
}

impl PortalConnection {
    pub(super) fn new(
        bus: SyncConnection,
        closed: Arc<AtomicBool>,
        owner_lost: Arc<AtomicBool>,
    ) -> Self {
        let unique_name = bus.unique_name().to_string();
        Self {
            bus: Mutex::new(bus),
            closed,
            owner_lost,
            unique_name,
        }
    }

    pub(super) fn unique_name(&self) -> &str {
        &self.unique_name
    }

    pub fn is_live(&self) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        match self.bus.try_lock() {
            Ok(bus) => self.process_signals(&bus),
            Err(TryLockError::WouldBlock) => !self.closed.load(Ordering::Acquire),
            Err(TryLockError::Poisoned(_)) => false,
        }
    }

    pub(super) fn portal_owner_lost(&self) -> bool {
        !self.is_live() && self.owner_lost.load(Ordering::Acquire)
    }

    pub(super) fn close(&self, session: Path<'static>) -> Result<(), Error> {
        let bus = self
            .bus
            .lock()
            .map_err(|_| Error::new_failed("Cannot lock the Wayland portal connection"))?;
        if !self.process_signals(&bus) {
            return Ok(());
        }
        self.closed.store(true, Ordering::Release);
        close_session(&bus, session)
    }

    fn process_signals(&self, bus: &SyncConnection) -> bool {
        // SyncConnection requires dispatch and blocking method calls to be serialized.
        for _ in 0..32 {
            if self.closed.load(Ordering::Acquire) {
                return false;
            }
            match bus.process(Duration::ZERO) {
                Ok(true) => continue,
                Ok(false) if bus.channel().is_connected() => return true,
                Ok(false) | Err(_) => {
                    // A dead session bus cannot notify us that the portal owner is gone.
                    if !bus.channel().is_connected() {
                        self.owner_lost.store(true, Ordering::Release);
                    }
                    self.closed.store(true, Ordering::Release);
                    return false;
                }
            }
        }
        !self.closed.load(Ordering::Acquire)
    }
}

pub(super) fn close_session(bus: &SyncConnection, session: Path<'static>) -> Result<(), Error> {
    Proxy::new(DESKTOP_PORTAL, session, Duration::from_millis(500), bus).method_call(
        SESSION_INTERFACE,
        "Close",
        (),
    )
}

impl BlockingSender for PortalConnection {
    fn send_with_reply_and_block(
        &self,
        message: Message,
        timeout: Duration,
    ) -> Result<Message, Error> {
        let bus = self
            .bus
            .lock()
            .map_err(|_| Error::new_failed("Cannot lock the Wayland portal connection"))?;
        if !self.process_signals(&bus) {
            return Err(Error::new_failed("The Wayland portal session closed"));
        }
        bus.send_with_reply_and_block(message, timeout)
    }
}

pub(super) fn watch_session(
    bus: &SyncConnection,
    session: Path<'static>,
    owner: String,
    closed: Arc<AtomicBool>,
) -> Result<(), Error> {
    bus.add_match(
        MatchRule::new_signal(SESSION_INTERFACE, "Closed")
            .with_strict_sender(owner)
            .with_path(session),
        move |(): (), _, _| {
            closed.store(true, Ordering::Release);
            false
        },
    )?;
    Ok(())
}

pub(super) fn portal_owner(bus: &SyncConnection) -> Result<String, Error> {
    let dbus = Proxy::new(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        Duration::from_secs(1),
        bus,
    );
    let (owner,): (String,) =
        dbus.method_call("org.freedesktop.DBus", "GetNameOwner", (DESKTOP_PORTAL,))?;
    Ok(owner)
}

pub(super) fn watch_portal_owner(
    bus: &SyncConnection,
    owner: &str,
    closed: Arc<AtomicBool>,
    owner_lost: Arc<AtomicBool>,
) -> Result<(), Error> {
    let watched_owner = owner.to_owned();
    let closed_session = closed.clone();
    let lost_owner = owner_lost.clone();
    bus.add_match(
        MatchRule::new_signal("org.freedesktop.DBus", "NameOwnerChanged")
            .with_strict_sender("org.freedesktop.DBus")
            .with_path("/org/freedesktop/DBus"),
        move |(name, previous, _): (String, String, String), _, _| {
            if name == DESKTOP_PORTAL && previous == watched_owner {
                lost_owner.store(true, Ordering::Release);
                closed_session.store(true, Ordering::Release);
                return false;
            }
            true
        },
    )?;

    // Check again after subscribing, so a replacement before the watch is noticed.
    match portal_owner(bus) {
        Ok(current) if current == owner => return Ok(()),
        Err(error) if error.name() != Some("org.freedesktop.DBus.Error.NameHasNoOwner") => {
            return Err(error);
        }
        _ => {}
    }
    owner_lost.store(true, Ordering::Release);
    closed.store(true, Ordering::Release);
    Err(Error::new_failed(
        "The Wayland portal restarted during authorization",
    ))
}
