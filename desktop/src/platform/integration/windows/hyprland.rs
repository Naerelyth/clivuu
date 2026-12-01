//! Hyprland window geometry provider via `hyprctl -j`.
use super::{Window, join2, json, rect};
use gtk::gio;
use serde_json::Value;

pub(super) async fn query(cancel: &gio::Cancellable) -> Result<Vec<Window>, String> {
    let (clients, monitors) = join2(
        json(&["hyprctl", "-j", "clients"], cancel),
        json(&["hyprctl", "-j", "monitors"], cancel),
    )
    .await;
    Ok(parse(&clients?, &monitors?))
}

pub(super) fn parse(clients: &Value, monitors: &Value) -> Vec<Window> {
    let visible: Vec<_> = monitors
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|m| {
            [
                m["activeWorkspace"]["id"].clone(),
                m["specialWorkspace"]["id"].clone(),
            ]
        })
        .filter(|v| v.as_i64().is_some_and(|n| n != 0))
        .collect();
    clients
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| {
            w["mapped"].as_bool() != Some(false)
                && w["hidden"].as_bool() != Some(true)
                && visible.contains(&w["workspace"]["id"])
        })
        .filter_map(|w| {
            rect(&serde_json::json!({
                "x": w["at"][0],
                "y": w["at"][1],
                "width": w["size"][0],
                "height": w["size"][1]
            }))
            .map(|rect| Window {
                rect,
                focused: w["focusHistoryID"].as_i64() == Some(0),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clivuu_core::annotation::Bounds;
    use serde_json::json;

    #[test]
    fn filters_to_visible_mapped_windows_and_marks_focused() {
        let monitors = json!([
            {"activeWorkspace": {"id": 2}, "specialWorkspace": {"id": 0}},
            {"activeWorkspace": {"id": 5}, "specialWorkspace": {"id": -98}}
        ]);
        let clients = json!([
            {"mapped": true, "hidden": false, "workspace": {"id": 2}, "at": [10, 20], "size": [400, 300], "focusHistoryID": 0},
            {"mapped": true, "hidden": false, "workspace": {"id": 3}, "at": [0, 0], "size": [200, 200], "focusHistoryID": 1},
            {"mapped": true, "hidden": true, "workspace": {"id": 5}, "at": [0, 0], "size": [200, 200], "focusHistoryID": 2},
            {"mapped": true, "hidden": false, "workspace": {"id": -98}, "at": [50, 60], "size": [320, 240], "focusHistoryID": 3}
        ]);
        let found = parse(&clients, &monitors);
        assert_eq!(found.len(), 2);
        assert!(found[0].focused);
        assert_eq!(
            found[0].rect,
            Bounds {
                x: 10.,
                y: 20.,
                width: 400.,
                height: 300.,
            }
        );
        assert!(!found[1].focused);
        assert_eq!(
            found[1].rect,
            Bounds {
                x: 50.,
                y: 60.,
                width: 320.,
                height: 240.,
            }
        );
    }
}
