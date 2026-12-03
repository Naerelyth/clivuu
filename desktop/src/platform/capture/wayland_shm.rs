//! Direct Wayland SHM output capture via `ext-image-copy-capture-v1` and
//! `wlr-screencopy-unstable-v1` for cursor-inclusive screenshots on compositors
//! such as niri, Hyprland, and Sway.
//!
//! Capturing directly over Wayland SHM avoids opening a `ScreenCast` session,
//! prevents interactive monitor-picker dialogs and lingering screen-sharing
//! indicators, and captures both cursor-painted and clean cursor-free frames so
//! interactive selection can toggle the real cursor in place.

use super::still::{Captured, compose};
use crate::infrastructure::tasks::{Cancellation, TaskError, TaskPool};
use clivuu_core::{annotation::Bounds, capture::Output, i18n::t, image::RgbaImage, image_ops};
use gtk::gio;
use std::{
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::{
    ext::{
        image_capture_source::v1::client::{
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
            ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
            ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
        },
    },
    xdg::xdg_output::zv1::client::{
        zxdg_output_manager_v1::ZxdgOutputManagerV1,
        zxdg_output_v1::{self, ZxdgOutputV1},
    },
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SHM_BYTES: u64 = 256 * 1024 * 1024;
type TileList = Vec<(Bounds, Arc<RgbaImage>)>;

pub async fn try_capture(
    pool: &Rc<TaskPool>,
    outputs: &[Output],
    include_clean: bool,
    cancel: &gio::Cancellable,
) -> Result<Option<Captured>, String> {
    let outputs = outputs.to_vec();
    let task = pool
        .submit(move |token| capture_blocking(&outputs, include_clean, &token))
        .map_err(|e| e.to_string())?;
    gio::CancellableFuture::new(task.result(), cancel.clone())
        .await
        .map_err(|_| t("Operation cancelled"))?
        .map_err(|e| e.to_string())
}

fn capture_blocking(
    outputs: &[Output],
    include_clean: bool,
    token: &Cancellation,
) -> Result<Option<Captured>, TaskError> {
    token.check()?;
    let Ok(conn) = Connection::connect_to_env() else {
        return Ok(None);
    };
    let Ok((globals, mut queue)) = registry_queue_init::<State>(&conn) else {
        return Ok(None);
    };
    let (has_shm, has_ext, has_wlr, has_xdg_output) = globals.contents().with_list(|list| {
        let has = |iface: &str| list.iter().any(|g| g.interface == iface);
        (
            has("wl_shm"),
            has("ext_output_image_capture_source_manager_v1")
                && has("ext_image_copy_capture_manager_v1"),
            has("zwlr_screencopy_manager_v1"),
            has("zxdg_output_manager_v1"),
        )
    });
    if !has_shm || (!has_ext && !has_wlr) {
        return Ok(None);
    }

    let qh = queue.handle();
    let Ok(shm) = globals.bind::<wl_shm::WlShm, _, _>(&qh, 1..=1, ()) else {
        return Ok(None);
    };
    let xdg_mgr = if has_xdg_output {
        globals
            .bind::<ZxdgOutputManagerV1, _, _>(&qh, 1..=3, ())
            .ok()
    } else {
        None
    };

    let output_globals: Vec<(u32, u32)> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == "wl_output")
            .map(|g| (g.name, g.version.min(4)))
            .collect()
    });
    if output_globals.is_empty() {
        return Ok(None);
    }

    let mut state = State::default();
    let mut xdg_outputs = Vec::new();
    for (idx, (name, version)) in output_globals.into_iter().enumerate() {
        let wl_out: wl_output::WlOutput = globals.registry().bind(name, version.max(1), &qh, idx);
        if let Some(mgr) = &xdg_mgr {
            xdg_outputs.push(mgr.get_xdg_output(&wl_out, &qh, idx));
        }
        state.outputs.push(DiscoveredOutput {
            wl_output: wl_out,
            transform: wl_output::Transform::Normal,
            scale: 1,
            geo_pos: None,
            mode_size: None,
            xdg_pos: None,
            xdg_size: None,
        });
    }

    let mut guard = RegistryCleanup {
        xdg_outputs,
        xdg_mgr,
        outputs: Vec::new(),
        shm: Some(shm),
    };

    let deadline = Instant::now() + FRAME_TIMEOUT;
    if dispatch_roundtrip(&conn, &mut queue, &mut state, deadline, token)?.is_none() {
        guard.outputs = std::mem::take(&mut state.outputs);
        return Ok(None);
    }
    if guard.xdg_mgr.is_some()
        && dispatch_roundtrip(&conn, &mut queue, &mut state, deadline, token)?.is_none()
    {
        guard.outputs = std::mem::take(&mut state.outputs);
        return Ok(None);
    }

    let Some(matched_indices) = match_outputs(outputs, &state.outputs) else {
        guard.outputs = std::mem::take(&mut state.outputs);
        return Ok(None);
    };

    let shm_ref = guard.shm.as_ref().unwrap().clone();
    let mut primary_tiles = None;
    let mut clean_tiles = None;

    if has_ext {
        primary_tiles = capture_ext_pass(
            &globals,
            &mut queue,
            &mut state,
            &shm_ref,
            outputs,
            &matched_indices,
            true,
            deadline,
            token,
        )?;
        if primary_tiles.is_some() && include_clean {
            clean_tiles = capture_ext_pass(
                &globals,
                &mut queue,
                &mut state,
                &shm_ref,
                outputs,
                &matched_indices,
                false,
                deadline,
                token,
            )?;
        }
    }

    if primary_tiles.is_none() && has_wlr {
        primary_tiles = capture_wlr_pass(
            &globals,
            &mut queue,
            &mut state,
            &shm_ref,
            outputs,
            &matched_indices,
            true,
            deadline,
            token,
        )?;
        if primary_tiles.is_some() && include_clean {
            clean_tiles = capture_wlr_pass(
                &globals,
                &mut queue,
                &mut state,
                &shm_ref,
                outputs,
                &matched_indices,
                false,
                deadline,
                token,
            )?;
        }
    }

    guard.outputs = std::mem::take(&mut state.outputs);
    drop(guard);
    let _ = queue.flush();

    let Some(primary_tiles) = primary_tiles else {
        return Ok(None);
    };
    token.check()?;
    let mut captured = compose(primary_tiles)?;
    if let Some(clean_tiles) = clean_tiles
        && let Ok(clean) = compose(clean_tiles)
        && clean.image.dimensions() == captured.image.dimensions()
    {
        captured.without_cursor = Some(clean.image);
    }
    captured.outputs = outputs.to_vec();
    Ok(Some(captured))
}

