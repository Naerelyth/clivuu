//! Single source of truth for desktop session, compositor, and display capabilities.
//!
//! Upper layers (`application`, `editor`, `ui`) consume capability flags rather
//! than probing desktop names, display class names, or environment variables directly.
use gtk::{gdk, prelude::*};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    Wayland,
    X11,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayBackend {
    Wayland,
    X11,
}

impl DisplayBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wayland => "wayland",
            Self::X11 => "x11",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compositor {
    Gnome,
    Hyprland,
    Niri,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayCapabilities {
    /// Whether `pin-gnome-focus` applies to this desktop session.
    pub supports_pin_focus_toggle: bool,
    /// Whether regular GTK windows should run in an isolated native-backend process.
    pub needs_isolated_native_ui: bool,
    /// Whether a native compositor window-geometry query provider is present.
    pub supports_window_detection: bool,
    /// Whether cursor-enabled standard capture uses a one-frame compositor stream.
    pub uses_stream_cursor_capture: bool,
    /// Whether GNOME Mutter ScreenCast/DisplayConfig D-Bus integration applies.
    pub uses_mutter_screencast: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopProfile {
    pub session: SessionKind,
    pub compositor: Compositor,
    pub has_wayland_display: bool,
    pub has_x11_display: bool,
    pub has_hyprland_ipc: bool,
    pub has_niri_ipc: bool,
}

impl DesktopProfile {
    pub fn from_vars(
        has_wayland_display: bool,
        has_x11_display: bool,
        session_type: Option<&str>,
        current_desktop: Option<&str>,
        has_hyprland_ipc: bool,
        has_niri_ipc: bool,
    ) -> Self {
        let wayland = has_wayland_display || session_type == Some("wayland");
        let session = if wayland || !has_x11_display {
            SessionKind::Wayland
        } else {
            SessionKind::X11
        };
        let gnome = current_desktop
            .is_some_and(|s| s.split(':').any(|item| item.eq_ignore_ascii_case("GNOME")));
        let compositor = if gnome {
            Compositor::Gnome
        } else if has_hyprland_ipc {
            Compositor::Hyprland
        } else if has_niri_ipc {
            Compositor::Niri
        } else {
            Compositor::Other
        };
        Self {
            session,
            compositor,
            has_wayland_display,
            has_x11_display,
            has_hyprland_ipc,
            has_niri_ipc,
        }
    }

    pub fn detect() -> Self {
        Self::from_vars(
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
            std::env::var_os("DISPLAY").is_some(),
            std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
            std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
            std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some(),
            std::env::var_os("NIRI_SOCKET").is_some(),
        )
    }

    pub fn is_gnome(self) -> bool {
        self.compositor == Compositor::Gnome
    }

    /// Display backend used by the persistent overlay/pin service.
    /// Native Wayland compositors with layer-shell never fall back to X11;
    /// GNOME Wayland uses XWayland because layer-shell is absent.
    pub fn service_backend(self) -> DisplayBackend {
        match self.session {
            SessionKind::Wayland => {
                if self.is_gnome() {
                    DisplayBackend::X11
                } else {
                    DisplayBackend::Wayland
                }
            }
            SessionKind::X11 => DisplayBackend::X11,
        }
    }

    /// Display backend used by regular GTK windows (Preferences, Save dialog, etc.).
    pub fn native_ui_backend(self) -> DisplayBackend {
        match self.session {
            SessionKind::Wayland => DisplayBackend::Wayland,
            SessionKind::X11 => DisplayBackend::X11,
        }
    }

    pub fn capabilities(self) -> DisplayCapabilities {
        DisplayCapabilities {
            supports_pin_focus_toggle: self.is_gnome(),
            needs_isolated_native_ui: self.service_backend() != self.native_ui_backend(),
            supports_window_detection: self.has_hyprland_ipc || self.has_niri_ipc,
            uses_stream_cursor_capture: self.session == SessionKind::Wayland,
            uses_mutter_screencast: self.is_gnome(),
        }
    }
}

pub fn profile() -> DesktopProfile {
    DesktopProfile::detect()
}

pub fn capabilities() -> DisplayCapabilities {
    profile().capabilities()
}

pub fn is_gdk_x11(display: &gdk::Display) -> bool {
    display.type_().name() == "GdkX11Display"
}

pub fn is_gdk_wayland(display: &gdk::Display) -> bool {
    display.type_().name() == "GdkWaylandDisplay"
}

pub(crate) fn is_real_x11(display: &gdk::Display) -> bool {
    is_gdk_x11(display) && profile().session == SessionKind::X11
}

pub(crate) fn is_gnome_x11_display(display: &gdk::Display) -> bool {
    is_gdk_x11(display) && profile().is_gnome()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_profile_selects_expected_backends_and_capabilities() {
        let gnome_wl = DesktopProfile::from_vars(
            true,
            true,
            Some("wayland"),
            Some("ubuntu:GNOME"),
            false,
            false,
        );
        assert_eq!(gnome_wl.service_backend(), DisplayBackend::X11);
        assert_eq!(gnome_wl.native_ui_backend(), DisplayBackend::Wayland);
        assert!(gnome_wl.capabilities().needs_isolated_native_ui);
        assert!(gnome_wl.capabilities().supports_pin_focus_toggle);
        assert!(gnome_wl.capabilities().uses_stream_cursor_capture);
        assert!(gnome_wl.capabilities().uses_mutter_screencast);

        for desktop in ["KDE", "niri", "Hyprland", "sway", "unknown"] {
            let wl = DesktopProfile::from_vars(
                true,
                true,
                Some("wayland"),
                Some(desktop),
                desktop == "Hyprland",
                desktop == "niri",
            );
            assert_eq!(wl.service_backend(), DisplayBackend::Wayland);
            assert_eq!(wl.native_ui_backend(), DisplayBackend::Wayland);
            assert!(!wl.capabilities().needs_isolated_native_ui);
            assert!(!wl.capabilities().supports_pin_focus_toggle);
            assert!(wl.capabilities().uses_stream_cursor_capture);
            assert_eq!(
                wl.capabilities().supports_window_detection,
                matches!(desktop, "Hyprland" | "niri")
            );
        }

        let kde_x11 =
            DesktopProfile::from_vars(false, true, Some("x11"), Some("KDE"), false, false);
        assert_eq!(kde_x11.service_backend(), DisplayBackend::X11);
        assert_eq!(kde_x11.native_ui_backend(), DisplayBackend::X11);
        assert!(!kde_x11.capabilities().needs_isolated_native_ui);
        assert!(!kde_x11.capabilities().uses_stream_cursor_capture);

        let gnome_x11 =
            DesktopProfile::from_vars(false, true, Some("x11"), Some("GNOME"), false, false);
        assert_eq!(gnome_x11.service_backend(), DisplayBackend::X11);
        assert_eq!(gnome_x11.native_ui_backend(), DisplayBackend::X11);
        assert!(!gnome_x11.capabilities().needs_isolated_native_ui);
        assert!(gnome_x11.capabilities().supports_pin_focus_toggle);
    }
}
