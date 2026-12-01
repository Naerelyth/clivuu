//! Owned streaming capture sessions, including one-frame cursor-inclusive stills.
//! Protocol details live in `mutter` and `portal` adapters; callers request
//! desktop-agnostic continuous or single-frame capabilities.
mod mutter;
#[cfg(test)]
mod tests;
mod xdg_portal;

#[cfg(test)]
use crate::platform::portal;
#[cfg(test)]
pub(crate) use mutter::mutter_area;
#[cfg(test)]
use mutter::{DESTINATION as MUTTER, ROOT};
#[cfg(test)]
use std::rc::Rc;

use crate::infrastructure::cancellation::Scope;
use crate::platform::portal::{self as portal_dbus, Results};
use clivuu_core::{annotation::Bounds, capture::Output, i18n::t};
use gtk::{gdk, gio, glib, prelude::*};
use std::{cell::Cell, os::fd::OwnedFd};

#[derive(Clone, Debug)]
pub struct Stream {
    pub node: u32,
    pub rect: Option<Bounds>,
    pub properties: Results,
}

#[derive(Clone, Copy)]
pub(super) enum Backend {
    Portal { pointer: bool },
    Mutter,
}

pub struct Session {
    pub(super) connection: gio::DBusConnection,
    pub(super) backend: Backend,
    pub(super) path: String,
    pub streams: Vec<Stream>,
    pub scope: Scope,
    signals: Vec<gio::SignalSubscription>,
    closing: Cell<bool>,
    parent_scope: Option<Scope>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.closing.replace(true) && !self.path.is_empty() {
            let (path, interface, method) = self.stop_arguments();
            self.connection.call(
                Some(self.destination()),
                &path,
                &interface,
                method,
                None,
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                5000,
                gio::Cancellable::NONE,
                |_| {},
            );
        }
    }
}

impl Session {
    pub(super) fn new(
        connection: &gio::DBusConnection,
        backend: Backend,
        cancel: &gio::Cancellable,
    ) -> Self {
        Self {
            connection: connection.clone(),
            backend,
            path: String::new(),
            streams: vec![],
            scope: Scope::new(cancel),
            signals: vec![],
            closing: Cell::new(false),
            parent_scope: None,
        }
    }

    pub fn can_scroll(&self) -> bool {
        matches!(self.backend, Backend::Portal { pointer: true })
    }

    pub fn retain_scope(&mut self, scope: Scope) {
        self.parent_scope = Some(scope);
    }

    fn destination(&self) -> &str {
        match self.backend {
            Backend::Mutter => mutter::DESTINATION,
            Backend::Portal { .. } => portal_dbus::DESTINATION,
        }
    }

    fn stop_arguments(&self) -> (String, String, &'static str) {
        match self.backend {
            Backend::Mutter => (
                self.path.clone(),
                format!("{}.Session", mutter::DESTINATION),
                "Stop",
            ),
            Backend::Portal { .. } => (
                self.path.clone(),
                "org.freedesktop.portal.Session".into(),
                "Close",
            ),
        }
    }