struct RegistryCleanup {
    xdg_outputs: Vec<ZxdgOutputV1>,
    xdg_mgr: Option<ZxdgOutputManagerV1>,
    outputs: Vec<DiscoveredOutput>,
    shm: Option<wl_shm::WlShm>,
}

impl Drop for RegistryCleanup {
    fn drop(&mut self) {
        for xdg in self.xdg_outputs.drain(..) {
            xdg.destroy();
        }
        if let Some(mgr) = self.xdg_mgr.take() {
            mgr.destroy();
        }
        for out in self.outputs.drain(..) {
            if out.wl_output.version() >= 3 {
                out.wl_output.release();
            }
        }
        if let Some(shm) = self.shm.take()
            && shm.version() >= 2
        {
            shm.release();
        }
    }
}

struct DiscoveredOutput {
    wl_output: wl_output::WlOutput,
    transform: wl_output::Transform,
    scale: i32,
    geo_pos: Option<(i32, i32)>,
    mode_size: Option<(i32, i32)>,
    xdg_pos: Option<(i32, i32)>,
    xdg_size: Option<(i32, i32)>,
}

impl DiscoveredOutput {
    fn logical_rect(&self) -> Option<Bounds> {
        if let (Some((x, y)), Some((w, h))) = (self.xdg_pos, self.xdg_size)
            && w > 0
            && h > 0
        {
            return Some(Bounds {
                x: f64::from(x),
                y: f64::from(y),
                width: f64::from(w),
                height: f64::from(h),
            });
        }
        let (x, y) = self.geo_pos?;
        let (mw, mh) = self.mode_size?;
        if mw <= 0 || mh <= 0 {
            return None;
        }
        let (tw, th) = match self.transform {
            wl_output::Transform::_90
            | wl_output::Transform::_270
            | wl_output::Transform::Flipped90
            | wl_output::Transform::Flipped270 => (mh, mw),
            _ => (mw, mh),
        };
        let scale = f64::from(self.scale.max(1));
        Some(Bounds {
            x: f64::from(x),
            y: f64::from(y),
            width: f64::from(tw) / scale,
            height: f64::from(th) / scale,
        })
    }
}

