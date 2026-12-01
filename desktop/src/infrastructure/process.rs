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
    for name in appimage_overrides() {
        command.env_remove(name);
    }
}

/// Strip layer-shell preload and AppImage-private runtime overrides from a
/// `gio::SubprocessLauncher` used for external host binaries.
pub fn strip_host_env_from_launcher(launcher: &gio::SubprocessLauncher) {
    strip_layer_shell_from_launcher(launcher);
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
