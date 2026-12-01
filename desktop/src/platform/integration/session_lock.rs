//! Session lock lifecycle through screen-saver and systemd-logind APIs,
//! independent of compositor extensions.
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

const SERVICES: [(&str, &str, &str); 2] = [
    (
        "org.freedesktop.ScreenSaver",
        "/ScreenSaver",
        "org.freedesktop.ScreenSaver",
    ),
    (
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    ),
];
const LOGIND_INDEX: usize = 2;
const LOGIND_SERVICE: &str = "org.freedesktop.login1";
const LOGIND_MANAGER_PATH: &str = "/org/freedesktop/login1";
const LOGIND_MANAGER_IFACE: &str = "org.freedesktop.login1.Manager";
const LOGIND_SESSION_IFACE: &str = "org.freedesktop.login1.Session";

struct State {
    active: [Cell<bool>; 3],
    epoch: [Cell<u64>; 3],
    changed: Box<dyn Fn(bool)>,
}

impl State {
    fn update(&self, index: usize, active: bool) {
        let before = self.active.iter().any(Cell::get);
        self.active[index].set(active);
        let after = self.active.iter().any(Cell::get);
        if before != after {
            (self.changed)(after);
        }
    }

    fn refresh(
        self: &Rc<Self>,
        connection: &gio::DBusConnection,
        cancel: &gio::Cancellable,
        index: usize,
        destination: &str,
    ) {
        let peer = connection.clone();
        let token = cancel.clone();
        let weak = Rc::downgrade(self);
        let epoch = self.epoch[index].get();
        let destination = destination.to_owned();
        let (_, path, interface) = SERVICES[index];
        // NO_AUTO_START: do not start a screen saver merely to query it.
        glib::MainContext::ref_thread_default().spawn_local(async move {
            if let Ok(Ok(reply)) = gio::CancellableFuture::new(
                peer.call_future(
                    Some(&destination),
                    path,
                    interface,
                    "GetActive",
                    None,
                    None,
                    gio::DBusCallFlags::NO_AUTO_START,
                    1500,
                ),
                token,
            )
            .await
                && let Some((active,)) = reply.get::<(bool,)>()
                && let Some(state) = weak.upgrade()
                && state.epoch[index].get() == epoch
            {
                state.update(index, active);
            }
        });
    }

    fn attach_logind(
        self: &Rc<Self>,
        system: gio::DBusConnection,
        cancel: &gio::Cancellable,
        sink: Rc<RefCell<Vec<gio::SignalSubscription>>>,
        bus_holder: Rc<RefCell<Option<gio::DBusConnection>>>,
    ) {
        let token = cancel.clone();
        let weak = Rc::downgrade(self);
        glib::MainContext::ref_thread_default().spawn_local(async move {
            let Some(session_path) = resolve_logind_session(&system, &token).await else {
                return;
            };
            if token.is_cancelled() {
                return;
            }
            let Some(state) = weak.upgrade() else {
                return;
            };
            let mut subs = Vec::with_capacity(3);
            let w_lock = Rc::downgrade(&state);
            subs.push(system.subscribe_to_signal(
                Some(LOGIND_SERVICE),
                Some(LOGIND_SESSION_IFACE),
                Some("Lock"),
                Some(&session_path),
                None,
                gio::DBusSignalFlags::NONE,
                move |_| {
                    if let Some(state) = w_lock.upgrade() {
                        state.epoch[LOGIND_INDEX]
                            .set(state.epoch[LOGIND_INDEX].get().wrapping_add(1));
                        state.update(LOGIND_INDEX, true);
                    }
                },
            ));
            let w_unlock = Rc::downgrade(&state);
            subs.push(system.subscribe_to_signal(
                Some(LOGIND_SERVICE),
                Some(LOGIND_SESSION_IFACE),
                Some("Unlock"),
                Some(&session_path),
                None,
                gio::DBusSignalFlags::NONE,
                move |_| {
                    if let Some(state) = w_unlock.upgrade() {
                        state.epoch[LOGIND_INDEX]
                            .set(state.epoch[LOGIND_INDEX].get().wrapping_add(1));
                        state.update(LOGIND_INDEX, false);
                    }
                },
            ));
            let w_props = Rc::downgrade(&state);
            subs.push(system.subscribe_to_signal(
                Some(LOGIND_SERVICE),
                Some("org.freedesktop.DBus.Properties"),
                Some("PropertiesChanged"),
                Some(&session_path),
                Some(LOGIND_SESSION_IFACE),
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some(state) = w_props.upgrade()
                        && let Some((_, changed, _)) =
                            signal
                                .parameters
                                .get::<(String, HashMap<String, glib::Variant>, Vec<String>)>()
                        && let Some(locked) =
                            changed.get("LockedHint").and_then(|v| v.get::<bool>())
                    {
                        state.epoch[LOGIND_INDEX]
                            .set(state.epoch[LOGIND_INDEX].get().wrapping_add(1));
                        state.update(LOGIND_INDEX, locked);
                    }
                },
            ));
            let epoch = state.epoch[LOGIND_INDEX].get();
            sink.borrow_mut().extend(subs);
            bus_holder.replace(Some(system.clone()));
            if let Ok(Ok(reply)) = gio::CancellableFuture::new(
                system.call_future(
                    Some(LOGIND_SERVICE),
                    &session_path,
                    "org.freedesktop.DBus.Properties",
                    "Get",
                    Some(&(LOGIND_SESSION_IFACE, "LockedHint").to_variant()),
                    None,
                    gio::DBusCallFlags::NO_AUTO_START,
                    1500,
                ),
                token,
            )
            .await
                && let Some((value,)) = reply.get::<(glib::Variant,)>()
                && let Some(locked) = value.get::<bool>()
                && let Some(state) = weak.upgrade()
                && state.epoch[LOGIND_INDEX].get() == epoch
            {
                state.update(LOGIND_INDEX, locked);
            }
        });
    }
}

