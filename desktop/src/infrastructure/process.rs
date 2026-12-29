//! Cancellable subprocess IO without a shell, synchronous waits or UI workers.
use clivuu_core::i18n::t;
use gtk::{gio, glib, prelude::*};
use std::{ffi::OsStr, process::Command};

const APPIMAGE_HOST_VARS: &[&str] = &[
    "GSETTINGS_SCHEMA_DIR",
    "GDK_PIXBUF_MODULE_FILE",
    "GIO_MODULE_DIR",
    "GTK_PATH",
    "GST_PLUGIN_SYSTEM_PATH_1_0",
    "GST_PLUGIN_SCANNER",
    "GST_REGISTRY",
];

/// Marker indicating `GSK_RENDERER` was set by Clivuu's display bootstrap
/// rather than the user's environment.
pub const RENDERER_OVERRIDDEN_ENV: &str = "CLIVUU_RENDERER_OVERRIDDEN";
/// Marker indicating `display::bootstrap` has already probed NVIDIA X11/EGL/Vulkan
/// and re-exec'd into a clean address space.
pub const X11_PROBED_ENV: &str = "CLIVUU_X11_PROBED";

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

pub(crate) fn strip_renderer_override_from_command_if(command: &mut Command, overridden: bool) {
    if overridden {
        command.env_remove("GSK_RENDERER");
    }
    command.env_remove(RENDERER_OVERRIDDEN_ENV);
    command.env_remove(X11_PROBED_ENV);
}

/// Remove `GSK_RENDERER` when it was injected by Clivuu's display bootstrap
/// rather than explicitly configured by the user, plus internal probe markers.
pub fn strip_renderer_override_from_command(command: &mut Command) {
    strip_renderer_override_from_command_if(
        command,
        std::env::var_os(RENDERER_OVERRIDDEN_ENV).is_some(),
    );
}

pub(crate) fn strip_renderer_override_from_launcher_if(
    launcher: &gio::SubprocessLauncher,
    overridden: bool,
) {
    if overridden {
        launcher.unsetenv("GSK_RENDERER");
    }
    launcher.unsetenv(RENDERER_OVERRIDDEN_ENV);
    launcher.unsetenv(X11_PROBED_ENV);
}

/// Remove `GSK_RENDERER` from a `gio::SubprocessLauncher` when it was injected
/// by Clivuu's display bootstrap rather than explicitly configured by the user,
/// plus internal probe markers.
pub fn strip_renderer_override_from_launcher(launcher: &gio::SubprocessLauncher) {
    strip_renderer_override_from_launcher_if(
        launcher,
        std::env::var_os(RENDERER_OVERRIDDEN_ENV).is_some(),
    );
}

pub(crate) fn strip_layer_shell_from_launch_context_with(
    context: &gio::AppLaunchContext,
    ld_preload: Option<&str>,
) {
    if let Some(preload) = ld_preload {
        let stripped = without_layer_shell(preload);
        if stripped.is_empty() {
            context.unsetenv("LD_PRELOAD");
        } else {
            context.setenv("LD_PRELOAD", &stripped);
        }
    }
    context.unsetenv("CLIVUU_LAYER_PRELOADED");
}

pub(crate) fn strip_renderer_override_from_launch_context_if(
    context: &gio::AppLaunchContext,
    overridden: bool,
) {
    if overridden {
        context.unsetenv("GSK_RENDERER");
    }
    context.unsetenv(RENDERER_OVERRIDDEN_ENV);
    context.unsetenv(X11_PROBED_ENV);
}

pub(crate) fn strip_appimage_overrides_from_launch_context(context: &gio::AppLaunchContext) {
    for name in appimage_overrides() {
        context.unsetenv(name);
    }
}

fn appimage_overrides() -> Vec<&'static str> {
    let Ok(root) = std::env::var("CLIVUU_APPIMAGE_ROOT") else {
        return Vec::new();
    };
    if root.is_empty() {
        return Vec::new();
    }
    let prefix = format!("{root}/");
    APPIMAGE_HOST_VARS
        .iter()
        .copied()
        .filter(|name| {
            std::env::var(name)
                .ok()
                .is_some_and(|value| value == root || value.starts_with(&prefix))
        })
        .collect()
}

/// Strip layer-shell preload and AppImage-private runtime overrides before spawning
/// an external host binary (such as `ffmpeg`, `ffprobe`, `curl`, `zbarimg`, `lp`,
/// `niri`, or `hyprctl`).
pub fn strip_host_env_from_command(command: &mut Command) {
    strip_layer_shell_from_command(command);
    strip_renderer_override_from_command(command);
    for name in appimage_overrides() {
        command.env_remove(name);
    }
}