#[derive(Default)]
struct Slot {
    size: Option<(u32, u32)>,
    stride: u32,
    formats: Vec<wl_shm::Format>,
    constraints_done: bool,
    transform: Option<wl_output::Transform>,
    y_invert: bool,
    outcome: Option<Result<(), ()>>,
}

#[derive(Default)]
struct State {
    outputs: Vec<DiscoveredOutput>,
    slots: Vec<Slot>,
}

fn match_outputs(requested: &[Output], discovered: &[DiscoveredOutput]) -> Option<Vec<usize>> {
    if requested.len() == 1 && discovered.len() == 1 {
        return Some(vec![0]);
    }
    let mut used = vec![false; discovered.len()];
    let mut matched = Vec::with_capacity(requested.len());
    for req in requested {
        let mut best: Option<(usize, f64)> = None;
        for (idx, cand) in discovered.iter().enumerate() {
            if used[idx] {
                continue;
            }
            let Some(rect) = cand.logical_rect() else {
                continue;
            };
            let dx = (rect.x - req.rect.x).abs();
            let dy = (rect.y - req.rect.y).abs();
            let dw = (rect.width - req.rect.width).abs();
            let dh = (rect.height - req.rect.height).abs();
            if dx <= 2.0 && dy <= 2.0 && dw <= 2.0 && dh <= 2.0 {
                let score = dx + dy + dw + dh;
                if best.is_none_or(|(_, b)| score < b) {
                    best = Some((idx, score));
                }
            }
        }
        let (winner, _) = best?;
        used[winner] = true;
        matched.push(winner);
    }
    Some(matched)
}

struct ExtGuard {
    frames: Vec<ExtImageCopyCaptureFrameV1>,
    sessions: Vec<(ExtImageCaptureSourceV1, ExtImageCopyCaptureSessionV1)>,
    copy_mgr: ExtImageCopyCaptureManagerV1,
    source_mgr: ExtOutputImageCaptureSourceManagerV1,
}

impl Drop for ExtGuard {
    fn drop(&mut self) {
        for frame in self.frames.drain(..) {
            frame.destroy();
        }
        for (source, session) in self.sessions.drain(..) {
            session.destroy();
            source.destroy();
        }
        self.copy_mgr.destroy();
        self.source_mgr.destroy();
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bundles Wayland registry/queue state, output mapping, cursor flag, and cancellation"
)]
fn capture_ext_pass(
    globals: &GlobalList,
    queue: &mut EventQueue<State>,
    state: &mut State,
    shm: &wl_shm::WlShm,
    outputs: &[Output],
    matched_indices: &[usize],
    include_cursor: bool,
    deadline: Instant,
    token: &Cancellation,
) -> Result<Option<TileList>, TaskError> {
    let qh = queue.handle();
    let Ok(source_mgr) = globals.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(&qh, 1..=1, ())
    else {
        return Ok(None);
    };
    let Ok(copy_mgr) = globals.bind::<ExtImageCopyCaptureManagerV1, _, _>(&qh, 1..=1, ()) else {
        source_mgr.destroy();
        return Ok(None);
    };
    let mut guard = ExtGuard {
        frames: Vec::with_capacity(matched_indices.len()),
        sessions: Vec::with_capacity(matched_indices.len()),
        copy_mgr,
        source_mgr,
    };
    state.slots = (0..matched_indices.len())
        .map(|_| Slot::default())
        .collect();
    let opts = if include_cursor {
        Options::PaintCursors
    } else {
        Options::empty()
    };
    for (slot_idx, &out_idx) in matched_indices.iter().enumerate() {
        let wl_out = &state.outputs[out_idx].wl_output;
        let source = guard.source_mgr.create_source(wl_out, &qh, ());
        let session = guard.copy_mgr.create_session(&source, opts, &qh, slot_idx);
        guard.sessions.push((source, session));
    }

    if dispatch_until(queue, state, deadline, token, |s| {
        s.slots
            .iter()
            .all(|slot| slot.constraints_done || slot.outcome.is_some())
    })?
    .is_none()
        || state.slots.iter().any(|slot| slot.outcome == Some(Err(())))
    {
        return Ok(None);
    }

    let mut buffers = Vec::with_capacity(matched_indices.len());
    for (slot_idx, slot) in state.slots.iter().enumerate() {
        let Some((w, h)) = slot.size else {
            return Ok(None);
        };
        let Some((format, bgr)) = pick_format(&slot.formats) else {
            return Ok(None);
        };
        let stride = if slot.stride >= w.saturating_mul(4) {
            slot.stride
        } else {
            w.saturating_mul(4)
        };
        let Some(buf) = ShmFrame::allocate(shm, &qh, w, h, stride, format, bgr) else {
            return Ok(None);
        };
        let frame = guard.sessions[slot_idx].1.create_frame(&qh, slot_idx);
        frame.attach_buffer(&buf.buffer);
        frame.damage_buffer(0, 0, w as i32, h as i32);
        frame.capture();
        guard.frames.push(frame);
        buffers.push(buf);
    }

    if dispatch_until(queue, state, deadline, token, |s| {
        s.slots.iter().all(|slot| slot.outcome.is_some())
    })?
    .is_none()
        || state.slots.iter().any(|slot| slot.outcome != Some(Ok(())))
    {
        return Ok(None);
    }

    decode_tiles(state, outputs, matched_indices, buffers, token)
}

