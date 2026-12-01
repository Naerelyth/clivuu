//! XDG Desktop Portal ScreenCast and RemoteDesktop protocol adapter.
use super::{Backend, Session, Stream};
use crate::platform::portal::{self, Results};
use clivuu_core::{annotation::Bounds, i18n::t};
use gtk::{gio, glib, prelude::*};
use std::os::fd::OwnedFd;

fn object_path(path: &str) -> glib::Variant {
    glib::variant::ObjectPath::try_from(path)
        .unwrap()
        .to_variant()
}

pub(super) async fn open_window(
    connection: &gio::DBusConnection,
    cancel: &gio::Cancellable,
    cursor: bool,
) -> Result<Option<Session>, String> {
    let reply = gio::CancellableFuture::new(
        connection.call_future(
            Some(portal::DESTINATION),
            portal::PATH,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            Some(&("org.freedesktop.portal.ScreenCast",).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            5000,
        ),
        cancel.clone(),
    )
    .await
    .map_err(|_| t("Operation cancelled"))?
    .map_err(|e| e.to_string())?;
    let (properties,) = reply
        .get::<(Results,)>()
        .ok_or_else(|| t("Invalid desktop response"))?;
    if properties
        .get("AvailableSourceTypes")
        .and_then(|v| v.get::<u32>())
        .unwrap_or(0)
        & 2
        == 0
    {
        return Err(t("Window capture is unavailable on this desktop"));
    }
    let mode = if cursor { 2u32 } else { 1u32 };
    if properties
        .get("AvailableCursorModes")
        .and_then(|v| v.get::<u32>())
        .unwrap_or(1)
        & mode
        == 0
    {
        return Err(t("Cursor capture is unavailable on this desktop"));
    }
    open_mode(connection, cancel, false, 2, false, mode).await
}

pub(super) async fn open_automatic(
    connection: &gio::DBusConnection,
    cancel: &gio::Cancellable,
) -> Result<Session, String> {
    let reply = gio::CancellableFuture::new(
        connection.call_future(
            Some(portal::DESTINATION),
            portal::PATH,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&("org.freedesktop.portal.ScreenCast", "AvailableCursorModes").to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            5000,
        ),
        cancel.clone(),
    )
    .await
    .map_err(|_| t("Operation cancelled"))?
    .map_err(|e| e.to_string())?;
    let modes = reply
        .child_value(0)
        .as_variant()
        .and_then(|v| v.get::<u32>())
        .unwrap_or(0);
    if modes & 4 == 0 {
        return Err(t(
            "Automatic scrolling is unavailable on this desktop. Scroll manually instead.",
        ));
    }
    open_mode(connection, cancel, true, 1, false, 4)
        .await?
        .ok_or_else(|| t("System authorization or selection was cancelled"))
}

pub(super) async fn open_mode(
    connection: &gio::DBusConnection,
    cancel: &gio::Cancellable,
    pointer: bool,
    types: u32,
    multiple: bool,
    cursor_mode: u32,
) -> Result<Option<Session>, String> {
    let mut session = Session::new(connection, Backend::Portal { pointer }, cancel);
    let token = format!("clivuu_{}", glib::uuid_string_random().replace('-', "_"));
    let sender = connection
        .unique_name()
        .ok_or_else(|| t("The desktop service is unavailable"))?
        .trim_start_matches(':')
        .replace('.', "_");
    session.path = format!("{}/session/{sender}/{token}", portal::PATH);
    session.observe();
    let Some(created) = portal::request_optional(
        connection,
        portal::DESTINATION,
        if pointer {
            "RemoteDesktop"
        } else {
            "ScreenCast"
        },
        "CreateSession",
        vec![],
        Results::from_iter([("session_handle_token".into(), token.to_variant())]),
        &session.scope.token,
    )
    .await?
    else {
        session.close().await;
        return Ok(None);
    };
    if created.get("session_handle").and_then(|v| v.str()) != Some(&session.path) {
        if let Some(path) = created
            .get("session_handle")
            .and_then(|v| v.str())
            .filter(|p| glib::Variant::is_object_path(p))
        {
            connection.call(
                Some(portal::DESTINATION),
                path,
                "org.freedesktop.portal.Session",
                "Close",
                None,
                None,
                gio::DBusCallFlags::NONE,
                5000,
                gio::Cancellable::NONE,
                |_| {},
            );
        }
        return Err(t("The system returned an unexpected capture session"));
    }
    if pointer
        && request(
            &session,
            "RemoteDesktop",
            "SelectDevices",
            vec![object_path(&session.path)],
            Results::from_iter([("types".into(), 2u32.to_variant())]),
        )
        .await?
        .is_none()
    {
        session.close().await;
        return Ok(None);
    }
    if request(
        &session,
        "ScreenCast",
        "SelectSources",
        vec![object_path(&session.path)],
        Results::from_iter([
            ("types".into(), types.to_variant()),
            ("multiple".into(), multiple.to_variant()),
            ("cursor_mode".into(), cursor_mode.to_variant()),
        ]),
    )
    .await?
    .is_none()
    {
        session.close().await;
        return Ok(None);
    }
    let Some(result) = request(
        &session,
        if pointer {
            "RemoteDesktop"
        } else {
            "ScreenCast"
        },
        "Start",
        vec![object_path(&session.path), "".to_variant()],
        Results::new(),
    )
    .await?
    else {
        session.close().await;
        return Ok(None);
    };
    if pointer
        && result
            .get("devices")
            .and_then(|v| v.get::<u32>())
            .is_none_or(|v| v & 2 == 0)
    {
        return Err(t("Pointer access is required for automatic scrolling"));
    }
    let streams = result
        .get("streams")
        .and_then(|v| v.get::<Vec<(u32, Results)>>())
        .filter(|v| !v.is_empty() && v.len() <= 16)
        .ok_or_else(|| t("The system returned no capture stream"))?;
    session.streams = streams
        .into_iter()
        .map(|(node, properties)| {
            let rect = properties
                .get("position")
                .and_then(|v| v.get::<(i32, i32)>())
                .zip(properties.get("size").and_then(|v| v.get::<(i32, i32)>()))
                .filter(|(_, s)| s.0 > 0 && s.1 > 0)
                .map(|((x, y), (w, h))| Bounds {
                    x: x as f64,
                    y: y as f64,
                    width: w as f64,
                    height: h as f64,
                });
            Stream {
                node,
                rect,
                properties,
            }
        })
        .collect();
    if session.scope.token.is_cancelled() {
        return Err(t("Operation cancelled"));
    }
    Ok(Some(session))
}

async fn request(
    session: &Session,
    interface: &str,
    method: &str,
    arguments: Vec<glib::Variant>,
    options: Results,
) -> Result<Option<Results>, String> {
    portal::request_optional(
        &session.connection,
        portal::DESTINATION,
        interface,
        method,
        arguments,
        options,
        &session.scope.token,
    )
    .await
}

pub(super) async fn open_pipewire_remote(session: &Session) -> Result<Option<OwnedFd>, String> {
    let (reply, list) = gio::CancellableFuture::new(
        session.connection.call_with_unix_fd_list_future(
            Some(portal::DESTINATION),
            portal::PATH,
            "org.freedesktop.portal.ScreenCast",
            "OpenPipeWireRemote",
            Some(
                &(
                    glib::variant::ObjectPath::try_from(session.path.as_str()).unwrap(),
                    Results::new(),
                )
                    .to_variant(),
            ),
            None,
            gio::DBusCallFlags::NONE,
            10000,
            None::<&gio::UnixFDList>,
        ),
        session.scope.token.clone(),
    )
    .await
    .map_err(|_| t("Operation cancelled"))?
    .map_err(|e| e.to_string())?;
    let index = reply
        .child_value(0)
        .get::<glib::variant::Handle>()
        .ok_or_else(|| t("Invalid desktop response"))?;
    let fd = list
        .ok_or_else(|| t("Invalid desktop response"))?
        .get(index.into())
        .map_err(|e| e.to_string())?;
    Ok(Some(fd))
}

pub(super) async fn scroll(session: &Session, axis: u32, steps: i32) -> Result<(), String> {
    session
        .call(
            portal::PATH,
            "org.freedesktop.portal.RemoteDesktop",
            "NotifyPointerAxisDiscrete",
            Some(
                &(
                    glib::variant::ObjectPath::try_from(session.path.as_str()).unwrap(),
                    Results::new(),
                    axis,
                    steps,
                )
                    .to_variant(),
            ),
        )
        .await?;
    Ok(())
}

pub(super) async fn scroll_smooth(session: &Session, dx: f64, dy: f64) -> Result<(), String> {
    let path = glib::variant::ObjectPath::try_from(session.path.as_str()).unwrap();
    session
        .call(
            portal::PATH,
            "org.freedesktop.portal.RemoteDesktop",
            "NotifyPointerAxis",
            Some(&(path, Results::new(), dx, dy).to_variant()),
        )
        .await?;
    Ok(())
}