/// Strip layer-shell preload and AppImage-private runtime overrides from a
/// `gio::SubprocessLauncher` used for external host binaries.
pub fn strip_host_env_from_launcher(launcher: &gio::SubprocessLauncher) {
    strip_layer_shell_from_launcher(launcher);
    strip_renderer_override_from_launcher(launcher);
    for name in appimage_overrides() {
        launcher.unsetenv(name);
    }
}

/// Construct a `Command` for an external host binary with Clivuu's preload and
/// AppImage-private module paths stripped.
pub fn host_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    strip_host_env_from_command(&mut command);
    command
}

struct Child {
    process: gio::Subprocess,
    complete: bool,
}
impl Drop for Child {
    fn drop(&mut self) {
        if !self.complete {
            self.process.force_exit();
        }
    }
}
pub async fn output(argv: &[&str], cancel: &gio::Cancellable) -> Result<String, String> {
    let launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::STDOUT_PIPE);
    strip_host_env_from_launcher(&launcher);
    let args: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
    let process = launcher.spawn(&args).map_err(|e| e.to_string())?;
    read_output(process, cancel).await
}

pub async fn read_output(
    process: gio::Subprocess,
    cancel: &gio::Cancellable,
) -> Result<String, String> {
    let mut child = Child {
        process,
        complete: false,
    };
    gio::CancellableFuture::new(
        async {
            let stream = child.process.stdout_pipe().unwrap();
            let mut bytes = Vec::new();
            loop {
                let block = stream
                    .read_bytes_future(65536, glib::Priority::DEFAULT)
                    .await
                    .map_err(|e| e.to_string())?;
                if block.is_empty() {
                    break;
                }
                if bytes.len() + block.len() > 8 * 1024 * 1024 {
                    return Err(t("The request is too large"));
                }
                bytes.extend_from_slice(&block);
            }
            child
                .process
                .wait_check_future()
                .await
                .map_err(|e| e.to_string())?;
            child.complete = true;
            String::from_utf8(bytes).map_err(|e| e.to_string())
        },
        cancel.clone(),
    )
    .await
    .map_err(|_| t("Operation cancelled"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_override_stripping_for_command_preserves_user_gsk_renderer() {
        let mut user_set = Command::new("/bin/true");
        strip_renderer_override_from_command_if(&mut user_set, false);
        assert!(user_set.get_envs().all(|(key, _)| key != "GSK_RENDERER"));
        assert!(
            user_set
                .get_envs()
                .any(|(key, value)| key == RENDERER_OVERRIDDEN_ENV && value.is_none())
        );
        assert!(
            user_set
                .get_envs()
                .any(|(key, value)| key == X11_PROBED_ENV && value.is_none())
        );

        let mut injected = Command::new("/bin/true");
        strip_renderer_override_from_command_if(&mut injected, true);
        assert!(
            injected
                .get_envs()
                .any(|(key, value)| key == "GSK_RENDERER" && value.is_none())
        );
        assert!(
            injected
                .get_envs()
                .any(|(key, value)| key == RENDERER_OVERRIDDEN_ENV && value.is_none())
        );
        assert!(
            injected
                .get_envs()
                .any(|(key, value)| key == X11_PROBED_ENV && value.is_none())
        );
    }

    #[test]
    fn renderer_override_stripping_for_subprocess_launcher_preserves_user_gsk_renderer() {
        let read_env = |launcher: &gio::SubprocessLauncher| {
            let child = launcher
                .spawn(&[
                    OsStr::new("/bin/sh"),
                    OsStr::new("-c"),
                    OsStr::new(
                        "printf '%s|%s|%s' \"${GSK_RENDERER-}\" \"${CLIVUU_RENDERER_OVERRIDDEN-}\" \"${CLIVUU_X11_PROBED-}\"",
                    ),
                ])
                .unwrap();
            let (stdout, _) = child
                .communicate_utf8(None, gio::Cancellable::NONE)
                .unwrap();
            stdout.unwrap().to_string()
        };

        let user_launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::STDOUT_PIPE);
        user_launcher.setenv("GSK_RENDERER", "cairo", true);
        user_launcher.setenv(RENDERER_OVERRIDDEN_ENV, "1", true);
        user_launcher.setenv(X11_PROBED_ENV, "1", true);
        strip_renderer_override_from_launcher_if(&user_launcher, false);
        assert_eq!(read_env(&user_launcher), "cairo||");

        let injected_launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::STDOUT_PIPE);
        injected_launcher.setenv("GSK_RENDERER", "vulkan", true);
        injected_launcher.setenv(RENDERER_OVERRIDDEN_ENV, "1", true);
        injected_launcher.setenv(X11_PROBED_ENV, "1", true);
        strip_renderer_override_from_launcher_if(&injected_launcher, true);
        assert_eq!(read_env(&injected_launcher), "||");
    }
}
