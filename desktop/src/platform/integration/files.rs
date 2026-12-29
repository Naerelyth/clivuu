//! Standard file-manager integration; action labels follow the system locale.
use gtk::{gio, prelude::*};

pub fn show_label() -> String {
    clivuu_core::i18n::translate_system("Show in Files")
}

fn sanitize_launch_context(
    context: &gio::AppLaunchContext,
    strip_gdk_backend: bool,
    renderer_overridden: bool,
    ld_preload: Option<&str>,
) {
    crate::infrastructure::process::strip_layer_shell_from_launch_context_with(context, ld_preload);
    crate::infrastructure::process::strip_renderer_override_from_launch_context_if(
        context,
        renderer_overridden,
    );
    crate::infrastructure::process::strip_appimage_overrides_from_launch_context(context);
    if strip_gdk_backend {
        context.unsetenv("GDK_BACKEND");
    }
}

fn launch_context() -> gio::AppLaunchContext {
    let context = gio::AppLaunchContext::new();
    sanitize_launch_context(
        &context,
        crate::platform::env::capabilities().needs_isolated_native_ui,
        std::env::var_os(crate::infrastructure::process::RENDERER_OVERRIDDEN_ENV).is_some(),
        std::env::var("LD_PRELOAD").ok().as_deref(),
    );
    context
}

pub async fn show(connection: &gio::DBusConnection, file: &gio::File) -> Result<(), String> {
    match connection
        .call_future(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1",
            "ShowItems",
            Some(&(vec![file.uri().to_string()], "").to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            5000,
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(error)
            if error.matches(gio::DBusError::ServiceUnknown)
                || error.matches(gio::DBusError::NameHasNoOwner)
                || error.matches(gio::DBusError::UnknownMethod)
                || error.matches(gio::DBusError::UnknownInterface) =>
        {
            let directory = file.parent().unwrap_or_else(|| file.clone());
            let context = launch_context();
            gio::AppInfo::launch_default_for_uri_future(&directory.uri(), Some(&context))
                .await
                .map_err(|e| e.to_string())
        }
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::process::{RENDERER_OVERRIDDEN_ENV, X11_PROBED_ENV};

    fn env_value(context: &gio::AppLaunchContext, key: &str) -> Option<String> {
        let prefix = format!("{key}=");
        context.environment().into_iter().find_map(|entry| {
            entry
                .to_str()
                .and_then(|s| s.strip_prefix(&prefix))
                .map(str::to_owned)
        })
    }

    #[test]
    fn fallback_launch_context_strips_service_overrides_and_layer_shell() {
        let context = gio::AppLaunchContext::new();
        context.setenv("GDK_BACKEND", "x11");
        context.setenv("GSK_RENDERER", "vulkan");
        context.setenv(RENDERER_OVERRIDDEN_ENV, "1");
        context.setenv(X11_PROBED_ENV, "1");
        context.setenv("CLIVUU_LAYER_PRELOADED", "1");
        context.setenv(
            "LD_PRELOAD",
            "/usr/lib/libgtk4-layer-shell.so.0:/usr/lib/libkeep.so",
        );

        sanitize_launch_context(
            &context,
            true,
            true,
            Some("/usr/lib/libgtk4-layer-shell.so.0:/usr/lib/libkeep.so"),
        );

        assert_eq!(env_value(&context, "GDK_BACKEND"), None);
        assert_eq!(env_value(&context, "GSK_RENDERER"), None);
        assert_eq!(env_value(&context, RENDERER_OVERRIDDEN_ENV), None);
        assert_eq!(env_value(&context, X11_PROBED_ENV), None);
        assert_eq!(env_value(&context, "CLIVUU_LAYER_PRELOADED"), None);
        assert_eq!(
            env_value(&context, "LD_PRELOAD").as_deref(),
            Some("/usr/lib/libkeep.so")
        );
    }

    #[test]
    fn fallback_launch_context_preserves_user_renderer_and_non_isolated_backend() {
        let context = gio::AppLaunchContext::new();
        context.setenv("GDK_BACKEND", "wayland");
        context.setenv("GSK_RENDERER", "cairo");
        context.setenv(RENDERER_OVERRIDDEN_ENV, "1");
        context.setenv(X11_PROBED_ENV, "1");
        context.setenv("CLIVUU_LAYER_PRELOADED", "1");
        context.setenv("LD_PRELOAD", "libgtk4-layer-shell.so.0");

        sanitize_launch_context(&context, false, false, Some("libgtk4-layer-shell.so.0"));

        assert_eq!(
            env_value(&context, "GDK_BACKEND").as_deref(),
            Some("wayland")
        );
        assert_eq!(
            env_value(&context, "GSK_RENDERER").as_deref(),
            Some("cairo")
        );
        assert_eq!(env_value(&context, RENDERER_OVERRIDDEN_ENV), None);
        assert_eq!(env_value(&context, X11_PROBED_ENV), None);
        assert_eq!(env_value(&context, "CLIVUU_LAYER_PRELOADED"), None);
        assert_eq!(env_value(&context, "LD_PRELOAD"), None);
    }
}
