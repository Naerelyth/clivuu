//! Bounded one-frame Wayland cursor-inclusive capture across Mutter ScreenCast,
//! native Wayland SHM copy protocols (ext-image-copy-capture-v1 / wlr-screencopy),
//! and XDG Portal ScreenCast. The compositor embeds cursor pixels in the same
//! frame; no X11 position, cursor texture or post-capture pointer overlay is involved.
use super::{frames::Frames, session::Session};
use crate::infrastructure::tasks::{TaskError, TaskPool};
use clivuu_core::{
    annotation::Bounds,
    capture::{Output, Selection},
    i18n::t,
    image::{RgbaImage, imageops},
    image_ops,
};
use gtk::{gio, gio::prelude::*, glib};
use std::{future::Future, pin::Pin, rc::Rc, sync::Arc, time::Duration};

const CLEAN_STREAM_GRACE: Duration = Duration::from_millis(250);
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

pub struct Captured {
    pub image: Arc<RgbaImage>,
    pub without_cursor: Option<Arc<RgbaImage>>,
    pub outputs: Vec<Output>,
}

pub async fn capture(
    connection: &gio::DBusConnection,
    pool: &Rc<TaskPool>,
    outputs: &[Output],
    include_clean: bool,
    cancel: &gio::Cancellable,
) -> Result<Captured, String> {
    let limit = Selection::new(outputs.to_vec(), vec![], None)
        .ok_or_else(|| t("Invalid monitor layout"))?
        .limit;
    if crate::platform::env::capabilities().uses_mutter_screencast {
        return capture_mutter(connection, pool, outputs, limit, include_clean, cancel).await;
    }
    if let Some(captured) =
        super::wayland_shm::try_capture(pool, outputs, include_clean, cancel).await?
    {
        return Ok(captured);
    }
    capture_portal(connection, pool, outputs, cancel).await
}

