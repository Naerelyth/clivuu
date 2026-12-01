//! X11/XWayland surfaces and passive menu observation. No layer-shell calls.
use super::{
    backend::{PaintWait, PresentBarrier, Signals},
    runtime::Library,
};
use clivuu_core::{annotation::Bounds, capture::Output, i18n::t};
use gtk::{cairo, gdk, gio, glib, glib::translate::*, prelude::*};
use std::{
    cell::{Cell, OnceCell, RefCell},
    ffi::{c_char, c_int, c_ulong, c_void},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
type Surface = *mut gdk::ffi::GdkSurface;

struct SurfaceCursorApi {
    _gtk: Library,
    _x11: Library,
    xdisplay: unsafe extern "C" fn(*mut gdk::ffi::GdkDisplay) -> *mut c_void,
    xcursor: unsafe extern "C" fn(*mut gdk::ffi::GdkDisplay, *mut gdk::ffi::GdkCursor) -> c_ulong,
    xid: unsafe extern "C" fn(Surface) -> c_ulong,
    define_cursor: unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong) -> c_int,
    flush: unsafe extern "C" fn(*mut c_void) -> c_int,
}
impl SurfaceCursorApi {
    fn load() -> Option<Self> {
        let gtk = Library::open(c"libgtk-4.so.1").ok()?;
        let x11 = Library::open(c"libX11.so.6").ok()?;
        // SAFETY: public GDK X11 and Xlib entry points, invoked only on GdkX11Display.
        unsafe {
            Some(Self {
                xdisplay: gtk.symbol(c"gdk_x11_display_get_xdisplay").ok()?,
                xcursor: gtk.symbol(c"gdk_x11_display_get_xcursor").ok()?,
                xid: gtk.symbol(c"gdk_x11_surface_get_xid").ok()?,
                define_cursor: x11.symbol(c"XDefineCursor").ok()?,
                flush: x11.symbol(c"XFlush").ok()?,
                _gtk: gtk,
                _x11: x11,
            })
        }
    }
}
thread_local! {
    static SURFACE_CURSOR_API: OnceCell<Option<SurfaceCursorApi>> = const { OnceCell::new() };
}

/// Synchronize the X11 window's own `CWCursor` fallback with GDK's surface cursor.
/// GTK4 skips `XIDefineCursor` until `GDK_ENTER_NOTIFY` populates `surface_under_pointer`;
/// setting `XDefineCursor` ensures newly mapped override-redirect overlays display the
/// themed cursor immediately even if mapped under a stationary pointer or panel click.
fn set_surface_cursor(surface: &gdk::Surface, cursor: Option<&gdk::Cursor>) {
    let display = surface.display();
    if !crate::platform::env::is_gdk_x11(&display) {
        return;
    }
    SURFACE_CURSOR_API.with(|cell| {
        let Some(api) = cell.get_or_init(SurfaceCursorApi::load).as_ref() else {
            return;
        };
        unsafe {
            let xdisplay = (api.xdisplay)(display.to_glib_none().0);
            let xid = (api.xid)(surface.to_glib_none().0);
            if !xdisplay.is_null() && xid != 0 {
                let xcursor = cursor.map_or(0, |c| {
                    (api.xcursor)(display.to_glib_none().0, c.to_glib_none().0)
                });
                (api.define_cursor)(xdisplay, xid, xcursor);
                (api.flush)(xdisplay);
            }
        }
    });
}

