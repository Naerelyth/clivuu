//! Desktop service display policy. Capture APIs are deliberately independent.
use super::{
    env::{DesktopProfile, DisplayBackend},
    nvidia_x11,
};
use crate::infrastructure::process::{RENDERER_OVERRIDDEN_ENV, X11_PROBED_ENV};
use clivuu_core::i18n::t;
use std::{
    ffi::{OsStr, OsString},
    os::unix::process::CommandExt,
    path::Path,
    process::Command,
};

pub use crate::infrastructure::process::without_layer_shell;

/// Prefer a sibling bundled `libgtk4-layer-shell.so.0` (e.g. AppImage) before
/// falling back to the system dynamic linker search path.
fn layer_shell_preload_target(executable: &Path) -> OsString {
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

#[derive(Clone, Copy, Default)]
struct X11RendererEnv<'a> {
    gsk_renderer: Option<&'a OsStr>,
    gdk_disable: Option<&'a str>,
    gdk_debug: Option<&'a str>,
    gsk_gpu_disable: Option<&'a str>,
    always_software: Option<&'a str>,
    x11_probed: bool,
}

fn has_explicit_renderer(gsk_renderer: Option<&OsStr>) -> bool {
    gsk_renderer.is_some_and(|raw| match raw.to_str() {
        Some(s) => !s.trim().is_empty(),
        None => !raw.is_empty(),
    })
}

fn is_mesa_truthy(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "t" | "yes" | "y" | "on"
        )
    })
}

fn parse_debug_tokens(value: Option<&str>) -> impl Iterator<Item = &str> {
    value
        .into_iter()
        .flat_map(|raw| raw.split([':', ';', ',', ' ', '\t']))
        .filter(|tok| !tok.is_empty())
}

fn gdk_disables_override(gdk_disable: Option<&str>) -> bool {
    parse_debug_tokens(gdk_disable).any(|tok| {
        tok.eq_ignore_ascii_case("vulkan")
            || tok.eq_ignore_ascii_case("all")
            || tok.eq_ignore_ascii_case("egl")
    })
}

fn gdk_debug_disables_vulkan(gdk_debug: Option<&str>) -> bool {
    parse_debug_tokens(gdk_debug).any(|tok| tok.eq_ignore_ascii_case("vulkan-disable"))
}

fn gsk_gpu_disables_vulkan(gsk_gpu_disable: Option<&str>) -> bool {
    parse_debug_tokens(gsk_gpu_disable)
        .any(|tok| tok.eq_ignore_ascii_case("vulkan") || tok.eq_ignore_ascii_case("all"))
}

