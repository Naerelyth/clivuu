//! niri window geometry provider via `niri msg --json`.
use super::{Window, join2, json, rect};
use clivuu_core::{
    annotation::Bounds,
    capture::{Output, intersect},
};
use gtk::{gdk, gio, prelude::*};
use serde_json::Value;

pub(super) async fn query(
    display: &gdk::Display,
    outputs: &[Output],
    cancel: &gio::Cancellable,
) -> Result<Vec<Window>, String> {
    let (windows, workspaces) = join2(
        json(&["niri", "msg", "--json", "windows"], cancel),
        json(&["niri", "msg", "--json", "workspaces"], cancel),
    )
    .await;
    let monitors = display.monitors();
    let connectors: Vec<(String, Bounds)> = (0..monitors.n_items())
        .filter_map(|i| {
            let m = monitors.item(i).and_downcast::<gdk::Monitor>()?;
            let connector = m.connector()?.to_string();
            let g = m.geometry();
            let geom = Bounds {
                x: g.x() as f64,
                y: g.y() as f64,
                width: g.width() as f64,
                height: g.height() as f64,
            };
            Some((connector, match_output_rect(geom, outputs)))
        })
        .collect();
    Ok(parse(&windows?, &workspaces?, &connectors))
}

/// Match a GDK monitor's geometry against `outputs` by spatial overlap instead
/// of assuming `display.monitors()` and `outputs` share identical index order.
fn match_output_rect(geom: Bounds, outputs: &[Output]) -> Bounds {
    outputs
        .iter()
        .map(|o| {
            let overlap = intersect(geom, o.rect);
            let area = (overlap.width.max(0.)) * (overlap.height.max(0.));
            (area, o.rect)
        })
        .filter(|(area, _)| *area > 0.)
        .max_by(|(a, _), (b, _)| a.total_cmp(b))
        .map_or(geom, |(_, rect)| rect)
}

pub(super) fn parse(
    windows: &Value,
    workspaces: &Value,
    connectors: &[(String, Bounds)],
) -> Vec<Window> {
    windows
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| {
            let ws = workspaces.as_array()?.iter().find(|ws| {
                ws["is_active"].as_bool() == Some(true) && ws["id"] == w["workspace_id"]
            })?;
            let output = connectors
                .iter()
                .find(|(name, _)| Some(name.as_str()) == ws["output"].as_str())?
                .1;
            let layout = &w["layout"];
            let x = layout["tile_pos_in_workspace_view"][0].as_f64()?;
            let y = layout["tile_pos_in_workspace_view"][1].as_f64()?;
            let rect = rect(&serde_json::json!({
                "x": (output.x + x + layout["window_offset_in_tile"][0].as_f64().unwrap_or(0.)).round(),
                "y": (output.y + y + layout["window_offset_in_tile"][1].as_f64().unwrap_or(0.)).round(),
                "width": layout["window_size"][0],
                "height": layout["window_size"][1]
            }))?;
            Some(Window {
                rect,
                focused: w["is_focused"].as_bool() == Some(true),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_outputs_by_geometry_regardless_of_slice_order() {
        let left = Bounds {
            x: -1920.,
            y: 0.,
            width: 1920.,
            height: 1080.,
        };
        let right = Bounds {
            x: 0.,
            y: 0.,
            width: 2560.,
            height: 1440.,
        };
        // Reversed relative to GDK enumeration order.
        let outputs = [
            Output {
                rect: right,
                scale: 1.5,
            },
            Output {
                rect: left,
                scale: 1.,
            },
        ];
        assert_eq!(match_output_rect(left, &outputs), left);
        assert_eq!(match_output_rect(right, &outputs), right);

        let connectors = vec![("HDMI-A-1".into(), left), ("DP-1".into(), right)];
        let workspaces = json!([
            {"id": 1, "output": "HDMI-A-1", "is_active": true},
            {"id": 2, "output": "DP-1", "is_active": false}
        ]);
        let windows = json!([
            {
                "workspace_id": 1,
                "is_focused": true,
                "layout": {
                    "tile_pos_in_workspace_view": [100.0, 40.0],
                    "window_offset_in_tile": [4.0, 2.0],
                    "window_size": [800, 600]
                }
            },
            {
                "workspace_id": 2,
                "is_focused": false,
                "layout": {
                    "tile_pos_in_workspace_view": [0.0, 0.0],
                    "window_offset_in_tile": [0.0, 0.0],
                    "window_size": [500, 500]
                }
            }
        ]);
        let found = parse(&windows, &workspaces, &connectors);
        assert_eq!(found.len(), 1);
        assert!(found[0].focused);
        assert_eq!(
            found[0].rect,
            Bounds {
                x: -1816.,
                y: 42.,
                width: 800.,
                height: 600.,
            }
        );
    }
}