    pub(super) fn observe(&mut self) {
        let cancel = self.scope.token.clone();
        self.signals.push(self.connection.subscribe_to_signal(
            Some(self.destination()),
            Some(match self.backend {
                Backend::Mutter => "org.gnome.Mutter.ScreenCast.Session",
                Backend::Portal { .. } => "org.freedesktop.portal.Session",
            }),
            Some("Closed"),
            Some(&self.path),
            None,
            gio::DBusSignalFlags::NONE,
            move |_| cancel.cancel(),
        ));
        let cancel = self.scope.token.clone();
        let destination = self.destination().to_owned();
        self.signals.push(self.connection.subscribe_to_signal(
            Some("org.freedesktop.DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameOwnerChanged"),
            Some("/org/freedesktop/DBus"),
            Some(&destination),
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if signal
                    .parameters
                    .get::<(String, String, String)>()
                    .is_some_and(|(_, old, new)| !old.is_empty() && old != new)
                {
                    cancel.cancel();
                }
            },
        ));
    }

    /// Open a continuous region stream for scrolling capture, selecting Mutter or
    /// XDG Portal according to runtime capabilities and filling missing single-monitor
    /// portal geometry automatically.
    pub async fn open_scroll_region(
        connection: &gio::DBusConnection,
        fallback_outputs: &[Output],
        rect: Bounds,
        cancel: &gio::Cancellable,
    ) -> Result<Self, String> {
        let mut session = if mutter::available(connection).await {
            Self::mutter(connection, cancel, rect, false).await?
        } else {
            Self::portal(connection, cancel, false, 1, false, false).await?
        };
        session.fallback_single_monitor(fallback_outputs);
        Ok(session)
    }

    /// Open a continuous region stream for screen recording, allowing user
    /// portal dismissal as `Ok(None)`.
    pub async fn open_recording_region(
        connection: &gio::DBusConnection,
        display: &gdk::Display,
        rect: Bounds,
        cursor: bool,
        cancel: &gio::Cancellable,
    ) -> Result<Option<Self>, String> {
        let use_mutter = mutter::available(connection).await;
        let session = if use_mutter {
            Self::mutter(connection, cancel, rect, cursor)
                .await
                .map(Some)?
        } else {
            Self::monitor(connection, cancel, cursor).await?
        };
        let Some(mut session) = session else {
            return Ok(None);
        };
        if !use_mutter {
            session
                .fallback_single_monitor(&crate::platform::surfaces::capture::gdk_outputs(display));
        }
        Ok(Some(session))
    }

    pub async fn portal(
        connection: &gio::DBusConnection,
        cancel: &gio::Cancellable,
        pointer: bool,
        types: u32,
        multiple: bool,
        cursor: bool,
    ) -> Result<Self, String> {
        xdg_portal::open_mode(
            connection,
            cancel,
            pointer,
            types,
            multiple,
            if cursor { 2 } else { 1 },
        )
        .await?
        .ok_or_else(|| t("System authorization or selection was cancelled"))
    }

    /// Recording monitor selection, with user dismissal as a normal outcome.
    pub async fn monitor(
        connection: &gio::DBusConnection,
        cancel: &gio::Cancellable,
        cursor: bool,
    ) -> Result<Option<Self>, String> {
        xdg_portal::open_mode(
            connection,
            cancel,
            false,
            1,
            false,
            if cursor { 2 } else { 1 },
        )
        .await
    }

    /// Single-window stills use the public portal on every compositor. The
    /// system picker owns window selection, never a Screenshot save workflow.
    pub async fn window(
        connection: &gio::DBusConnection,
        cancel: &gio::Cancellable,
        cursor: bool,
    ) -> Result<Option<Self>, String> {
        xdg_portal::open_window(connection, cancel, cursor).await
    }

    /// Cursor metadata observes native Wayland motion without moving the pointer
    /// or baking it into the collected pixels.
    pub async fn automatic(
        connection: &gio::DBusConnection,
        cancel: &gio::Cancellable,
    ) -> Result<Self, String> {
        xdg_portal::open_automatic(connection, cancel).await
    }

    /// Portal backends such as xdg-desktop-portal-wlr may omit logical stream
    /// coordinates on a single-output monitor cast. Never guess across multiple
    /// monitors or for window streams.
    pub fn fallback_single_monitor(&mut self, outputs: &[Output]) {
        if matches!(self.backend, Backend::Mutter)
            || outputs.len() != 1
            || self.streams.len() != 1
            || self.streams[0].rect.is_some()
            || self.streams[0]
                .properties
                .get("source_type")
                .and_then(|v| v.get::<u32>())
                == Some(2)
        {
            return;
        }
        let output = outputs[0].rect;
        if let Some((w, h)) = self.streams[0]
            .properties
            .get("size")
            .and_then(|v| v.get::<(i32, i32)>())
            .filter(|(w, h)| *w > 0 && *h > 0)
            && ((f64::from(w) - output.width).abs() > 1.
                || (f64::from(h) - output.height).abs() > 1.)
        {
            return;
        }
        self.streams[0].rect = Some(output);
    }

    pub async fn mutter(
        connection: &gio::DBusConnection,
        cancel: &gio::Cancellable,
        rect: Bounds,
        cursor: bool,
    ) -> Result<Self, String> {
        mutter::open_modes(connection, cancel, rect, &[if cursor { 1 } else { 0 }]).await
    }

    /// Starts embedded-cursor and clean cursor-hidden streams in one Mutter
    /// session so interactive capture can toggle the real cursor without a
    /// second sharing handle, portal prompt or shutter flash.
    pub async fn mutter_pair(
        connection: &gio::DBusConnection,
        cancel: &gio::Cancellable,
        rect: Bounds,
        include_clean: bool,
    ) -> Result<Self, String> {
        if include_clean {
            mutter::open_modes(connection, cancel, rect, &[1, 0]).await
        } else {
            mutter::open_modes(connection, cancel, rect, &[1]).await
        }
    }

    pub(super) async fn call(
        &self,
        path: &str,
        interface: &str,
        method: &str,
        args: Option<&glib::Variant>,
    ) -> Result<glib::Variant, String> {
        gio::CancellableFuture::new(
            self.connection.call_future(
                Some(self.destination()),
                path,
                interface,
                method,
                args,
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                10000,
            ),
            self.scope.token.clone(),
        )
        .await
        .map_err(|_| t("Operation cancelled"))?
        .map_err(|e| e.to_string())
    }

    pub async fn remote(&self) -> Result<Option<OwnedFd>, String> {
        match self.backend {
            Backend::Mutter => Ok(None),
            Backend::Portal { .. } => xdg_portal::open_pipewire_remote(self).await,
        }
    }

    /// Scroll at the real pointer. Never reposition it as a side effect.
    pub async fn scroll(&self, axis: u32, steps: i32) -> Result<(), String> {
        if !matches!(self.backend, Backend::Portal { pointer: true }) {
            return Err(t("Pointer access is required for automatic scrolling"));
        }
        xdg_portal::scroll(self, axis, steps).await
    }

    /// Continuous axis delta without `finish = true`.
    pub async fn scroll_smooth(&self, dx: f64, dy: f64) -> Result<(), String> {
        if !matches!(self.backend, Backend::Portal { pointer: true }) {
            return Err(t("Pointer access is required for automatic scrolling"));
        }
        xdg_portal::scroll_smooth(self, dx, dy).await
    }

    pub async fn close(&self) {
        if self.closing.replace(true) {
            return;
        }
        self.scope.token.cancel();
        let (path, interface, method) = self.stop_arguments();
        let _ = self
            .connection
            .call_future(
                Some(self.destination()),
                &path,
                &interface,
                method,
                None,
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                5000,
            )
            .await;
    }
}
