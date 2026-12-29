//! Native Wayland layers. No Xlib, XWayland focus repair or global input polling.
use super::backend::{PaintWait, PinRole, PresentBarrier};
use crate::platform::runtime::Library;
use clivuu_core::i18n::t;
use gtk::{cairo, gdk, gio, glib, glib::translate::*, prelude::*};
use std::{
    ffi::{CStr, c_char, c_int},
    time::Duration,
};
type Window = *mut gtk::ffi::GtkWindow;
#[derive(Clone, Copy)]
#[repr(i32)]
enum Keyboard {
    None = 0,
    Exclusive = 1,
    OnDemand = 2,
}
pub(super) struct Backend {
    _library: Library,
    version: u32,
    init: unsafe extern "C" fn(Window),
    monitor: unsafe extern "C" fn(Window, *mut gdk::ffi::GdkMonitor),
    namespace: unsafe extern "C" fn(Window, *const c_char),
    layer: unsafe extern "C" fn(Window, c_int),
    keyboard: unsafe extern "C" fn(Window, c_int),
    zone: unsafe extern "C" fn(Window, c_int),
    anchor: unsafe extern "C" fn(Window, c_int, c_int),
}
impl Backend {
    pub fn load() -> Result<Self, String> {
        let unsupported = || {
            t("This compositor has no layer-shell support; a non-focusing pin cannot be created")
        };
        let lib = Library::open(c"libgtk4-layer-shell.so.0").map_err(|_| unsupported())?;
        // SAFETY: gtk4-layer-shell.h signatures and enums; main-thread only.
        unsafe {
            let supported: unsafe extern "C" fn() -> c_int =
                lib.symbol(c"gtk_layer_is_supported")?;
            if supported() == 0 {
                return Err(unsupported());
            }
            let version: unsafe extern "C" fn() -> u32 =
                lib.symbol(c"gtk_layer_get_protocol_version")?;
            Ok(Self {
                version: version(),
                init: lib.symbol(c"gtk_layer_init_for_window")?,
                monitor: lib.symbol(c"gtk_layer_set_monitor")?,
                namespace: lib.symbol(c"gtk_layer_set_namespace")?,
                layer: lib.symbol(c"gtk_layer_set_layer")?,
                keyboard: lib.symbol(c"gtk_layer_set_keyboard_mode")?,
                zone: lib.symbol(c"gtk_layer_set_exclusive_zone")?,
                anchor: lib.symbol(c"gtk_layer_set_anchor")?,
                _library: lib,
            })
        }
    }
    fn keyboard(&self, window: &gtk::Window, keyboard: Keyboard) {
        // SAFETY: this window belongs to this Wayland backend and outlives the call.
        unsafe {
            (self.keyboard)(window.to_glib_none().0, keyboard as c_int);
        }
    }
    fn setup(
        &self,
        window: &gtk::Window,
        monitor: &gdk::Monitor,
        namespace: &CStr,
        keyboard: Keyboard,
    ) {
        // SAFETY: setup occurs before realization; all GObjects remain owned by GTK.
        unsafe {
            let w = window.to_glib_none().0;
            (self.init)(w);
            (self.monitor)(w, monitor.to_glib_none().0);
            (self.namespace)(w, namespace.as_ptr());
            (self.layer)(w, 3);
            (self.zone)(w, -1);
            for edge in 0..4 {
                (self.anchor)(w, edge, 1);
            }
        }
        self.keyboard(window, keyboard);
    }
    pub fn capture(&self, window: &gtk::Window, monitor: &gdk::Monitor) {
        self.setup(window, monitor, c"clivuu-capture", Keyboard::Exclusive);
    }
    pub fn pin(
        &self,
        window: &gtk::Window,
        monitor: &gdk::Monitor,
        role: PinRole,
    ) -> Result<(), String> {
        if role != PinRole::Controls && self.version < 4 {
            return Err(t(
                "This compositor does not support on-demand keyboard focus for pins",
            ));
        }
        let keyboard = if role != PinRole::Controls {
            Keyboard::OnDemand
        } else {
            Keyboard::None
        };
        self.setup(window, monitor, c"clivuu-pins", keyboard);
        Ok(())
    }
    pub fn edit(&self, window: &gtk::Window, role: PinRole, enabled: bool) {
        // Pins keep normal compositor focus semantics throughout their life.
        // Only a continuous-capture control surface retains its prior shortcut ownership.
        if role == PinRole::Controls {
            self.keyboard(
                window,
                if enabled {
                    Keyboard::Exclusive
                } else {
                    Keyboard::None
                },
            );
        }
    }
    pub fn apply_input_region(surface: &gdk::Surface, region: &cairo::Region) {
        surface.set_input_region(region);
    }
}

pub(super) async fn wait_presented(
    window: &gtk::Window,
    mode: PresentBarrier,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    match mode {
        PresentBarrier::Composited => {
            let clock = window
                .frame_clock()
                .ok_or_else(|| t("The desktop service is unavailable"))?;
            let (tx, rx) = async_channel::bounded(1);
            let wait = PaintWait::new(clock, move |c| {
                let _ = tx.try_send(c.frame_counter());
            });
            window.queue_draw();
            let counter = glib::future_with_timeout(
                Duration::from_secs(2),
                gio::CancellableFuture::new(rx.recv(), cancel.clone()),
            )
            .await
            .map_err(|_| t("The capture stream timed out"))?
            .map_err(|_| t("Operation cancelled"))?
            .map_err(|_| t("Operation cancelled"))?;
            glib::future_with_timeout(
                Duration::from_secs(2),
                gio::CancellableFuture::new(
                    async {
                        while !wait
                            .clock()
                            .timings(counter)
                            .is_some_and(|t| t.is_complete())
                        {
                            glib::timeout_future(Duration::from_millis(2)).await;
                        }
                    },
                    cancel.clone(),
                ),
            )
            .await
            .map_err(|_| t("The capture stream timed out"))?
            .map_err(|_| t("Operation cancelled"))?;
            Ok(())
        }
        PresentBarrier::NextFrame { settle_ms } => {
            super::backend::wait_next_frame(window, settle_ms, cancel).await
        }
    }
}