/// On X11/XWayland, GTK4 defaults to EGL (`GskGLRenderer`) instead of Vulkan.
/// NVIDIA's `egl-x11` (`libnvidia-egl-xlib`) allocates `GBM_BO_USE_SCANOUT`
/// contiguous VRAM buffers and crashes with SIGSEGV on allocation failure
/// (NVIDIA/egl-x11#48), which is easily hit on low-VRAM GPUs with multi-monitor
/// or fractional-scaled XWayland capture overlays. Prefer hardware Vulkan when
/// the user has not chosen a renderer or disabled Vulkan/EGL.
fn should_probe_x11_vulkan(backend: DisplayBackend, env: X11RendererEnv<'_>) -> bool {
    backend == DisplayBackend::X11
        && !env.x11_probed
        && !has_explicit_renderer(env.gsk_renderer)
        && !is_mesa_truthy(env.always_software)
        && !gdk_disables_override(env.gdk_disable)
        && !gdk_debug_disables_vulkan(env.gdk_debug)
        && !gsk_gpu_disables_vulkan(env.gsk_gpu_disable)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BootstrapPlan {
    reexec: bool,
    preload: bool,
    probed: bool,
    renderer_override: Option<&'static str>,
}

fn plan_bootstrap(
    backend: DisplayBackend,
    current_gdk_backend: Option<&str>,
    layer_preloaded: bool,
    renderer_env: X11RendererEnv<'_>,
    has_proprietary_nvidia: bool,
    probe_vulkan: impl FnOnce() -> bool,
) -> BootstrapPlan {
    let preload = backend == DisplayBackend::Wayland && !layer_preloaded;
    let mut probed = false;
    let mut renderer_override = None;
    if should_probe_x11_vulkan(backend, renderer_env) && has_proprietary_nvidia {
        // Once X11/EGL/Vulkan libraries are loaded for probing, always re-exec
        // into a clean address space with `CLIVUU_X11_PROBED=1` regardless of
        // the outcome so the surviving GTK process never loads or unloads probe
        // driver stacks.
        probed = true;
        if probe_vulkan() {
            renderer_override = Some("vulkan");
        }
    }
    let reexec = preload || probed || current_gdk_backend != Some(backend.as_str());
    BootstrapPlan {
        reexec,
        preload,
        probed,
        renderer_override,
    }
}

/// Re-exec before GTK initialization: avoids unsafe process-global env mutation
/// and loads layer-shell before libwayland, for CLI and direct desktop launches.
pub fn bootstrap() -> Result<(), String> {
    let profile = DesktopProfile::detect();
    let backend = profile.service_backend();
    if backend == DisplayBackend::X11 && !profile.has_x11_display {
        return Err(t("The desktop service is unavailable"));
    }

    let current_gdk_backend = std::env::var("GDK_BACKEND").ok();
    let gsk_renderer = std::env::var_os("GSK_RENDERER");
    let gdk_disable = std::env::var("GDK_DISABLE").ok();
    let gdk_debug = std::env::var("GDK_DEBUG").ok();
    let gsk_gpu_disable = std::env::var("GSK_GPU_DISABLE").ok();
    let always_software = std::env::var("LIBGL_ALWAYS_SOFTWARE").ok();
    let renderer_env = X11RendererEnv {
        gsk_renderer: gsk_renderer.as_deref(),
        gdk_disable: gdk_disable.as_deref(),
        gdk_debug: gdk_debug.as_deref(),
        gsk_gpu_disable: gsk_gpu_disable.as_deref(),
        always_software: always_software.as_deref(),
        x11_probed: std::env::var_os(X11_PROBED_ENV).is_some(),
    };

    let plan = plan_bootstrap(
        backend,
        current_gdk_backend.as_deref(),
        std::env::var_os("CLIVUU_LAYER_PRELOADED").is_some(),
        renderer_env,
        nvidia_x11::has_proprietary_nvidia(),
        nvidia_x11::probe_vulkan_override,
    );

    if plan.reexec {
        let executable = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut command = Command::new(&executable);
        command
            .args(std::env::args_os().skip(1))
            .env("GDK_BACKEND", backend.as_str());
        if plan.probed {
            command.env(X11_PROBED_ENV, "1");
        }
        if let Some(renderer) = plan.renderer_override {
            command
                .env("GSK_RENDERER", renderer)
                .env(RENDERER_OVERRIDDEN_ENV, "1");
        }
        if plan.preload {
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
    use std::os::unix::ffi::OsStrExt;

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
    fn x11_vulkan_probe_policy_respects_all_env_overrides_and_delimiters() {
        assert!(should_probe_x11_vulkan(
            DisplayBackend::X11,
            X11RendererEnv::default()
        ));
        assert!(should_probe_x11_vulkan(
            DisplayBackend::X11,
            X11RendererEnv {
                gsk_renderer: Some(OsStr::new("  ")),
                gdk_disable: Some("dmabuf;gl-debug"),
                gdk_debug: Some("opengl"),
                gsk_gpu_disable: Some("ngl"),
                always_software: Some("0"),
                x11_probed: false,
            }
        ));
        assert!(!should_probe_x11_vulkan(
            DisplayBackend::Wayland,
            X11RendererEnv::default()
        ));
        assert!(!should_probe_x11_vulkan(
            DisplayBackend::X11,
            X11RendererEnv {
                x11_probed: true,
                ..Default::default()
            }
        ));

        // Explicit GSK_RENDERER (including non-UTF-8 non-empty values) must not be overridden.
        for renderer in [
            OsStr::new("gl"),
            OsStr::new("cairo"),
            OsStr::from_bytes(b"\xff"),
        ] {
            assert!(!should_probe_x11_vulkan(
                DisplayBackend::X11,
                X11RendererEnv {
                    gsk_renderer: Some(renderer),
                    ..Default::default()
                }
            ));
        }

        // GDK_DISABLE delimiters (:, ;, ,, space, tab) and vulkan/all/egl tokens.
        for disable in [
            "vulkan",
            "dmabuf:Vulkan",
            "dmabuf;vulkan",
            "dmabuf,all",
            "dmabuf egl",
            "dmabuf\tEGL",
            "all",
        ] {
            assert!(
                !should_probe_x11_vulkan(
                    DisplayBackend::X11,
                    X11RendererEnv {
                        gdk_disable: Some(disable),
                        ..Default::default()
                    }
                ),
                "expected GDK_DISABLE={disable:?} to skip override"
            );
        }

        // GDK_DEBUG=vulkan-disable and GSK_GPU_DISABLE=vulkan/all.
        for debug in [
            "vulkan-disable",
            "opengl;Vulkan-Disable",
            "misc,vulkan-disable",
        ] {
            assert!(
                !should_probe_x11_vulkan(
                    DisplayBackend::X11,
                    X11RendererEnv {
                        gdk_debug: Some(debug),
                        ..Default::default()
                    }
                ),
                "expected GDK_DEBUG={debug:?} to skip override"
            );
        }
        for gpu_disable in ["vulkan", "foo:all", "bar;Vulkan"] {
            assert!(
                !should_probe_x11_vulkan(
                    DisplayBackend::X11,
                    X11RendererEnv {
                        gsk_gpu_disable: Some(gpu_disable),
                        ..Default::default()
                    }
                ),
                "expected GSK_GPU_DISABLE={gpu_disable:?} to skip override"
            );
        }

        // Mesa LIBGL_ALWAYS_SOFTWARE truthy values.
        for truthy in ["1", "true", "TRUE", "t", "T", "yes", "y", "Y", "on", " ON "] {
            assert!(
                !should_probe_x11_vulkan(
                    DisplayBackend::X11,
                    X11RendererEnv {
                        always_software: Some(truthy),
                        ..Default::default()
                    }
                ),
                "expected LIBGL_ALWAYS_SOFTWARE={truthy:?} to skip override"
            );
        }
        for falsy in ["0", "false", "f", "no", "n", "off", ""] {
            assert!(
                should_probe_x11_vulkan(
                    DisplayBackend::X11,
                    X11RendererEnv {
                        always_software: Some(falsy),
                        ..Default::default()
                    }
                ),
                "expected LIBGL_ALWAYS_SOFTWARE={falsy:?} to allow probe"
            );
        }
    }

    #[test]
    fn bootstrap_plan_is_idempotent_across_reexec_for_positive_and_negative_probes() {
        // Positive probe: Process 1 probes once and re-execs with vulkan + X11_PROBED.
        let mut calls = 0;
        let first = plan_bootstrap(
            DisplayBackend::X11,
            None,
            false,
            X11RendererEnv::default(),
            true,
            || {
                calls += 1;
                true
            },
        );
        assert_eq!(calls, 1);
        assert_eq!(
            first,
            BootstrapPlan {
                reexec: true,
                preload: false,
                probed: true,
                renderer_override: Some("vulkan"),
            }
        );

        // Process 2 sees GDK_BACKEND=x11, GSK_RENDERER=vulkan, CLIVUU_X11_PROBED=1:
        // must neither probe again nor re-exec.
        let second = plan_bootstrap(
            DisplayBackend::X11,
            Some("x11"),
            false,
            X11RendererEnv {
                gsk_renderer: Some(OsStr::new("vulkan")),
                x11_probed: true,
                ..Default::default()
            },
            true,
            || {
                calls += 1;
                true
            },
        );
        assert_eq!(calls, 1);
        assert_eq!(
            second,
            BootstrapPlan {
                reexec: false,
                preload: false,
                probed: false,
                renderer_override: None,
            }
        );

        // Negative probe (e.g. Optimus running on iGPU or old NVIDIA without Vulkan)
        // even when GDK_BACKEND=x11 is already set: Process 1 still re-execs into a
        // clean address space with CLIVUU_X11_PROBED=1, and Process 2 skips probing.
        let mut neg_calls = 0;
        let neg_first = plan_bootstrap(
            DisplayBackend::X11,
            Some("x11"),
            false,
            X11RendererEnv::default(),
            true,
            || {
                neg_calls += 1;
                false
            },
        );
        assert_eq!(neg_calls, 1);
        assert_eq!(
            neg_first,
            BootstrapPlan {
                reexec: true,
                preload: false,
                probed: true,
                renderer_override: None,
            }
        );

        let neg_second = plan_bootstrap(
            DisplayBackend::X11,
            Some("x11"),
            false,
            X11RendererEnv {
                x11_probed: true,
                ..Default::default()
            },
            true,
            || {
                neg_calls += 1;
                false
            },
        );
        assert_eq!(neg_calls, 1);
        assert_eq!(
            neg_second,
            BootstrapPlan {
                reexec: false,
                preload: false,
                probed: false,
                renderer_override: None,
            }
        );

        // Non-NVIDIA host (no /dev/nvidiactl or /sys/module/nvidia): never probes or extra re-execs.
        let mut skipped_calls = 0;
        let non_nvidia = plan_bootstrap(
            DisplayBackend::X11,
            Some("x11"),
            false,
            X11RendererEnv::default(),
            false,
            || {
                skipped_calls += 1;
                true
            },
        );
        assert_eq!(skipped_calls, 0);
        assert_eq!(
            non_nvidia,
            BootstrapPlan {
                reexec: false,
                preload: false,
                probed: false,
                renderer_override: None,
            }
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
