//! Open windows, listed and raised through KWin's own KRunner runner on the session bus.

use std::collections::{HashMap, HashSet};

use where_gemma_plugin::{Action, Item};
use zbus::zvariant::OwnedValue;

use crate::plugins::{PluginHit, hit};

/// The rows' plugin id: Enter on one of them raises a window instead of asking a plugin.
pub const ID: &str = "windows";

/// `Match`'s reply: id, title, icon name, type, relevance, properties.
type Reply = Vec<(
    String,
    String,
    String,
    i32,
    f64,
    HashMap<String, OwnedValue>,
)>;

// shortcut: KWin only; Hyprland/Omarchy would use `hyprctl clients -j` and `hyprctl dispatch
// focuswindow`, once that is a target.
fn call(
    method: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
) -> zbus::Result<zbus::Message> {
    zbus::block_on(async {
        let conn = zbus::Connection::session().await?;
        conn.call_method(
            Some("org.kde.KWin"),
            "/WindowsRunner",
            Some("org.kde.krunner1"),
            method,
            body,
        )
        .await
    })
}

/// The open windows whose title matches `words`, in KWin's order; every one for no words.
pub fn find(words: &str) -> zbus::Result<Vec<PluginHit>> {
    Ok(rows(call("Match", &(words,))?.body().deserialize()?))
}

/// Raises and focuses the window with this id.
pub fn activate(id: &str) -> zbus::Result<()> {
    call("Run", &(id, "")).map(drop)
}

fn rows(reply: Reply) -> Vec<PluginHit> {
    // The launcher's own window has no title, so it goes with the other untitled ones. An empty
    // query lists each window twice, the second time less relevant.
    let mut seen = HashSet::new();
    let titled = reply
        .into_iter()
        .filter(|w| !w.1.is_empty() && seen.insert(w.0.clone()));
    titled
        .map(|(id, title, icon, _, _, props)| {
            let subtitle = props
                .get("subtext")
                .and_then(|v| <&str>::try_from(&**v).ok());
            let item = Item {
                id,
                title,
                subtitle: subtitle.unwrap_or_default().to_string(),
                // shortcut: a window with no icon name sends raw `icon-data`, not decoded; it
                // gets the generic window icon until that matters.
                icon: if icon.is_empty() {
                    "app-window".into()
                } else {
                    icon
                },
                verb: "Switch to".into(),
                // Selected first, as a scoped plugin's rows are; equal, so KWin's order stays.
                priority: 80,
                preview: None,
                action: Action::Callback,
                secondary: None,
                extra_actions: Vec::new(),
            };
            hit(ID, "Windows", item)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untitled_and_repeated_windows_are_dropped_and_the_rest_keep_their_order() {
        let subtext: OwnedValue =
            zbus::zvariant::Value::from("Activate running window on Desktop 1")
                .try_into()
                .unwrap();
        let w = |id: &str, title: &str, icon: &str| {
            let props = HashMap::from([("subtext".to_string(), subtext.try_clone().unwrap())]);
            (id.into(), title.into(), icon.into(), 100, 0.8, props)
        };
        let rows = rows(vec![
            w("0_{b}", "Konsole", "utilities-terminal"),
            w("0_{x}", "", ""),
            w("0_{a}", "Brave", ""),
            w("0_{b}", "Konsole", "utilities-terminal"),
        ]);
        let got: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.item.id.as_str(),
                    r.item.title.as_str(),
                    r.item.icon.as_str(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("0_{b}", "Konsole", "utilities-terminal"),
                ("0_{a}", "Brave", "app-window")
            ]
        );
        assert_eq!(
            rows[0].item.subtitle,
            "Activate running window on Desktop 1"
        );
        assert_eq!(rows[0].plugin_id, ID);
    }
}