/// Keep X11's named-cursor cache in sync with the display's surface scale.
/// GTK normalizes XSettings cursor size to logical pixels, so a scale change
/// can leave that setting unchanged and skip rebuilding physical cursors.
pub struct CursorThemeWatch {
    display: gdk::Display,
    changed: Option<glib::SignalHandlerId>,
    pending: Rc<RefCell<Option<glib::SourceId>>>,
    _library: Rc<Library>,
}
impl CursorThemeWatch {
    pub fn new(display: &gdk::Display) -> Result<Option<Self>, String> {
        if !crate::platform::env::is_gdk_x11(display) {
            return Ok(None);
        }
        let library = Rc::new(Library::open(c"libgtk-4.so.1")?);
        type SetTheme = unsafe extern "C" fn(*mut gdk::ffi::GdkDisplay, *const c_char, c_int);
        // SAFETY: public GDK X11 API, invoked only on a GdkX11Display.
        let set_theme: SetTheme = unsafe { library.symbol(c"gdk_x11_display_set_cursor_theme")? };
        let pending = Rc::new(RefCell::new(None));
        let queued = pending.clone();
        let api = library.clone();
        let changed = display.connect_setting_changed(move |display, name| {
            if name != "gdk-window-scaling-factor" || queued.borrow().is_some() {
                return;
            }
            let display = display.clone();
            let pending = queued.clone();
            let api = api.clone();
            // XSettings updates scale before emitting its remaining settings.
            // Read the final theme and size once that batch has completed.
            let id = glib::idle_add_local_once(move || {
                let _api = api;
                pending.borrow_mut().take();
                let settings = gtk::Settings::for_display(&display);
                if let Some(theme) = settings.gtk_cursor_theme_name() {
                    // GDK applies the current X11 surface scale and refreshes
                    // already installed named cursors, including popup/grab ones.
                    unsafe {
                        set_theme(
                            display.to_glib_none().0,
                            theme.to_glib_none().0,
                            settings.gtk_cursor_theme_size(),
                        );
                    }
                    for window in gtk::Window::list_toplevels()
                        .into_iter()
                        .filter_map(|w| w.downcast::<gtk::Window>().ok())
                    {
                        if gtk::prelude::WidgetExt::display(&window) == display
                            && let Some(surface) = window.surface()
                        {
                            let cursor = window
                                .child()
                                .and_then(|c| c.cursor())
                                .or_else(|| gdk::Cursor::from_name("default", None));
                            set_surface_cursor(&surface, cursor.as_ref());
                        }
                    }
                }
            });
            queued.replace(Some(id));
        });
        Ok(Some(Self {
            display: display.clone(),
            changed: Some(changed),
            pending,
            _library: library,
        }))
    }
}
impl Drop for CursorThemeWatch {
    fn drop(&mut self) {
        if let Some(changed) = self.changed.take() {
            self.display.disconnect(changed);
        }
        if let Some(pending) = self.pending.borrow_mut().take() {
            pending.remove();
        }
    }
}

fn frame_interval_us(_display: &gdk::Display) -> i32 {
    // Override-redirect X11/XWayland surfaces receive no WM frame phase, while
    // GTK4's Vulkan/GL backends present with MAILBOX/swap-interval-0 semantics.
    // A sub-millisecond interval (500 us -> 0 ms GdkFrameClockIdle timer delay)
    // still drains and coalesces each pending X11 MotionNotify batch at event
    // priority before painting immediately for the very next hardware vblank,
    // without queuing idle timers when no redraw is requested.
    500
}