pub(super) async fn teardown_streams(
    readers: Vec<Arc<Frames>>,
    session: &Session,
    pool: &Rc<TaskPool>,
) {
    let stop_futs: Vec<BoxFuture<'_, ()>> = readers
        .iter()
        .map(|reader| -> BoxFuture<'_, ()> { Box::pin(reader.stop(pool)) })
        .collect();
    join_pair(session.close(), join_all(stop_futs)).await;
}

async fn capture_mutter(
    connection: &gio::DBusConnection,
    pool: &Rc<TaskPool>,
    outputs: &[Output],
    limit: Bounds,
    include_clean: bool,
    cancel: &gio::Cancellable,
) -> Result<Captured, String> {
    // Native GNOME capture supports one virtual-desktop area, including
    // mixed-scale monitors and embedded cursor pixels.
    let session = Session::mutter_pair(connection, cancel, limit, include_clean).await?;
    let mut readers = Vec::new();
    let frames: Result<(Arc<RgbaImage>, Option<Arc<RgbaImage>>), String> = async {
        if session.streams.len() == 2 {
            let (r0, r1) = join_pair(
                Frames::open(&session, &session.streams[0], pool),
                Frames::open(&session, &session.streams[1], pool),
            )
            .await;
            // Register every opened reader before `?` so `stop()` never leaks a pipeline.
            if let Ok(r1) = r1 {
                readers.push(r1);
            }
            let primary_reader = r0?;
            readers.insert(0, primary_reader);
        } else {
            let stream = session
                .streams
                .first()
                .ok_or_else(|| t("The system returned no capture stream"))?;
            readers.push(Frames::open(&session, stream, pool).await?);
        }
        if readers.len() == 2 {
            let clean_cancel = gio::Cancellable::new();
            let linked = clean_cancel.clone();
            let link_id = session
                .scope
                .token
                .connect_cancelled(move |_| linked.cancel());
            let clean_fut = readers[1].frame(pool, &clean_cancel);
            let primary_fut = readers[0].frame(pool, &session.scope.token);
            let (primary, clean) =
                join_primary_with_grace(primary_fut, clean_fut, &clean_cancel, CLEAN_STREAM_GRACE)
                    .await;
            if let Some(id) = link_id {
                session.scope.token.disconnect_cancelled(id);
            }
            let primary = primary?;
            let clean = clean
                .ok()
                .filter(|c| c.dimensions() == primary.dimensions());
            Ok((primary, clean))
        } else {
            let primary = readers[0].frame(pool, &session.scope.token).await?;
            Ok((primary, None))
        }
    }
    .await;
    // Release the compositor ScreenCast session and PipeWire readers immediately
    // before running worker composition so system indicators vanish without delay.
    teardown_streams(readers, &session, pool).await;
    if cancel.is_cancelled() {
        return Err(t("Operation cancelled"));
    }
    let (primary, clean) = frames?;
    let task = pool
        .submit(move |token| {
            token.check()?;
            let mut out = compose(vec![(limit, primary)])?;
            out.without_cursor = clean;
            Ok(out)
        })
        .map_err(|e| e.to_string())?;
    let mut captured = gio::CancellableFuture::new(task.result(), cancel.clone())
        .await
        .map_err(|_| t("Operation cancelled"))?
        .map_err(|e| e.to_string())?;
    // One GNOME RecordArea stream covers the virtual desktop; retain its
    // individual monitors for selection/Tab cycling and mixed-DPI hints.
    captured.outputs = outputs.to_vec();
    Ok(captured)
}

async fn capture_portal(
    connection: &gio::DBusConnection,
    pool: &Rc<TaskPool>,
    outputs: &[Output],
    cancel: &gio::Cancellable,
) -> Result<Captured, String> {
    // Other compositors retain their own source picker and authorization.
    // This requests screen capture only, never RemoteDesktop input access.
    let session = Session::portal(connection, cancel, false, 1, true, true).await?;
    let mut readers = Vec::new();
    let tiles: Result<Vec<(Bounds, Arc<RgbaImage>)>, String> = async {
        let open_futs: Vec<BoxFuture<'_, Result<Arc<Frames>, String>>> = session
            .streams
            .iter()
            .map(|stream| -> BoxFuture<'_, Result<Arc<Frames>, String>> {
                Box::pin(Frames::open(&session, stream, pool))
            })
            .collect();
        let opened = join_all(open_futs).await;
        let mut first_error = None;
        for item in opened {
            match item {
                Ok(reader) => readers.push(reader),
                Err(err) if first_error.is_none() => first_error = Some(err),
                Err(_) => {}
            }
        }
        if let Some(err) = first_error {
            return Err(err);
        }
        let read_futs: Vec<BoxFuture<'_, Result<Arc<RgbaImage>, String>>> = readers
            .iter()
            .map(|reader| -> BoxFuture<'_, Result<Arc<RgbaImage>, String>> {
                Box::pin(reader.frame(pool, &session.scope.token))
            })
            .collect();
        let frames = join_all(read_futs).await;
        let mut tiles = Vec::with_capacity(frames.len());
        for (stream, frame) in session.streams.iter().zip(frames) {
            let image = frame?;
            // Position/size are compositor logical coordinates, not GTK or
            // XWayland root coordinates. Never guess an unidentified monitor.
            let rect = stream
                .rect
                .or_else(|| (outputs.len() == 1).then_some(outputs[0].rect))
                .ok_or_else(|| t("The captured image does not match the monitor layout"))?;
            tiles.push((rect, image));
        }
        Ok(tiles)
    }
    .await;
    teardown_streams(readers, &session, pool).await;
    if cancel.is_cancelled() {
        return Err(t("Operation cancelled"));
    }
    let tiles = tiles?;
    let task = pool
        .submit(move |token| {
            token.check()?;
            compose(tiles)
        })
        .map_err(|e| e.to_string())?;
    gio::CancellableFuture::new(task.result(), cancel.clone())
        .await
        .map_err(|_| t("Operation cancelled"))?
        .map_err(|e| e.to_string())
}

async fn join_pair<A, B>(a: impl Future<Output = A>, b: impl Future<Output = B>) -> (A, B) {
    let mut a = std::pin::pin!(a);
    let mut b = std::pin::pin!(b);
    let (mut oa, mut ob) = (None, None);
    std::future::poll_fn(|cx| {
        if oa.is_none()
            && let std::task::Poll::Ready(v) = a.as_mut().poll(cx)
        {
            oa = Some(v);
        }
        if ob.is_none()
            && let std::task::Poll::Ready(v) = b.as_mut().poll(cx)
        {
            ob = Some(v);
        }
        if oa.is_some() && ob.is_some() {
            std::task::Poll::Ready((oa.take().unwrap(), ob.take().unwrap()))
        } else {
            std::task::Poll::Pending
        }
    })
    .await
}