struct WlrGuard {
    frames: Vec<ZwlrScreencopyFrameV1>,
    manager: ZwlrScreencopyManagerV1,
}

impl Drop for WlrGuard {
    fn drop(&mut self) {
        for frame in self.frames.drain(..) {
            frame.destroy();
        }
        self.manager.destroy();
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Bundles Wayland registry/queue state, output mapping, cursor flag, and cancellation"
)]
fn capture_wlr_pass(
    globals: &GlobalList,
    queue: &mut EventQueue<State>,
    state: &mut State,
    shm: &wl_shm::WlShm,
    outputs: &[Output],
    matched_indices: &[usize],
    include_cursor: bool,
    deadline: Instant,
    token: &Cancellation,
) -> Result<Option<TileList>, TaskError> {
    let qh = queue.handle();
    let Ok(manager) = globals.bind::<ZwlrScreencopyManagerV1, _, _>(&qh, 1..=3, ()) else {
        return Ok(None);
    };
    let mut guard = WlrGuard {
        frames: Vec::with_capacity(matched_indices.len()),
        manager,
    };
    state.slots = (0..matched_indices.len())
        .map(|_| Slot::default())
        .collect();
    for (slot_idx, &out_idx) in matched_indices.iter().enumerate() {
        let wl_out = &state.outputs[out_idx].wl_output;
        let frame = guard
            .manager
            .capture_output(i32::from(include_cursor), wl_out, &qh, slot_idx);
        guard.frames.push(frame);
    }

    if dispatch_until(queue, state, deadline, token, |s| {
        s.slots
            .iter()
            .all(|slot| slot.constraints_done || slot.outcome.is_some())
    })?
    .is_none()
        || state.slots.iter().any(|slot| slot.outcome == Some(Err(())))
    {
        return Ok(None);
    }

    let mut buffers = Vec::with_capacity(matched_indices.len());
    for (slot_idx, slot) in state.slots.iter().enumerate() {
        let Some((w, h)) = slot.size else {
            return Ok(None);
        };
        let Some((format, bgr)) = pick_format(&slot.formats) else {
            return Ok(None);
        };
        if slot.stride < w.saturating_mul(4) {
            return Ok(None);
        }
        let Some(buf) = ShmFrame::allocate(shm, &qh, w, h, slot.stride, format, bgr) else {
            return Ok(None);
        };
        guard.frames[slot_idx].copy(&buf.buffer);
        buffers.push(buf);
    }

    if dispatch_until(queue, state, deadline, token, |s| {
        s.slots.iter().all(|slot| slot.outcome.is_some())
    })?
    .is_none()
        || state.slots.iter().any(|slot| slot.outcome != Some(Ok(())))
    {
        return Ok(None);
    }

    decode_tiles(state, outputs, matched_indices, buffers, token)
}

