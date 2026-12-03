//! Private D-Bus integration tests for portal Screenshot/Request races and
//! screensaver SessionLock provider restarts. Runs on isolated `dbus-daemon`
//! instances without touching the real user session bus or desktop services.

use clivuu_desktop::{
    infrastructure::tasks::TaskPool,
    platform::{
        capture::screenshot::Screenshot,
        integration::session_lock::SessionLock,
        portal::{self, Results},
    },
};
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    io::BufRead,
    process::{Child, Command, Stdio},
    rc::Rc,
    time::Duration,
};

struct PrivateBus {
    child: Child,
    address: String,
}

impl PrivateBus {
    fn start() -> Self {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn private dbus-daemon");
        let mut address = String::new();
        assert!(
            std::io::BufReader::new(child.stdout.take().expect("dbus stdout"))
                .read_line(&mut address)
                .expect("read dbus address")
                > 0
        );
        Self {
            child,
            address: address.trim().to_owned(),
        }
    }

    async fn connect(&self) -> gio::DBusConnection {
        gio::DBusConnection::for_address_future(
            &self.address,
            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
            None,
        )
        .await
        .expect("connect to private dbus-daemon")
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn portal_early_response_cancel_and_static_screenshot_validation() {
    let bus = PrivateBus::start();
    let context = glib::MainContext::new();
    context
        .with_thread_default(|| {
            context.block_on(async {
                let connection = bus.connect().await;
                let destination = connection.unique_name().unwrap();
                let mode = Rc::new(Cell::new(0u8));
                let ids = Rc::new(RefCell::new(Vec::new()));
                let (closed_tx, closed_rx) = async_channel::bounded(4);
                let xml = gio::DBusNodeInfo::for_xml(
                    "<node>\
                 <interface name='org.freedesktop.portal.Screenshot'>\
                   <method name='PickColor'>\
                     <arg type='s' direction='in'/>\
                     <arg type='a{sv}' direction='in'/>\
                     <arg type='o' direction='out'/>\
                   </method>\
                 </interface>\
                 <interface name='org.freedesktop.portal.Request'>\
                   <method name='Close'/>\
                 </interface>\
                 </node>",
                )
                .unwrap();
                let screenshot = xml
                    .lookup_interface("org.freedesktop.portal.Screenshot")
                    .unwrap();
                let request = xml
                    .lookup_interface("org.freedesktop.portal.Request")
                    .unwrap();
                let current = mode.clone();
                let requests = ids.clone();
                let root = connection
                    .register_object(portal::PATH, &screenshot)
                    .method_call(move |connection, sender, _, _, _, params, invocation| {
                        let (_, options) = params.get::<(String, Results)>().unwrap();
                        let token = options["handle_token"].get::<String>().unwrap();
                        let sender = sender.unwrap();
                        let path = format!(
                            "{}/request/{}/{}",
                            portal::PATH,
                            sender.trim_start_matches(':').replace('.', "_"),
                            token
                        );
                        let closed = closed_tx.clone();
                        let id = connection
                            .register_object(&path, &request)
                            .method_call(move |_, _, _, _, _, _, invocation| {
                                let _ = closed.try_send(());
                                invocation.return_value(None);
                            })
                            .build()
                            .unwrap();
                        requests.borrow_mut().push(id);
                        let object = glib::variant::ObjectPath::try_from(path.as_str()).unwrap();
                        if current.get() == 0 {
                            let values = Results::from([(
                                "color".into(),
                                (0.1f64, 0.2f64, 0.3f64).to_variant(),
                            )]);
                            connection
                                .emit_signal(
                                    Some(sender),
                                    &path,
                                    "org.freedesktop.portal.Request",
                                    "Response",
                                    Some(&(0u32, values).to_variant()),
                                )
                                .unwrap();
                            // Deliberately delay the method reply until after the response.
                            glib::MainContext::ref_thread_default().spawn_local(async move {
                                glib::timeout_future(Duration::from_millis(80)).await;
                                invocation.return_value(Some(&(object,).to_variant()));
                            });
                        } else {
                            invocation.return_value(Some(&(object,).to_variant()));
                        }
                    })
                    .build()
                    .unwrap();

                let cancel = gio::Cancellable::new();
                let values = portal::request(
                    &connection,
                    &destination,
                    "Screenshot",
                    "PickColor",
                    vec!["".to_variant()],
                    Results::new(),
                    &cancel,
                )
                .await
                .unwrap();
                assert_eq!(
                    values["color"].get::<(f64, f64, f64)>(),
                    Some((0.1, 0.2, 0.3))
                );
                assert!(closed_rx.try_recv().is_err());

                mode.set(1);
                let cancellation = gio::Cancellable::new();
                let trigger = cancellation.clone();
                glib::MainContext::ref_thread_default().spawn_local(async move {
                    glib::timeout_future(Duration::from_millis(20)).await;
                    trigger.cancel();
                });
                let cancel_start = std::time::Instant::now();
                let cancelled = portal::request(
                    &connection,
                    &destination,
                    "Screenshot",
                    "PickColor",
                    vec!["".to_variant()],
                    Results::new(),
                    &cancellation,
                )
                .await;
                assert!(cancelled.is_err());
                assert!(
                    cancel_start.elapsed() < Duration::from_secs(5),
                    "cancellation must complete promptly instead of timing out"
                );
                closed_rx.recv().await.unwrap();
                assert!(closed_rx.try_recv().is_err());
                connection.unregister_object(root).unwrap();

                let directory = std::env::temp_dir().join(format!(
                    "clivuu-static-portal-test-{}",
                    glib::uuid_string_random()
                ));
                std::fs::create_dir_all(&directory).unwrap();
                let source = directory.join("source.png");
                let original = clivuu_core::image::RgbaImage::from_pixel(
                    7,
                    5,
                    clivuu_core::image::Rgba([37, 89, 151, 203]),
                );
                clivuu_core::image_ops::save(&original, source.to_str().unwrap()).unwrap();
                let uri = Rc::new(RefCell::new(gio::File::for_path(&source).uri().to_string()));
                let calls = Rc::new(Cell::new(0));
                let xml = gio::DBusNodeInfo::for_xml(
                    "<node>\
                 <interface name='org.freedesktop.portal.Screenshot'>\
                   <method name='Screenshot'>\
                     <arg type='s' direction='in'/>\
                     <arg type='a{sv}' direction='in'/>\
                     <arg type='o' direction='out'/>\
                   </method>\
                 </interface>\
                 </node>",
                )
                .unwrap();
                let info = xml
                    .lookup_interface("org.freedesktop.portal.Screenshot")
                    .unwrap();
                let served = uri.clone();
                let count = calls.clone();
                let root = connection
                    .register_object(portal::PATH, &info)
                    .method_call(move |connection, sender, _, _, _, params, invocation| {
                        let (_, options) = params.get::<(String, Results)>().unwrap();
                        assert_eq!(options["interactive"].get::<bool>(), Some(false));
                        assert_eq!(options["modal"].get::<bool>(), Some(false));
                        if count.get() == 0 {
                            assert!(!options.contains_key("target"));
                        }
                        count.set(count.get() + 1);
                        let sender = sender.unwrap();
                        let token = options["handle_token"].str().unwrap();
                        let path = format!(
                            "{}/request/{}/{}",
                            portal::PATH,
                            sender.trim_start_matches(':').replace('.', "_"),
                            token
                        );
                        let values =
                            Results::from_iter([("uri".into(), served.borrow().to_variant())]);
                        connection
                            .emit_signal(
                                Some(sender),
                                &path,
                                "org.freedesktop.portal.Request",
                                "Response",
                                Some(&(0u32, values).to_variant()),
                            )
                            .unwrap();
                        let object = glib::variant::ObjectPath::try_from(path.as_str()).unwrap();
                        glib::MainContext::ref_thread_default().spawn_local(async move {
                            glib::timeout_future(Duration::from_millis(50)).await;
                            invocation.return_value(Some(&(object,).to_variant()));
                        });
                    })
                    .build()
                    .unwrap();

                let screenshot = Screenshot::with_destination(&connection, &destination);
                let pool = TaskPool::new(1, 2).unwrap();
                let pixels = screenshot.capture(&pool, &cancel).await.unwrap();
                assert_eq!(*pixels, original);
                assert!(!source.exists());

                let before = calls.get();
                let stopped = gio::Cancellable::new();
                stopped.cancel();
                assert!(screenshot.capture(&pool, &stopped).await.is_err());
                assert_eq!(calls.get(), before);

                *uri.borrow_mut() = "https://example.invalid/image.png".into();
                assert!(screenshot.capture(&pool, &cancel).await.is_err());

                let invalid = directory.join("invalid.png");
                std::fs::write(&invalid, b"not an image").unwrap();
                *uri.borrow_mut() = gio::File::for_path(&invalid).uri().to_string();
                assert!(screenshot.capture(&pool, &cancel).await.is_err());
                assert!(!invalid.exists());

                let large = directory.join("large.png");
                std::fs::File::create(&large)
                    .unwrap()
                    .set_len(clivuu_core::image_ops::MAX_BYTES + 1)
                    .unwrap();
                *uri.borrow_mut() = gio::File::for_path(&large).uri().to_string();
                assert!(screenshot.capture(&pool, &cancel).await.is_err());
                assert!(!large.exists());

                let preserved = directory.join("preserved.png");
                clivuu_core::image_ops::save(&original, preserved.to_str().unwrap()).unwrap();
                let link = directory.join("symlink.png");
                std::os::unix::fs::symlink(&preserved, &link).unwrap();
                *uri.borrow_mut() = gio::File::for_path(&link).uri().to_string();
                assert_eq!(*screenshot.capture(&pool, &cancel).await.unwrap(), original);
                assert!(link.symlink_metadata().is_ok());
                assert_eq!(
                    clivuu_core::image_ops::load(preserved.to_str().unwrap()).unwrap(),
                    original
                );

                connection.unregister_object(root).unwrap();
                for id in ids.take() {
                    connection.unregister_object(id).unwrap();
                }
                let _ = std::fs::remove_dir_all(directory);
            });
        })
        .unwrap();
}

#[test]
fn session_lock_signal_race_overlap_and_owner_restart() {
    let bus = PrivateBus::start();
    let context = glib::MainContext::new();
    context
        .with_thread_default(|| {
            context.block_on(async {
                let connection = bus.connect().await;
                let held = Rc::new(RefCell::new(None::<gio::DBusMethodInvocation>));
                let mut registrations = Vec::new();
                for (index, (name, path, interface)) in [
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
                ]
                .into_iter()
                .enumerate()
                {
                    connection
                        .call_future(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            "org.freedesktop.DBus",
                            "RequestName",
                            Some(&(name, 0u32).to_variant()),
                            None,
                            gio::DBusCallFlags::NONE,
                            5000,
                        )
                        .await
                        .unwrap();
                    let info = gio::DBusNodeInfo::for_xml(&format!(
                        "<node><interface name='{interface}'>\
                     <method name='GetActive'><arg type='b' direction='out'/></method>\
                     <signal name='ActiveChanged'><arg type='b'/></signal>\
                     </interface></node>"
                    ))
                    .unwrap()
                    .lookup_interface(interface)
                    .unwrap();
                    let held = held.clone();
                    registrations.push(
                        connection
                            .register_object(path, &info)
                            .method_call(move |_, _, _, _, _, _, invocation| {
                                if index == 1 {
                                    held.replace(Some(invocation));
                                } else {
                                    invocation.return_value(Some(&(false,).to_variant()));
                                }
                            })
                            .build()
                            .unwrap(),
                    );
                }

                let changes = Rc::new(RefCell::new(Vec::new()));
                let observe = changes.clone();
                let watch =
                    SessionLock::new(&connection, move |locked| observe.borrow_mut().push(locked));

                glib::future_with_timeout(Duration::from_secs(3), async {
                    while held.borrow().is_none() {
                        glib::timeout_future(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();

                let signal = async |gnome: bool, active: bool| {
                    let (path, interface) = if gnome {
                        ("/org/gnome/ScreenSaver", "org.gnome.ScreenSaver")
                    } else {
                        ("/ScreenSaver", "org.freedesktop.ScreenSaver")
                    };
                    connection
                        .emit_signal(
                            None,
                            path,
                            interface,
                            "ActiveChanged",
                            Some(&(active,).to_variant()),
                        )
                        .unwrap();
                    connection.flush_future().await.unwrap();
                    glib::timeout_future(Duration::from_millis(50)).await;
                };

                signal(true, true).await;
                assert_eq!(*changes.borrow(), vec![true]);

                held.borrow_mut()
                    .take()
                    .unwrap()
                    .return_value(Some(&(false,).to_variant()));
                glib::timeout_future(Duration::from_millis(50)).await;
                assert_eq!(
                    *changes.borrow(),
                    vec![true],
                    "late GetActive must not undo a newer lock signal"
                );

                signal(false, true).await;
                signal(true, false).await;
                assert_eq!(*changes.borrow(), vec![true], "one provider remains locked");

                signal(false, false).await;
                assert_eq!(*changes.borrow(), vec![true, false]);

                signal(true, true).await;
                let owner = async |method: &str| {
                    let parameters = if method == "RequestName" {
                        ("org.gnome.ScreenSaver", 0u32).to_variant()
                    } else {
                        ("org.gnome.ScreenSaver",).to_variant()
                    };
                    connection
                        .call_future(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            "org.freedesktop.DBus",
                            method,
                            Some(&parameters),
                            None,
                            gio::DBusCallFlags::NONE,
                            5000,
                        )
                        .await
                        .unwrap();
                    glib::timeout_future(Duration::from_millis(50)).await;
                };

                owner("ReleaseName").await;
                assert_eq!(
                    *changes.borrow(),
                    vec![true, false, true],
                    "owner absence must not prematurely unlock pins"
                );

                owner("RequestName").await;
                glib::future_with_timeout(Duration::from_secs(2), async {
                    while held.borrow().is_none() {
                        glib::timeout_future(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("replacement provider must be queried");

                let stale = held.borrow_mut().take().unwrap();
                owner("ReleaseName").await;
                owner("RequestName").await;
                glib::future_with_timeout(Duration::from_secs(2), async {
                    while held.borrow().is_none() {
                        glib::timeout_future(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();

                stale.return_value(Some(&(false,).to_variant()));
                glib::timeout_future(Duration::from_millis(50)).await;
                assert_eq!(
                    *changes.borrow(),
                    vec![true, false, true],
                    "an earlier owner's reply must not unlock pins"
                );

                held.borrow_mut()
                    .take()
                    .unwrap()
                    .return_value(Some(&(false,).to_variant()));
                glib::timeout_future(Duration::from_millis(50)).await;
                assert_eq!(
                    *changes.borrow(),
                    vec![true, false, true, false],
                    "replacement GetActive must restore unlocked state"
                );

                drop(watch);
                signal(true, true).await;
                assert_eq!(
                    *changes.borrow(),
                    vec![true, false, true, false],
                    "dropped subscriptions must not invoke the application"
                );

                for id in registrations {
                    connection.unregister_object(id).unwrap();
                }
            });
        })
        .unwrap();
}