async fn join_primary_with_grace<A, B>(
    primary: impl Future<Output = A>,
    optional: impl Future<Output = B>,
    optional_cancel: &gio::Cancellable,
    grace: Duration,
) -> (A, B) {
    let mut primary = std::pin::pin!(primary);
    let mut optional = std::pin::pin!(optional);
    let mut primary_out = None;
    let mut optional_out = None;
    let mut grace_timer: Option<Pin<Box<dyn Future<Output = ()>>>> = None;
    std::future::poll_fn(|cx| {
        if primary_out.is_none()
            && let std::task::Poll::Ready(v) = primary.as_mut().poll(cx)
        {
            primary_out = Some(v);
            if optional_out.is_none() {
                grace_timer = Some(Box::pin(glib::timeout_future(grace)));
            }
        }
        if optional_out.is_none()
            && let std::task::Poll::Ready(v) = optional.as_mut().poll(cx)
        {
            optional_out = Some(v);
        }
        if primary_out.is_some()
            && optional_out.is_none()
            && let Some(timer) = grace_timer.as_mut()
            && timer.as_mut().poll(cx).is_ready()
        {
            grace_timer = None;
            optional_cancel.cancel();
            if let std::task::Poll::Ready(v) = optional.as_mut().poll(cx) {
                optional_out = Some(v);
            }
        }
        if primary_out.is_some() && optional_out.is_some() {
            std::task::Poll::Ready((primary_out.take().unwrap(), optional_out.take().unwrap()))
        } else {
            std::task::Poll::Pending
        }
    })
    .await
}

async fn join_all<'a, T>(mut futs: Vec<BoxFuture<'a, T>>) -> Vec<T> {
    let mut results: Vec<Option<T>> = (0..futs.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut all_ready = true;
        for (slot, fut) in results.iter_mut().zip(futs.iter_mut()) {
            if slot.is_none() {
                if let std::task::Poll::Ready(v) = fut.as_mut().poll(cx) {
                    *slot = Some(v);
                } else {
                    all_ready = false;
                }
            }
        }
        if all_ready {
            std::task::Poll::Ready(results.iter_mut().map(|s| s.take().unwrap()).collect())
        } else {
            std::task::Poll::Pending
        }
    })
    .await
}

pub(super) fn compose(tiles: Vec<(Bounds, Arc<RgbaImage>)>) -> Result<Captured, TaskError> {
    let invalid = || TaskError::Failed(t("The captured image does not match the monitor layout"));
    let mut outputs = Vec::new();
    for (rect, image) in &tiles {
        let scale = image.width() as f64 / rect.width;
        if !scale.is_finite()
            || scale <= 0.
            || (image.height() as f64 - rect.height * scale).abs() > 2.
        {
            return Err(invalid());
        }
        outputs.push(Output { rect: *rect, scale });
    }
    let layout = Selection::new(outputs.clone(), vec![], None).ok_or_else(invalid)?;
    if tiles.len() == 1 {
        return Ok(Captured {
            image: tiles.into_iter().next().unwrap().1,
            without_cursor: None,
            outputs,
        });
    }
    let scale = outputs.iter().map(|o| o.scale).fold(0., f64::max);
    let width = (layout.limit.width * scale).round();
    let height = (layout.limit.height * scale).round();
    if width < 1. || height < 1. || width * height > image_ops::MAX_PIXELS as f64 {
        return Err(invalid());
    }
    let mut image = RgbaImage::new(width as u32, height as u32);
    for (rect, pixels) in tiles {
        let w = (rect.width * scale).round() as u32;
        let h = (rect.height * scale).round() as u32;
        let resized;
        let pixels = if pixels.dimensions() == (w, h) {
            &*pixels
        } else {
            resized = imageops::resize(&*pixels, w, h, imageops::FilterType::Nearest);
            &resized
        };
        imageops::replace(
            &mut image,
            pixels,
            ((rect.x - layout.limit.x) * scale).round() as i64,
            ((rect.y - layout.limit.y) * scale).round() as i64,
        );
    }
    Ok(Captured {
        image: Arc::new(image),
        without_cursor: None,
        outputs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn assembles_negative_origins_and_mixed_scales_without_repositioning_cursor_pixels() {
        let mut left = RgbaImage::from_pixel(100, 80, clivuu_core::image::Rgba([10, 20, 30, 255]));
        left.put_pixel(25, 30, clivuu_core::image::Rgba([255, 0, 0, 255]));
        let right = RgbaImage::from_pixel(200, 160, clivuu_core::image::Rgba([0, 50, 100, 255]));
        let result = compose(vec![
            (
                Bounds {
                    x: -100.,
                    y: 0.,
                    width: 100.,
                    height: 80.,
                },
                Arc::new(left),
            ),
            (
                Bounds {
                    x: 0.,
                    y: 0.,
                    width: 100.,
                    height: 80.,
                },
                Arc::new(right),
            ),
        ])
        .unwrap();
        assert_eq!(result.image.dimensions(), (400, 160));
        assert_eq!(result.image.get_pixel(50, 60).0, [255, 0, 0, 255]);
        assert_eq!(result.image.get_pixel(250, 60).0, [0, 50, 100, 255]);
        assert_eq!(result.outputs[0].rect.x, -100.);
    }
}
