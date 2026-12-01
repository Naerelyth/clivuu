//! Desktop service display policy. Capture APIs are deliberately independent.
use super::env::{DesktopProfile, DisplayBackend};
use clivuu_core::i18n::t;
use gtk::gio;
use std::{ffi::OsString, os::unix::process::CommandExt, process::Command};

/// Regular UI and host subprocesses must not inherit layer-shell's preload hook.
pub fn without_layer_shell(preload: &str) -> String {
    preload
        .split([':', ' '])
        .filter(|s| {
            !s.is_empty()
                && std::path::Path::new(s)
                    .file_name()
                    .is_none_or(|n| n != "libgtk4-layer-shell.so.0")
        })
        .collect::<Vec<_>>()
        .join(":")
}

/// Remove `libgtk4-layer-shell.so.0` and `CLIVUU_LAYER_PRELOADED` from a child `Command`.
pub fn strip_layer_shell_from_command(command: &mut Command) {
    if let Ok(preload) = std::env::var("LD_PRELOAD") {
        let stripped = without_layer_shell(&preload);
        if stripped.is_empty() {
            command.env_remove("LD_PRELOAD");
        } else {
            command.env("LD_PRELOAD", stripped);
        }
    }
    command.env_remove("CLIVUU_LAYER_PRELOADED");
}

/// Remove `libgtk4-layer-shell.so.0` and `CLIVUU_LAYER_PRELOADED` from a `gio::SubprocessLauncher`.
pub fn strip_layer_shell_from_launcher(launcher: &gio::SubprocessLauncher) {
    if let Ok(preload) = std::env::var("LD_PRELOAD") {
        let stripped = without_layer_shell(&preload);
        if stripped.is_empty() {
            launcher.unsetenv("LD_PRELOAD");
        } else {
            launcher.setenv("LD_PRELOAD", &stripped, true);
        }
    }
    launcher.unsetenv("CLIVUU_LAYER_PRELOADED");
}

/// Prefer a sibling bundled `libgtk4-layer-shell.so.0` (e.g. AppImage) before
/// falling back to the system dynamic linker search path.
fn layer_shell_preload_target(executable: &std::path::Path) -> OsString {
    if let Some(bundled) = executable
        .parent()
        .and_then(|dir| dir.parent())
        .map(|prefix| prefix.join("lib/libgtk4-layer-shell.so.0"))
        && bundled.is_file()
    {
        return bundled.into_os_string();
    }
    OsString::from("libgtk4-layer-shell.so.0")
}

/// Re-exec before GTK initialization: avoids unsafe process-global env mutation
/// and loads layer-shell before libwayland, for CLI and direct desktop launches.
pub fn bootstrap() -> Result<(), String> {
    let profile = DesktopProfile::detect();
    let backend = profile.service_backend();
    if backend == DisplayBackend::X11 && !profile.has_x11_display {
        return Err(t("The desktop service is unavailable"));
    }
    let preload =
        backend == DisplayBackend::Wayland && std::env::var_os("CLIVUU_LAYER_PRELOADED").is_none();
    if preload || std::env::var("GDK_BACKEND").as_deref() != Ok(backend.as_str()) {
        let executable = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut command = Command::new(&executable);
        command
            .args(std::env::args_os().skip(1))
            .env("GDK_BACKEND", backend.as_str());
        if preload {
            let mut libraries = layer_shell_preload_target(&executable);
            if let Some(previous) = std::env::var_os("LD_PRELOAD") {
                libraries.push(":");
                libraries.push(previous);
            }
            command
                .env("LD_PRELOAD", libraries)
                .env("CLIVUU_LAYER_PRELOADED", "1");
        }
        return Err(command.exec().to_string());
    }
    gtk::gdk::set_allowed_backends(backend.as_str());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn select(
        wayland_display: bool,
        x11_display: bool,
        session: Option<&str>,
        desktop: Option<&str>,
    ) -> DisplayBackend {
        DesktopProfile::from_vars(wayland_display, x11_display, session, desktop, false, false)
            .service_backend()
    }
    #[test]
    fn wayland_desktops_do_not_fall_back_to_an_available_x_display() {
        for desktop in ["KDE", "niri", "Hyprland", "sway", "unknown"] {
            for x11 in [false, true] {
                assert_eq!(
                    select(true, x11, Some("wayland"), Some(desktop)),
                    DisplayBackend::Wayland
                );
                assert_eq!(
                    select(false, x11, Some("wayland"), Some(desktop)),
                    DisplayBackend::Wayland
                );
            }
        }
        assert_eq!(
            select(true, true, Some("wayland"), Some("ubuntu:GNOME")),
            DisplayBackend::X11
        );
        assert_eq!(
            select(false, true, Some("x11"), Some("KDE")),
            DisplayBackend::X11
        );
        assert_eq!(
            select(false, true, Some("x11"), Some("GNOME")),
            DisplayBackend::X11
        );
    }
    #[test]
    fn bundled_layer_shell_is_preferred_and_stripped_on_subsequent_launches() {
        let root = std::env::temp_dir().join(format!(
            "clivuu-display-test-{}",
            gtk::glib::uuid_string_random()
        ));
        let exe = root.join("libexec/clivuu-desktop");
        std::fs::create_dir_all(root.join("libexec")).unwrap();
        assert_eq!(
            layer_shell_preload_target(&exe),
            OsString::from("libgtk4-layer-shell.so.0")
        );
        std::fs::create_dir_all(root.join("lib")).unwrap();
        let bundled = root.join("lib/libgtk4-layer-shell.so.0");
        std::fs::write(&bundled, b"").unwrap();
        assert_eq!(layer_shell_preload_target(&exe), bundled.as_os_str());
        assert_eq!(
            without_layer_shell(&format!("{}:/usr/lib/libfoo.so", bundled.display())),
            "/usr/lib/libfoo.so"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