pub(super) struct Backend {
    _library: Library,
    xid: unsafe extern "C" fn(Surface) -> c_ulong,
    taskbar: unsafe extern "C" fn(Surface, c_int),
    pager: unsafe extern "C" fn(Surface, c_int),
    sync: unsafe extern "C" fn(Surface, c_int),
    time: unsafe extern "C" fn(Surface, u32),
}
impl Backend {
    pub fn load() -> Result<Self, String> {
        let lib = Library::open(c"libgtk-4.so.1")?;
        // SAFETY: GDK X11 signatures; loaded only for GdkX11Display.
        unsafe {
            Ok(Self {
                xid: lib.symbol(c"gdk_x11_surface_get_xid")?,
                taskbar: lib.symbol(c"gdk_x11_surface_set_skip_taskbar_hint")?,
                pager: lib.symbol(c"gdk_x11_surface_set_skip_pager_hint")?,
                sync: lib.symbol(c"gdk_x11_surface_set_frame_sync_enabled")?,
                time: lib.symbol(c"gdk_x11_surface_set_user_time")?,
                _library: lib,
            })
        }
    }
    pub fn prepare_capture(
        self: &Rc<Self>,
        window: &gtk::Window,
        rect: Bounds,
        notify: Rc<dyn Fn(Option<String>)>,
        signals: Signals,
    ) -> Result<(), String> {
        window.set_resizable(false);
        window.set_size_request(rect.width.ceil() as i32, rect.height.ceil() as i32);
        gtk::prelude::WidgetExt::realize(window);
        self.capture(window, rect, false)?;
        let sync_window_cursor = |w: &gtk::Window| {
            if let Some(surface) = w.surface() {
                let cursor = w
                    .child()
                    .and_then(|c| c.cursor())
                    .or_else(|| gdk::Cursor::from_name("default", None));
                set_surface_cursor(&surface, cursor.as_ref());
            }
        };
        sync_window_cursor(window);
        if let Some(root) = window.child() {
            let weak = window.downgrade();
            let cursor_id = root.connect_cursor_notify(move |_| {
                if let Some(w) = weak.upgrade() {
                    sync_window_cursor(&w);
                }
            });
            signals.borrow_mut().push((root.upcast(), cursor_id));
        }
        let api = self.clone();
        let active_paint: Rc<RefCell<Option<(gdk::FrameClock, glib::SignalHandlerId)>>> =
            Rc::new(RefCell::new(None));
        let map_paint = active_paint.clone();
        let map_id = window.connect_map(move |w| {
            if let Some((old_clock, old_id)) = map_paint.borrow_mut().take() {
                old_clock.disconnect(old_id);
            }
            api.report_frame_timings(w);
            sync_window_cursor(w);
            // MapNotify precedes Mutter's XWayland/Wayland focus reconciliation.
            let Some(clock) = w.frame_clock() else { return };
            let weak = w.downgrade();
            let api = api.clone();
            let notify = notify.clone();
            let focused = Cell::new(false);
            let id = clock.connect_after_paint(move |_| {
                let Some(w) = weak.upgrade().filter(|w| w.is_mapped()) else {
                    return;
                };
                api.report_frame_timings(&w);
                if !focused.replace(true)
                    && let Err(error) = api.focus_capture(&w)
                {
                    notify(Some(error));
                }
            });
            map_paint.replace(Some((clock, id)));
        });
        signals.borrow_mut().push((window.clone().upcast(), map_id));
        let unmap_paint = active_paint.clone();
        let unmap_id = window.connect_unmap(move |_| {
            if let Some((old_clock, old_id)) = unmap_paint.borrow_mut().take() {
                old_clock.disconnect(old_id);
            }
        });
        signals
            .borrow_mut()
            .push((window.clone().upcast(), unmap_id));
        let destroy_paint = active_paint;
        let destroy_id = window.connect_destroy(move |_| {
            if let Some((old_clock, old_id)) = destroy_paint.borrow_mut().take() {
                old_clock.disconnect(old_id);
            }
        });
        signals
            .borrow_mut()
            .push((window.clone().upcast(), destroy_id));
        Ok(())
    }
    pub fn report_frame_timings(&self, window: &gtk::Window) {
        let Some(surface) = window.surface() else {
            return;
        };
        let xid = unsafe { (self.xid)(surface.to_glib_none().0) };
        let interval = frame_interval_us(&gtk::prelude::WidgetExt::display(window));
        let _ = clivuu_x11::send_frame_timings(xid, interval);
    }
    fn focus_capture(&self, window: &gtk::Window) -> Result<(), String> {
        let surface = window
            .surface()
            .ok_or_else(|| t("The desktop service is unavailable"))?;
        let xid = unsafe { (self.xid)(surface.to_glib_none().0) };
        clivuu_x11::focus_overlay(xid)
    }
    fn capture(
        &self,
        window: &gtk::Window,
        rect: clivuu_core::annotation::Bounds,
        focus: bool,
    ) -> Result<(), String> {
        let api = self;
        let surface = window
            .surface()
            .ok_or_else(|| t("The desktop service is unavailable"))?;
        let scale = f64::from(window.scale_factor());
        // SAFETY: this backend was selected using the concrete X11 display.
        // GDK retains ownership; synchronize before the private Xlib connection.
        let xid = unsafe {
            let s = surface.to_glib_none().0;
            (api.taskbar)(s, 1);
            (api.pager)(s, 1);
            (api.sync)(s, 0);
            (api.time)(s, 0);
            gtk::prelude::WidgetExt::display(window).sync();
            (api.xid)(s)
        };
        clivuu_x11::configure_overlay(
            xid,
            (rect.x * scale).round() as i32,
            (rect.y * scale).round() as i32,
            (rect.width * scale).round() as u32,
            (rect.height * scale).round() as u32,
            focus,
        )
    }
    pub fn pin(
        &self,
        window: &gtk::Window,
        canvas: clivuu_core::annotation::Bounds,
        keyboard: bool,
        focus: bool,
        release: bool,
    ) -> Result<(), String> {
        let api = self;
        let surface = window
            .surface()
            .ok_or_else(|| t("The desktop service is unavailable"))?;
        let scale = f64::from(window.scale_factor());
        let xid = unsafe {
            let s = surface.to_glib_none().0;
            (api.taskbar)(s, 1);
            (api.pager)(s, 1);
            (api.sync)(s, 0);
            (api.time)(s, 0);
            gtk::prelude::WidgetExt::display(window).sync();
            (api.xid)(s)
        };
        let (x, y, w, h) = (
            (canvas.x * scale).round() as i32,
            (canvas.y * scale).round() as i32,
            (canvas.width * scale).round() as u32,
            (canvas.height * scale).round() as u32,
        );
        if release {
            clivuu_x11::release_focus(xid, x, y, w, h)
        } else if keyboard {
            clivuu_x11::configure_overlay(xid, x, y, w, h, focus)
        } else {
            clivuu_x11::configure(xid, x, y, w, h)
        }
    }
    pub fn apply_input_region(surface: &gdk::Surface, region: &cairo::Region, force: bool) {
        if force {
            let bust = cairo::Region::create_rectangle(&cairo::RectangleInt::new(-2, -2, 1, 1));
            surface.set_input_region(&bust);
        }
        surface.set_input_region(region);
    }
}

