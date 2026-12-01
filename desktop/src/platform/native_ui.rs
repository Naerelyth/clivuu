//! Regular GTK windows use the session's native backend, independently of pins.
use super::env::{self, DisplayBackend};
use clivuu_core::i18n::t;
use gtk::{gdk, gio, glib, prelude::*};
use std::{cell::Cell, ffi::OsStr, rc::Rc};

fn backend() -> DisplayBackend {
    env::profile().native_ui_backend()
}

/// Whether regular dialogs must spawn an isolated subprocess to run on the
/// session's native Wayland backend rather than inheriting XWayland.
pub fn needs_subprocess(display: Option<&gdk::Display>) -> bool {
    backend() == DisplayBackend::Wayland && !display.is_some_and(env::is_gdk_wayland)
}

/// Configure only the child, before its GTK initialization.
pub fn launcher(flags: gio::SubprocessFlags) -> gio::SubprocessLauncher {
    let launcher = gio::SubprocessLauncher::new(flags);
    launcher.setenv("GDK_BACKEND", backend().as_str(), true);
    // Regular xdg_toplevels need no layer-shell interposition.
    crate::infrastructure::process::strip_layer_shell_from_launcher(&launcher);
    launcher
}

pub fn initialize() -> Result<(), glib::BoolError> {
    gtk::gdk::set_allowed_backends(backend().as_str());
    glib::set_application_name("Clivuu");
    adw::init()
}

/// Shared D-Bus client for isolated single-instance native GTK windows
/// (`--preferences`, `--group-manager`).
#[derive(Clone)]
pub struct WindowClient {
    connection: gio::DBusConnection,
    bus: &'static str,
    path: &'static str,
    interface: &'static str,
    flag: &'static str,
}

impl WindowClient {
    pub fn new(
        connection: &gio::DBusConnection,
        bus: &'static str,
        path: &'static str,
        interface: &'static str,
        flag: &'static str,
    ) -> Self {
        Self {
            connection: connection.clone(),
            bus,
            path,
            interface,
            flag,
        }
    }

    async fn running(&self) -> Result<bool, String> {
        self.connection
            .call_future(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "NameHasOwner",
                Some(&(self.bus,).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                5000,
            )
            .await
            .map_err(|e| e.to_string())?
            .get::<(bool,)>()
            .map(|v| v.0)
            .ok_or_else(|| t("Invalid desktop response"))
    }

    async fn call(&self, payload: &str) -> Result<(), glib::Error> {
        self.connection
            .call_future(
                Some(self.bus),
                self.path,
                self.interface,
                "Command",
                Some(&(payload,).to_variant()),
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                10000,
            )
            .await?;
        Ok(())
    }

    pub async fn command(&self, payload: &str) -> Result<(), String> {
        if self.running().await?
            && let Err(e) = self.call(payload).await
            && !endpoint_absent(&e)
        {
            return Err(e.to_string());
        }
        Ok(())
    }

    pub async fn open(&self, payload: &str) -> Result<(), String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut exited = None;
        loop {
            // GApplication owns its name before exporting our interface, and
            // releases it after unregistering on shutdown. Wait through both
            // transitions; never send a new process to a closing instance.
            if self.running().await? {
                match self.call(payload).await {
                    Ok(()) => return Ok(()),
                    Err(e) if endpoint_absent(&e) => {}
                    Err(e) => return Err(e.to_string()),
                }
            } else if exited.is_none() {
                exited = Some(self.launch()?);
            } else if exited.as_ref().is_some_and(|done| done.get()) {
                return Err(t("The desktop service is unavailable"));
            }
            if std::time::Instant::now() >= deadline {
                return Err(t("The desktop service is unavailable"));
            }
            glib::timeout_future(std::time::Duration::from_millis(20)).await;
        }
    }

    fn launch(&self) -> Result<Rc<Cell<bool>>, String> {
        let launcher = launcher(gio::SubprocessFlags::NONE);
        let executable = std::env::current_exe().map_err(|e| e.to_string())?;
        let child = launcher
            .spawn(&[executable.as_os_str(), OsStr::new(self.flag)])
            .map_err(|e| e.to_string())?;
        let exited = Rc::new(Cell::new(false));
        let done = exited.clone();
        child.wait_async(gio::Cancellable::NONE, move |_| done.set(true));
        Ok(exited)
    }
}

fn endpoint_absent(error: &glib::Error) -> bool {
    [
        gio::DBusError::ServiceUnknown,
        gio::DBusError::NameHasNoOwner,
        gio::DBusError::UnknownMethod,
        gio::DBusError::UnknownObject,
    ]
    .into_iter()
    .any(|kind| error.matches(kind))
}