async fn resolve_logind_session(
    system: &gio::DBusConnection,
    cancel: &gio::Cancellable,
) -> Option<String> {
    if let Ok(session_id) = std::env::var("XDG_SESSION_ID")
        && !session_id.is_empty()
        && let Ok(Ok(reply)) = gio::CancellableFuture::new(
            system.call_future(
                Some(LOGIND_SERVICE),
                LOGIND_MANAGER_PATH,
                LOGIND_MANAGER_IFACE,
                "GetSession",
                Some(&(session_id.as_str(),).to_variant()),
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                1500,
            ),
            cancel.clone(),
        )
        .await
        && let Some((path,)) = reply.get::<(glib::variant::ObjectPath,)>()
    {
        return Some(path.to_string());
    }
    let reply = gio::CancellableFuture::new(
        system.call_future(
            Some(LOGIND_SERVICE),
            LOGIND_MANAGER_PATH,
            LOGIND_MANAGER_IFACE,
            "GetSessionByPID",
            Some(&(std::process::id(),).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            1500,
        ),
        cancel.clone(),
    )
    .await
    .ok()?
    .ok()?;
    reply
        .get::<(glib::variant::ObjectPath,)>()
        .map(|(path,)| path.to_string())
}

pub struct SessionLock {
    cancel: gio::Cancellable,
    _state: Rc<State>,
    _signals: Vec<gio::SignalSubscription>,
    system_signals: Rc<RefCell<Vec<gio::SignalSubscription>>>,
    _system_bus: Rc<RefCell<Option<gio::DBusConnection>>>,
}

impl SessionLock {
    pub fn new(connection: &gio::DBusConnection, changed: impl Fn(bool) + 'static) -> Self {
        Self::with_system_bus(connection, None, changed)
    }

    fn with_system_bus(
        connection: &gio::DBusConnection,
        explicit_system: Option<gio::DBusConnection>,
        changed: impl Fn(bool) + 'static,
    ) -> Self {
        let cancel = gio::Cancellable::new();
        let state = Rc::new(State {
            active: Default::default(),
            epoch: Default::default(),
            changed: Box::new(changed),
        });
        let mut signals = vec![];
        for (index, (name, path, interface)) in SERVICES.into_iter().enumerate() {
            let weak = Rc::downgrade(&state);
            signals.push(connection.subscribe_to_signal(
                Some(name),
                Some(interface),
                Some("ActiveChanged"),
                Some(path),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some(state) = weak.upgrade()
                        && let Some((active,)) = signal.parameters.get::<(bool,)>()
                    {
                        state.epoch[index].set(state.epoch[index].get().wrapping_add(1));
                        state.update(index, active);
                    }
                },
            ));
            let peer = connection.clone();
            let token = cancel.clone();
            let weak = Rc::downgrade(&state);
            signals.push(connection.subscribe_to_signal(
                Some("org.freedesktop.DBus"),
                Some("org.freedesktop.DBus"),
                Some("NameOwnerChanged"),
                Some("/org/freedesktop/DBus"),
                Some(name),
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some(state) = weak.upgrade()
                        && let Some((_, _, owner)) =
                            signal.parameters.get::<(String, String, String)>()
                    {
                        state.epoch[index].set(state.epoch[index].get().wrapping_add(1));
                        // Keep locked pins hidden during a provider restart.
                        // Only the replacement's own reply may unlock them.
                        if !owner.is_empty() {
                            state.refresh(&peer, &token, index, &owner);
                        }
                    }
                },
            ));
            state.refresh(connection, &cancel, index, name);
        }
        let system_signals = Rc::new(RefCell::new(Vec::new()));
        let system_bus = Rc::new(RefCell::new(None));
        if let Some(system) = explicit_system {
            state.attach_logind(system, &cancel, system_signals.clone(), system_bus.clone());
        } else {
            let token = cancel.clone();
            let weak = Rc::downgrade(&state);
            let sink = system_signals.clone();
            let holder = system_bus.clone();
            glib::MainContext::ref_thread_default().spawn_local(async move {
                if let Ok(Ok(system)) = gio::CancellableFuture::new(
                    gio::bus_get_future(gio::BusType::System),
                    token.clone(),
                )
                .await
                    && let Some(state) = weak.upgrade()
                {
                    state.attach_logind(system, &token, sink, holder);
                }
            });
        }
        Self {
            cancel,
            _state: state,
            _signals: signals,
            system_signals,
            _system_bus: system_bus,
        }
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.system_signals.borrow_mut().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::BufRead,
        process::{Child, Command, Stdio},
        time::Duration,
    };

    struct PrivateBus(Child);
    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn logind_lock_unlock_and_locked_hint_notify_session_lock() {
        let mut bus = PrivateBus(
            Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        let mut address = String::new();
        assert!(
            std::io::BufReader::new(bus.0.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap()
                > 0
        );
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    let server = gio::DBusConnection::for_address_future(
                        address.trim(),
                        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                        None,
                    )
                    .await
                    .unwrap();
                    let client = gio::DBusConnection::for_address_future(
                        address.trim(),
                        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                        None,
                    )
                    .await
                    .unwrap();

                    let session_path = "/org/freedesktop/login1/session/_31";
                    let mgr_xml = "<node><interface name='org.freedesktop.login1.Manager'>\
                        <method name='GetSession'><arg type='s' direction='in'/><arg type='o' direction='out'/></method>\
                        <method name='GetSessionByPID'><arg type='u' direction='in'/><arg type='o' direction='out'/></method>\
                        </interface></node>";
                    let mgr_info = gio::DBusNodeInfo::for_xml(mgr_xml)
                        .unwrap()
                        .lookup_interface(LOGIND_MANAGER_IFACE)
                        .unwrap();
                    let mgr_reg = server
                        .register_object(LOGIND_MANAGER_PATH, &mgr_info)
                        .method_call(move |_, _, _, _, _, _, inv| {
                            let p = glib::variant::ObjectPath::try_from(session_path).unwrap();
                            inv.return_value(Some(&(p,).to_variant()));
                        })
                        .build()
                        .unwrap();

                    let ses_xml = "<node><interface name='org.freedesktop.login1.Session'>\
                        <property name='LockedHint' type='b' access='read'/>\
                        <signal name='Lock'/>\
                        <signal name='Unlock'/>\
                        </interface></node>";
                    let ses_info = gio::DBusNodeInfo::for_xml(ses_xml)
                        .unwrap()
                        .lookup_interface(LOGIND_SESSION_IFACE)
                        .unwrap();
                    let ses_reg = server
                        .register_object(session_path, &ses_info)
                        .property(|_, _, _, _, _| false.to_variant())
                        .build()
                        .unwrap();

                    server
                        .call_future(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            "org.freedesktop.DBus",
                            "RequestName",
                            Some(&(LOGIND_SERVICE, 0u32).to_variant()),
                            None,
                            gio::DBusCallFlags::NONE,
                            2000,
                        )
                        .await
                        .unwrap();

                    let events = Rc::new(RefCell::new(Vec::new()));
                    let log = events.clone();
                    let lock =
                        SessionLock::with_system_bus(&client, Some(client.clone()), move |locked| {
                            log.borrow_mut().push(locked);
                        });
                    glib::timeout_future(Duration::from_millis(80)).await;
                    assert!(events.borrow().is_empty());

                    server
                        .emit_signal(None, session_path, LOGIND_SESSION_IFACE, "Lock", None)
                        .unwrap();
                    glib::timeout_future(Duration::from_millis(50)).await;
                    assert_eq!(*events.borrow(), vec![true]);

                    server
                        .emit_signal(None, session_path, LOGIND_SESSION_IFACE, "Unlock", None)
                        .unwrap();
                    glib::timeout_future(Duration::from_millis(50)).await;
                    assert_eq!(*events.borrow(), vec![true, false]);

                    let changed = HashMap::from([("LockedHint".to_string(), true.to_variant())]);
                    server
                        .emit_signal(
                            None,
                            session_path,
                            "org.freedesktop.DBus.Properties",
                            "PropertiesChanged",
                            Some(
                                &(LOGIND_SESSION_IFACE, changed, Vec::<String>::new()).to_variant(),
                            ),
                        )
                        .unwrap();
                    glib::timeout_future(Duration::from_millis(50)).await;
                    assert_eq!(*events.borrow(), vec![true, false, true]);

                    drop(lock);
                    let _ = server.unregister_object(ses_reg);
                    let _ = server.unregister_object(mgr_reg);
                    let _ = client.close_future().await;
                    let _ = server.close_future().await;
                    glib::timeout_future(Duration::from_millis(20)).await;
                });
                while context.iteration(false) {}
            })
            .unwrap();
    }
}