/// The extra transparent gutter prevents Mutter classifying an X11 OR pin host as
/// fullscreen. It changes the host only, never the image's size or origin.
pub(super) fn host_rect(monitor: Bounds, outputs: &[Output]) -> Bounds {
    let limit = clivuu_core::capture::Selection::new(outputs.to_vec(), vec![], None)
        .map(|s| s.limit)
        .unwrap_or(monitor);
    let mut gutter = 1.;
    while outputs
        .iter()
        .map(|o| o.rect)
        .chain([Bounds {
            x: 0.,
            y: 0.,
            ..limit
        }])
        .any(|r| {
            r.x == monitor.x
                && r.y == monitor.y
                && r.width == monitor.width + gutter
                && r.height == monitor.height + gutter
        })
    {
        gutter += 1.;
    }
    Bounds {
        width: monitor.width + gutter,
        height: monitor.height + gutter,
        ..monitor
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
            let submitted = glib::future_with_timeout(
                Duration::from_secs(2),
                gio::CancellableFuture::new(rx.recv(), cancel.clone()),
            )
            .await
            .map_err(|_| t("The capture stream timed out"))?
            .map_err(|_| t("Operation cancelled"))?
            .map_err(|_| t("Operation cancelled"))?;
            // Flush X11 changes before starting a reader for the new layout.
            gtk::prelude::WidgetExt::display(window).sync();
            // Cross the next frame boundary as well: submitting to XWayland and
            // presenting that buffer in the compositor are separate operations.
            window.queue_draw();
            let counter = glib::future_with_timeout(
                Duration::from_secs(2),
                gio::CancellableFuture::new(
                    async {
                        loop {
                            let counter = rx.recv().await.map_err(|_| t("Operation cancelled"))?;
                            if counter > submitted {
                                return Ok::<_, String>(counter);
                            }
                        }
                    },
                    cancel.clone(),
                ),
            )
            .await
            .map_err(|_| t("The capture stream timed out"))?
            .map_err(|_| t("Operation cancelled"))??;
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

/// A passive observer owns no grabs and cancels all queued work on dismissal.
pub(super) struct MenuWatch(Arc<AtomicBool>);
impl Drop for MenuWatch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
pub(super) fn watch_menu(dismiss: impl Fn() + 'static) -> MenuWatch {
    let stop = Arc::new(AtomicBool::new(false));
    let lease = stop.clone();
    let (tx, rx) = async_channel::bounded(8);
    std::thread::spawn(move || {
        let _ = clivuu_x11::watch_input(
            || lease.load(Ordering::Relaxed),
            move |state| {
                let _ = tx.try_send(state);
                Ok(())
            },
        );
    });
    let lease = stop.clone();
    glib::MainContext::default().spawn_local(async move {
        let mut first = None;
        while let Ok((_, _, mask, escape, focus)) = rx.recv().await {
            if lease.load(Ordering::Relaxed) {
                break;
            }
            if let Some(before) = first {
                if before != focus || escape || mask & 0x48 != 0 {
                    dismiss();
                    break;
                }
            } else {
                first = Some(focus);
            }
        }
    });
    MenuWatch(stop)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn x11_host_rect_adds_gutter_to_avoid_fullscreen_classification() {
        let r = Bounds {
            x: 0.,
            y: 0.,
            width: 1280.,
            height: 800.,
        };
        let outputs = [Output { rect: r, scale: 1. }];
        assert_eq!(host_rect(r, &outputs).width, 1281.);
        assert_eq!(host_rect(r, &outputs).height, 801.);
    }
}
