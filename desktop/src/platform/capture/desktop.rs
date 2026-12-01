//! Unified desktop still acquisition across real X11 (XFixes cursor),
//! Wayland one-frame cursor streams, and noninteractive static screenshots.
use super::{cursor, still};
use crate::{
    infrastructure::tasks::TaskPool,
    platform::{env, surfaces::capture::gdk_outputs},
};
use clivuu_core::{
    capture::{Output, Selection},
    i18n::t,
    image::RgbaImage,
};
use gtk::{gdk, gio};
use std::{future::Future, rc::Rc, sync::Arc};

pub struct StillResult {
    pub image: Arc<RgbaImage>,
    pub without_cursor: Option<Arc<RgbaImage>>,
    pub outputs: Vec<Output>,
    pub pointer: Option<[f64; 2]>,
}

/// Capture the desktop image according to display and cursor capabilities.
/// `acquire_static` lets the caller reuse a persistent `Screenshot` portal proxy.
#[expect(
    clippy::too_many_arguments,
    reason = "Combines display layout, cursor policy, static screenshot provider, and cancellation"
)]
pub async fn acquire<F, Fut>(
    connection: &gio::DBusConnection,
    display: &gdk::Display,
    pool: &Rc<TaskPool>,
    outputs: &[Output],
    capture_cursor: bool,
    include_clean: bool,
    need_pointer_location: bool,
    cancel: &gio::Cancellable,
    acquire_static: F,
) -> Result<StillResult, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Arc<RgbaImage>, String>>,
{
    let layout = Selection::new(outputs.to_vec(), vec![], None)
        .ok_or_else(|| t("Invalid monitor layout"))?;
    let real_x11 = env::is_real_x11(display);
    if capture_cursor && !real_x11 {
        let captured = still::capture(connection, pool, outputs, include_clean, cancel).await?;
        return Ok(StillResult {
            image: captured.image,
            without_cursor: captured.without_cursor,
            outputs: captured.outputs,
            pointer: None,
        });
    }

    let root_outputs = gdk_outputs(display);
    let root = Selection::new(root_outputs.clone(), vec![], None)
        .ok_or_else(|| t("Invalid monitor layout"))?
        .limit;
    let root_scale = root_outputs[0].scale;

    let x11_cursor = if capture_cursor && real_x11 {
        Some(cursor::snapshot(pool, cancel).await?)
    } else {
        None
    };

    let pointer = if real_x11 && need_pointer_location {
        let pt = if let Some(c) = x11_cursor.as_ref() {
            [c.x as f64, c.y as f64]
        } else {
            cursor::position(pool, cancel).await?
        };
        Some(cursor::desktop_point(pt, root, root_scale, layout.limit))
    } else {
        None
    };

    let image = acquire_static().await?;
    let (image, without_cursor) = if let Some(c) = x11_cursor {
        let clean = include_clean.then(|| image.clone());
        let composited = cursor::composite(image, c, root, root_scale, pool, cancel).await?;
        (composited, clean)
    } else {
        (image, None)
    };

    Ok(StillResult {
        image,
        without_cursor,
        outputs: outputs.to_vec(),
        pointer,
    })
}
