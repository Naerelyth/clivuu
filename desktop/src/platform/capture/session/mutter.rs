//! GNOME Mutter ScreenCast D-Bus protocol adapter.
use super::{Backend, Session, Stream};
use crate::platform::portal::Results;
use clivuu_core::{annotation::Bounds, capture::Output, i18n::t};
use gtk::{gio, glib, prelude::*};
use std::{cell::Cell, rc::Rc};

pub(super) const DESTINATION: &str = "org.gnome.Mutter.ScreenCast";
pub(super) const ROOT: &str = "/org/gnome/Mutter/ScreenCast";

pub(crate) async fn available(connection: &gio::DBusConnection) -> bool {
    if !crate::platform::env::capabilities().uses_mutter_screencast {
        return false;
    }
    connection
        .call_future(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            Some(&(DESTINATION,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            3000,
        )
        .await
        .ok()
        .and_then(|v| v.get::<(bool,)>())
        .is_some_and(|v| v.0)
}

pub(super) async fn open_modes(
    connection: &gio::DBusConnection,
    cancel: &gio::Cancellable,
    rect: Bounds,
    cursor_modes: &[u32],
) -> Result<Session, String> {
    if cursor_modes.is_empty() {
        return Err(t("Invalid monitor layout"));
    }
    let outputs = crate::platform::integration::layout::mutter_outputs(connection, cancel)
        .await
        .unwrap_or_default();
    let Some((area_x, area_y, area_width, area_height, area)) = mutter_area(rect, &outputs) else {
        return Err(t("Invalid monitor layout"));
    };
    let mut session = Session::new(connection, Backend::Mutter, cancel);
    // Receive the owned path even if cancellation races creation. The compositor
    // also ties this session to our unique bus owner, never to another client.
    let reply = connection
        .call_future(
            Some(DESTINATION),
            ROOT,
            DESTINATION,
            "CreateSession",
            Some(&(Results::new(),).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            10000,
        )
        .await
        .map_err(|e| e.to_string())?;
    session.path = reply
        .get::<(glib::variant::ObjectPath,)>()
        .ok_or_else(|| t("Invalid desktop response"))?
        .0
        .to_string();
    session.observe();
    if session.scope.token.is_cancelled() {
        return Err(t("Operation cancelled"));
    }
    let mut receivers = Vec::with_capacity(cursor_modes.len());
    let mut subscriptions = Vec::with_capacity(cursor_modes.len());
    for (idx, &mode) in cursor_modes.iter().enumerate() {
        // Mark streams as recording rather than remote-desktop sharing so GNOME Shell
        // tracks active handles via RemoteAccessApplet (immediate hide on Stop) instead
        // of ScreenSharingIndicator's 5-second minimum visibility linger.
        let properties = Results::from_iter([
            ("cursor-mode".into(), mode.to_variant()),
            ("is-recording".into(), true.to_variant()),
        ]);
        let reply = session
            .call(
                &session.path,
                &format!("{DESTINATION}.Session"),
                "RecordArea",
                Some(&(area_x, area_y, area_width, area_height, properties).to_variant()),
            )
            .await;
        let reply = match reply {
            Ok(r) => r,
            Err(_) if idx > 0 => continue,
            Err(e) => return Err(e),
        };
        let path = reply
            .get::<(glib::variant::ObjectPath,)>()
            .ok_or_else(|| t("Invalid desktop response"))?
            .0
            .to_string();
        let (tx, rx) = async_channel::bounded(1);
        let signal = session.connection.subscribe_to_signal(
            Some(DESTINATION),
            Some(&format!("{DESTINATION}.Stream")),
            Some("PipeWireStreamAdded"),
            Some(&path),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                let result = signal
                    .parameters
                    .get::<(u32,)>()
                    .map(|v| v.0)
                    .ok_or_else(|| t("The system returned no capture stream"));
                let _ = tx.try_send(result);
            },
        );
        receivers.push((idx == 0, rx));
        subscriptions.push(signal);
    }
    let timeout_fired = Rc::new(Cell::new(false));
    let fired = timeout_fired.clone();
    let token = session.scope.token.clone();
    let timer = glib::timeout_add_local_once(std::time::Duration::from_secs(15), move || {
        fired.set(true);
        token.cancel();
    });
    let result = gio::CancellableFuture::new(
        async {
            session
                .call(
                    &session.path,
                    &format!("{DESTINATION}.Session"),
                    "Start",
                    None,
                )
                .await?;
            let mut nodes = Vec::with_capacity(receivers.len());
            for (required, rx) in receivers {
                match rx.recv().await {
                    Ok(Ok(node)) => nodes.push(node),
                    Ok(Err(e)) if required => return Err(e),
                    Err(_) if required => return Err(t("The capture stream timed out")),
                    _ => {}
                }
            }
            Ok(nodes)
        },
        session.scope.token.clone(),
    )
    .await;
    if !timeout_fired.get() {
        timer.remove();
    }
    drop(subscriptions);
    let nodes = result.map_err(|_| {
        if timeout_fired.get() {
            t("The capture stream timed out")
        } else {
            t("Operation cancelled")
        }
    })??;
    session.streams = nodes
        .into_iter()
        .map(|node| Stream {
            node,
            rect: Some(area),
            properties: Results::new(),
        })
        .collect();
    Ok(session)
}

pub(crate) fn mutter_area(
    rect: Bounds,
    outputs: &[Output],
) -> Option<(i32, i32, i32, i32, Bounds)> {
    const EPS: f64 = 1e-9;
    if ![
        rect.x,
        rect.y,
        rect.width,
        rect.height,
        rect.x + rect.width,
        rect.y + rect.height,
    ]
    .iter()
    .all(|v| v.is_finite())
        || rect.width <= 0.
        || rect.height <= 0.
    {
        return None;
    }
    let owner = outputs.iter().copied().find(|o| {
        rect.x >= o.rect.x - EPS
            && rect.y >= o.rect.y - EPS
            && rect.x + rect.width <= o.rect.x + o.rect.width + EPS
            && rect.y + rect.height <= o.rect.y + o.rect.height + EPS
    });
    let (left, top, right, bottom) = if let Some(m) = owner {
        let q = (1..=16)
            .find(|&q| {
                let qf = f64::from(q);
                let scaled = m.scale * qf;
                (scaled - scaled.round()).abs() < 1e-6
                    && ((m.rect.width / qf) - (m.rect.width / qf).round()).abs() < 1e-6
                    && ((m.rect.height / qf) - (m.rect.height / qf).round()).abs() < 1e-6
            })
            .unwrap_or(1) as f64;
        let mx = m.rect.x.round();
        let my = m.rect.y.round();
        let mr = (m.rect.x + m.rect.width).round();
        let mb = (m.rect.y + m.rect.height).round();
        let l = (mx + ((rect.x - mx + EPS) / q).floor() * q).clamp(mx, mr - 1.);
        let t = (my + ((rect.y - my + EPS) / q).floor() * q).clamp(my, mb - 1.);
        let r = (mx + ((rect.x + rect.width - mx - EPS) / q).ceil() * q)
            .max(l + q)
            .clamp(l + 1., mr);
        let b = (my + ((rect.y + rect.height - my - EPS) / q).ceil() * q)
            .max(t + q)
            .clamp(t + 1., mb);
        (l, t, r, b)
    } else {
        let l = (rect.x + EPS).floor();
        let t = (rect.y + EPS).floor();
        let r = (rect.x + rect.width - EPS).ceil().max(l + 1.);
        let b = (rect.y + rect.height - EPS).ceil().max(t + 1.);
        (l, t, r, b)
    };
    let width = right - left;
    let height = bottom - top;
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&left)
        || !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&top)
        || !(1. ..=f64::from(i32::MAX)).contains(&width)
        || !(1. ..=f64::from(i32::MAX)).contains(&height)
    {
        return None;
    }
    Some((
        left as i32,
        top as i32,
        width as i32,
        height as i32,
        Bounds {
            x: left,
            y: top,
            width,
            height,
        },
    ))
}