fn decode_tiles(
    state: &State,
    outputs: &[Output],
    matched_indices: &[usize],
    buffers: Vec<ShmFrame>,
    token: &Cancellation,
) -> Result<Option<TileList>, TaskError> {
    let mut tiles = Vec::with_capacity(buffers.len());
    for (slot_idx, (buf, &out_idx)) in buffers.into_iter().zip(matched_indices).enumerate() {
        token.check()?;
        let slot = &state.slots[slot_idx];
        let Some(mut pixels) = buf.read_pixels(slot.y_invert) else {
            return Ok(None);
        };
        to_opaque_rgba(&mut pixels, buf.bgr);
        let transform = slot.transform.unwrap_or(state.outputs[out_idx].transform);
        let (pixels, w, h) = untransform(pixels, buf.width, buf.height, transform);
        let Some(image) = RgbaImage::from_raw(w, h, pixels) else {
            return Ok(None);
        };
        tiles.push((outputs[slot_idx].rect, Arc::new(image)));
    }
    Ok(Some(tiles))
}

struct ShmFrame {
    fd: OwnedFd,
    buffer: wl_buffer::WlBuffer,
    width: u32,
    height: u32,
    stride: u32,
    byte_len: usize,
    bgr: bool,
}

impl ShmFrame {
    fn allocate(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<State>,
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
        bgr: bool,
    ) -> Option<Self> {
        if width == 0
            || height == 0
            || stride < width.checked_mul(4)?
            || u64::from(width) * u64::from(height) > image_ops::MAX_PIXELS
        {
            return None;
        }
        let total = u64::from(stride).checked_mul(u64::from(height))?;
        if total == 0 || total > MAX_SHM_BYTES || total > i32::MAX as u64 {
            return None;
        }
        let byte_len = usize::try_from(total).ok()?;
        let raw_fd = unsafe { libc::memfd_create(c"clivuu-wl-shm".as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return None;
        }
        // SAFETY: `raw_fd` is a fresh uniquely owned descriptor returned by `memfd_create`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), byte_len as libc::off_t) } != 0 {
            return None;
        }
        let pool = shm.create_pool(fd.as_fd(), byte_len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );
        pool.destroy();
        Some(Self {
            fd,
            buffer,
            width,
            height,
            stride,
            byte_len,
            bgr,
        })
    }

    fn read_pixels(&self, y_invert: bool) -> Option<Vec<u8>> {
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                self.byte_len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                self.fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        struct MmapGuard(*mut libc::c_void, usize);
        impl Drop for MmapGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = libc::munmap(self.0, self.1);
                }
            }
        }
        let _guard = MmapGuard(ptr, self.byte_len);
        // SAFETY: `mmap` succeeded for `self.byte_len` read-only bytes after the
        // compositor signaled frame completion on this single-use SHM buffer.
        let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, self.byte_len) };
        Some(read_rows(
            slice,
            self.width,
            self.height,
            self.stride,
            y_invert,
        ))
    }
}

