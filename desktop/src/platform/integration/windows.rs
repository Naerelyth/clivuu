//! Compositor-supplied regions only. Never infer niri pixel origins from column
//! indexes, or tie the choice of capture API to the type of the pin surface.
mod hyprland;
mod niri;

use crate::infrastructure::process;
use clivuu_core::{annotation::Bounds, capture::Output};
use gtk::{gdk, gio};
use serde_json::Value;
use std::{future::Future, pin::pin, task::Poll};

#[derive(Clone, Copy)]
pub struct Window {
    pub rect: Bounds,
    pub focused: bool,
}

fn rect(value: &Value) -> Option<Bounds> {
    let r = Bounds {
        x: value["x"].as_f64()?,
        y: value["y"].as_f64()?,
        width: value["width"].as_f64()?,
        height: value["height"].as_f64()?,
    };
    [r.x, r.y, r.width, r.height]
        .iter()
        .all(|v| v.is_finite())
        .then_some(r)
        .filter(|r| r.width > 0. && r.height > 0.)
}

async fn json(argv: &[&str], cancel: &gio::Cancellable) -> Result<Value, String> {
    serde_json::from_str(&process::output(argv, cancel).await?).map_err(|e| e.to_string())
}

async fn join2<A, B>(a: impl Future<Output = A>, b: impl Future<Output = B>) -> (A, B) {
    let mut a = pin!(a);
    let mut b = pin!(b);
    let mut out_a = None;
    let mut out_b = None;
    std::future::poll_fn(|cx| {
        if out_a.is_none()
            && let Poll::Ready(v) = a.as_mut().poll(cx)
        {
            out_a = Some(v);
        }
        if out_b.is_none()
            && let Poll::Ready(v) = b.as_mut().poll(cx)
        {
            out_b = Some(v);
        }
        if out_a.is_some() && out_b.is_some() {
            Poll::Ready((out_a.take().unwrap(), out_b.take().unwrap()))
        } else {
            Poll::Pending
        }
    })
    .await
}

pub async fn query(
    display: &gdk::Display,
    outputs: &[Output],
    cancel: &gio::Cancellable,
) -> Result<Vec<Window>, String> {
    let profile = crate::platform::env::profile();
    if profile.has_hyprland_ipc {
        return hyprland::query(cancel).await;
    }
    if profile.has_niri_ipc {
        return niri::query(display, outputs, cancel).await;
    }
    Ok(vec![])
}

/// Availability describes installed native compositor providers, not Shell code.
pub fn available() -> bool {
    crate::platform::env::capabilities().supports_window_detection
}
