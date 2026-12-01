//! Surface dispatch only. Native ABIs and their focus policies live in adapters.
use super::{layer_shell, x11};
use clivuu_core::{
    annotation::Bounds,
    capture::{Output, Selection},
    i18n::t,
};
use gtk::{cairo, gdk, gio, glib, prelude::*};
use std::{cell::RefCell, rc::Rc, time::Duration};
pub(super) type Signals = Rc<RefCell<Vec<(glib::Object, glib::SignalHandlerId)>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PinRole {
    Pin,
    Menu,
    Controls,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MenuKind {
    Popover,
    Overlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentBarrier {
    /// Wait until pending surface changes are presented by the compositor.
    Composited,
    /// Wait one painted frame if mapped, then allow compositor transitions to settle.
    NextFrame { settle_ms: u64 },
}

pub(super) struct PaintWait {
    clock: gdk::FrameClock,
    signal: Option<glib::SignalHandlerId>,
}

impl PaintWait {
    pub fn new(clock: gdk::FrameClock, callback: impl Fn(&gdk::FrameClock) + 'static) -> Self {
        let signal = clock.connect_after_paint(callback);
        Self {
            clock,
            signal: Some(signal),
        }
    }
    pub fn clock(&self) -> &gdk::FrameClock {
        &self.clock
    }
}

impl Drop for PaintWait {
    fn drop(&mut self) {
        if let Some(signal) = self.signal.take() {
            self.clock.disconnect(signal);
        }
    }
}

pub(super) async fn wait_next_frame(
    window: &gtk::Window,
    settle_ms: u64,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    if let Some(clock) = window.frame_clock().filter(|_| window.is_mapped()) {
        let (tx, rx) = async_channel::bounded(1);
        let _wait = PaintWait::new(clock, move |_| {
            let _ = tx.try_send(());
        });
        window.queue_draw();
        glib::future_with_timeout(
            Duration::from_millis(500),
            gio::CancellableFuture::new(rx.recv(), cancel.clone()),
        )
        .await
        .map_err(|_| t("The desktop service is unavailable"))?
        .map_err(|_| t("Operation cancelled"))?
        .map_err(|_| t("Operation cancelled"))?;
    }
    if settle_ms > 0 {
        gio::CancellableFuture::new(
            glib::timeout_future(Duration::from_millis(settle_ms)),
            cancel.clone(),
        )
        .await
        .map_err(|_| t("Operation cancelled"))?;
    }
    Ok(())
}

#[derive(Clone)]
pub(super) enum Backend {
    X11(Rc<x11::Backend>),
    Layer(Rc<layer_shell::Backend>),
}
pub struct MenuWatch {
    _x11: Option<x11::MenuWatch>,
}
impl Backend {
    pub fn detect(display: &gdk::Display) -> Result<Self, String> {
        if crate::platform::env::is_gdk_x11(display) {
            Ok(Self::X11(Rc::new(x11::Backend::load()?)))
        } else if crate::platform::env::is_gdk_wayland(display) {
            Ok(Self::Layer(Rc::new(layer_shell::Backend::load()?)))
        } else {
            Err(t("The desktop service is unavailable"))
        }
    }
    pub fn menu_kind(&self) -> MenuKind {
        match self {
            Self::Layer(_) => MenuKind::Popover,
            Self::X11(_) => MenuKind::Overlay,
        }
    }
    pub fn needs_map_scale_probe(&self) -> bool {
        matches!(self, Self::Layer(_))
    }
    pub fn needs_continuous_frame_timings(&self) -> bool {
        matches!(self, Self::X11(_))
    }
    pub fn needs_explicit_focus(&self) -> bool {
        matches!(self, Self::X11(_))
    }
    pub fn capture_rectangles(&self, outputs: &[Output]) -> Result<Vec<Bounds>, String> {
        match self {
            Self::X11(_) => Ok(vec![
                Selection::new(outputs.to_vec(), vec![], None)
                    .ok_or_else(|| t("Invalid monitor layout"))?
                    .limit,
            ]),
            Self::Layer(_) => Ok(outputs.iter().map(|o| o.rect).collect()),
        }
    }
    pub fn prepare_capture(
        &self,
        window: &gtk::Window,
        rect: Bounds,
        monitor: Option<&gdk::Monitor>,
        notify: Rc<dyn Fn(Option<String>)>,
        signals: Signals,
    ) -> Result<(), String> {
        match self {
            Self::X11(api) => api.prepare_capture(window, rect, notify, signals),
            Self::Layer(api) => {
                api.capture(window, monitor.ok_or_else(|| t("Invalid monitor layout"))?);
                Ok(())
            }
        }
    }
    pub fn pin_canvas(&self, rect: Bounds, outputs: &[Output]) -> Bounds {
        match self {
            Self::X11(_) => x11::host_rect(rect, outputs),
            Self::Layer(_) => rect,
        }
    }
    pub fn prepare_pin(
        &self,
        window: &gtk::Window,
        canvas: Bounds,
        monitor: &gdk::Monitor,
        role: PinRole,
    ) -> Result<(), String> {
        match self {
            Self::X11(api) => {
                window.set_focusable(role != PinRole::Menu);
                window.set_resizable(false);
                window.set_size_request(canvas.width as i32, canvas.height as i32);
                gtk::prelude::WidgetExt::realize(window);
                api.pin(window, canvas, false, false, false)
            }
            Self::Layer(api) => api.pin(window, monitor, role),
        }
    }
    pub fn apply_input_region(&self, surface: &gdk::Surface, region: &cairo::Region, force: bool) {
        match self {
            Self::X11(_) => x11::Backend::apply_input_region(surface, region, force),
            Self::Layer(_) => layer_shell::Backend::apply_input_region(surface, region),
        }
    }
    pub fn set_pin_keyboard(
        &self,
        window: &gtk::Window,
        canvas: Bounds,
        role: PinRole,
        enabled: bool,
        focus: bool,
        release: bool,
    ) -> Result<(), String> {
        match self {
            Self::X11(api) => {
                window.set_focusable(enabled);
                api.pin(window, canvas, enabled, focus, release)
            }
            Self::Layer(api) => {
                api.edit(window, role, enabled);
                Ok(())
            }
        }
    }
    pub fn report_frame_timings(&self, window: &gtk::Window) {
        if let Self::X11(api) = self {
            api.report_frame_timings(window);
        }
    }
    pub fn watch_menu(&self, dismiss: impl Fn() + 'static) -> MenuWatch {
        MenuWatch {
            _x11: match self {
                Self::X11(_) => Some(x11::watch_menu(dismiss)),
                Self::Layer(_) => None,
            },
        }
    }
    pub async fn wait_presented(
        &self,
        window: &gtk::Window,
        mode: PresentBarrier,
        cancel: &gio::Cancellable,
    ) -> Result<(), String> {
        match self {
            Self::X11(_) => x11::wait_presented(window, mode, cancel).await,
            Self::Layer(_) => layer_shell::wait_presented(window, mode, cancel).await,
        }
    }
}