impl Drop for ShmFrame {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

fn pick_format(formats: &[wl_shm::Format]) -> Option<(wl_shm::Format, bool)> {
    [
        (wl_shm::Format::Xrgb8888, true),
        (wl_shm::Format::Argb8888, true),
        (wl_shm::Format::Xbgr8888, false),
        (wl_shm::Format::Abgr8888, false),
    ]
    .into_iter()
    .find(|(f, _)| formats.contains(f))
}

fn read_rows(canvas: &[u8], w: u32, h: u32, stride: u32, y_invert: bool) -> Vec<u8> {
    let row_bytes = w as usize * 4;
    let height = h as usize;
    let stride_bytes = stride as usize;
    let mut out = Vec::with_capacity(row_bytes * height);
    for y in 0..height {
        let src_y = if y_invert { height - 1 - y } else { y };
        let start = src_y * stride_bytes;
        out.extend_from_slice(&canvas[start..start + row_bytes]);
    }
    out
}

fn to_opaque_rgba(pixels: &mut [u8], bgr: bool) {
    for px in pixels.as_chunks_mut::<4>().0 {
        if bgr {
            px.swap(0, 2);
        }
        px[3] = 255;
    }
}

fn untransform(
    pixels: Vec<u8>,
    w: u32,
    h: u32,
    transform: wl_output::Transform,
) -> (Vec<u8>, u32, u32) {
    use wl_output::Transform as T;
    let (flip, quarters) = match transform {
        T::_90 => (false, 3),
        T::_180 => (false, 2),
        T::_270 => (false, 1),
        T::Flipped => (true, 0),
        T::Flipped90 => (true, 1),
        T::Flipped180 => (true, 2),
        T::Flipped270 => (true, 3),
        _ => return (pixels, w, h),
    };
    let (w, h) = (w as usize, h as usize);
    let (dw, dh) = if quarters % 2 == 1 { (h, w) } else { (w, h) };
    let mut out = vec![0u8; pixels.len()];
    for y in 0..h {
        for x in 0..w {
            let fx = if flip { w - 1 - x } else { x };
            let (dx, dy) = match quarters {
                1 => (y, w - 1 - fx),
                2 => (w - 1 - fx, h - 1 - y),
                3 => (h - 1 - y, fx),
                _ => (fx, y),
            };
            let src = (y * w + x) * 4;
            let dst = (dy * dw + dx) * 4;
            out[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
        }
    }
    (out, dw as u32, dh as u32)
}

fn dispatch_roundtrip(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    token: &Cancellation,
) -> Result<Option<()>, TaskError> {
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let qh = queue.handle();
    let _sync = conn.display().sync(&qh, done.clone());
    dispatch_until(queue, state, deadline, token, |_| {
        done.load(std::sync::atomic::Ordering::Acquire)
    })
}

fn dispatch_until(
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    token: &Cancellation,
    done: impl Fn(&State) -> bool,
) -> Result<Option<()>, TaskError> {
    if queue.flush().is_err() {
        return Ok(None);
    }
    loop {
        token.check()?;
        if queue.dispatch_pending(state).is_err() {
            return Ok(None);
        }
        if done(state) {
            return Ok(Some(()));
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let slice_ms = remaining.min(Duration::from_millis(50)).as_millis() as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, slice_ms.max(1)) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Ok(None);
        }
        if rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return Ok(None),
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wayland_client::protocol::wl_callback::WlCallback, Arc<std::sync::atomic::AtomicBool>>
    for State
{
    fn event(
        _: &mut Self,
        _: &wayland_client::protocol::wl_callback::WlCallback,
        event: wayland_client::protocol::wl_callback::Event,
        done: &Arc<std::sync::atomic::AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(
            event,
            wayland_client::protocol::wl_callback::Event::Done { .. }
        ) {
            done.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(State: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(State: ignore ZxdgOutputManagerV1);
wayland_client::delegate_noop!(State: ignore ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(State: ignore ExtImageCaptureSourceV1);
wayland_client::delegate_noop!(State: ignore ExtImageCopyCaptureManagerV1);
wayland_client::delegate_noop!(State: ignore ZwlrScreencopyManagerV1);

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        &idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.get_mut(idx) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                x,
                y,
                transform: WEnum::Value(transform),
                ..
            } => {
                out.geo_pos = Some((x, y));
                out.transform = transform;
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                out.mode_size = Some((width, height));
            }
            wl_output::Event::Scale { factor } => {
                out.scale = factor;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.get_mut(idx) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => out.xdg_pos = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                out.xdg_size = Some((width, height));
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        &idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(slot) = state.slots.get_mut(idx) else {
            return;
        };
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                slot.size = Some((width, height));
                slot.stride = width.saturating_mul(4);
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat {
                format: WEnum::Value(format),
            } => slot.formats.push(format),
            ext_image_copy_capture_session_v1::Event::Done => slot.constraints_done = true,
            ext_image_copy_capture_session_v1::Event::Stopped => {
                slot.outcome.get_or_insert(Err(()));
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        &idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(slot) = state.slots.get_mut(idx) else {
            return;
        };
        match event {
            ext_image_copy_capture_frame_v1::Event::Transform {
                transform: WEnum::Value(transform),
            } => slot.transform = Some(transform),
            ext_image_copy_capture_frame_v1::Event::Ready => slot.outcome = Some(Ok(())),
            ext_image_copy_capture_frame_v1::Event::Failed { .. } => slot.outcome = Some(Err(())),
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, usize> for State {
    fn event(
        state: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        &idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(slot) = state.slots.get_mut(idx) else {
            return;
        };
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                slot.size = Some((width, height));
                slot.stride = stride;
                if let WEnum::Value(fmt) = format {
                    slot.formats.push(fmt);
                }
                if frame.version() < 3 {
                    slot.constraints_done = true;
                }
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => slot.constraints_done = true,
            zwlr_screencopy_frame_v1::Event::Flags {
                flags: WEnum::Value(flags),
            } => {
                slot.y_invert = flags.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => slot.outcome = Some(Ok(())),
            zwlr_screencopy_frame_v1::Event::Failed => slot.outcome = Some(Err(())),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_format_priority_and_bgr_swizzle_produce_opaque_rgba() {
        use wl_shm::Format;
        assert_eq!(
            pick_format(&[Format::Abgr8888, Format::Argb8888, Format::Xrgb8888]),
            Some((Format::Xrgb8888, true))
        );
        assert_eq!(
            pick_format(&[Format::Xbgr8888]),
            Some((Format::Xbgr8888, false))
        );
        assert_eq!(pick_format(&[Format::Rgb565]), None);

        let mut bgra = vec![30, 20, 10, 0];
        to_opaque_rgba(&mut bgra, true);
        assert_eq!(bgra, vec![10, 20, 30, 255]);

        let mut rgba = vec![10, 20, 30, 0];
        to_opaque_rgba(&mut rgba, false);
        assert_eq!(rgba, vec![10, 20, 30, 255]);
    }

    #[test]
    fn padded_and_y_inverted_rows_unpack_without_leaking_stride_padding() {
        let canvas: Vec<u8> = (1..=3u8)
            .flat_map(|y| [y, y, y, 255, y, y, y, 255, 0xEE, 0xEE, 0xEE, 0xEE])
            .collect();
        let rows =
            |buf: &[u8]| -> Vec<u8> { buf.as_chunks::<8>().0.iter().map(|r| r[0]).collect() };

        let normal = read_rows(&canvas, 2, 3, 12, false);
        assert_eq!(normal.len(), 2 * 3 * 4);
        assert!(!normal.contains(&0xEE));
        assert_eq!(rows(&normal), vec![1, 2, 3]);

        let inverted = read_rows(&canvas, 2, 3, 12, true);
        assert_eq!(rows(&inverted), vec![3, 2, 1]);
    }

    #[test]
    fn all_wayland_output_transforms_restore_upright_non_square_images() {
        use wl_output::Transform as T;
        let source: Vec<u8> = [1u8, 2, 3, 4, 5, 6]
            .into_iter()
            .flat_map(|v| [v, v, v, 255])
            .collect();
        let ids = |buf: &[u8]| -> Vec<u8> { buf.as_chunks::<4>().0.iter().map(|p| p[0]).collect() };

        let cases = [
            (T::Normal, [1, 2, 3, 4, 5, 6], (2, 3)),
            (T::_90, [5, 3, 1, 6, 4, 2], (3, 2)),
            (T::_180, [6, 5, 4, 3, 2, 1], (2, 3)),
            (T::_270, [2, 4, 6, 1, 3, 5], (3, 2)),
            (T::Flipped, [2, 1, 4, 3, 6, 5], (2, 3)),
            (T::Flipped90, [1, 3, 5, 2, 4, 6], (3, 2)),
            (T::Flipped180, [5, 6, 3, 4, 1, 2], (2, 3)),
            (T::Flipped270, [6, 4, 2, 5, 3, 1], (3, 2)),
        ];

        for (transform, expected, dims) in cases {
            let (out, w, h) = untransform(source.clone(), 2, 3, transform);
            assert_eq!((w, h), dims, "{transform:?}");
            assert_eq!(ids(&out), expected, "{transform:?}");
        }
    }
}
