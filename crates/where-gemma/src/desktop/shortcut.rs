//! The global shortcut through the XDG GlobalShortcuts portal. KDE asks the user to confirm the
//! key once and remembers it in kglobalaccel; `where-gemma` over the socket stays the fallback.

use std::sync::OnceLock;

use anyhow::{Context as _, Result};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use async_channel::Sender;
use futures_lite::StreamExt as _;

use crate::app::{APP_ID, Cmd};

static BOUND: OnceLock<String> = OnceLock::new();

/// The key KDE has bound to the search, as KDE words it; `None` if there is none.
// shortcut: read once at startup; follow `ShortcutsChanged` if rebinding while running matters.
pub fn bound() -> Option<&'static str> {
    BOUND.get().map(String::as_str).filter(|k| !k.is_empty())
}

pub fn spawn(tx: Sender<Cmd>) {
    std::thread::Builder::new()
        .name("shortcut".into())
        .spawn(move || {
            if let Err(e) = futures_lite::future::block_on(run(tx)) {
                eprintln!("where-gemma: no global shortcut ({e:#}); bind `where-gemma` instead");
            }
        })
        .expect("spawn shortcut thread");
}

async fn run(tx: Sender<Cmd>) -> Result<()> {
    // Its own connection: host-app registration must come before any other portal call on it,
    // and gpui makes portal calls on ashpd's shared one.
    let conn = ashpd::zbus::Connection::session().await?;
    ashpd::register_host_app_with_connection(conn.clone(), APP_ID.parse()?)
        .await
        .context("registering the app id (is the .desktop file installed?)")?;
    let portal = GlobalShortcuts::with_connection(conn).await?;
    let session = portal.create_session(Default::default()).await?;
    let mut hits = portal.receive_activated().await?;
    let toggle = NewShortcut::new("toggle", "Open where-gemma").preferred_trigger("CTRL+space");
    // Waits on KDE's confirmation dialog the first time; bound ids go through silently after.
    let bound = portal
        .bind_shortcuts(&session, &[toggle], None, Default::default())
        .await?
        .response()?;
    for s in bound.shortcuts() {
        eprintln!(
            "where-gemma: shortcut {:?} bound to {:?}",
            s.id(),
            s.trigger_description()
        );
        if s.id() == "toggle" {
            let _ = BOUND.set(s.trigger_description().to_string());
        }
    }
    while let Some(hit) = hits.next().await {
        if hit.shortcut_id() == "toggle" {
            tx.send(Cmd::Toggle).await?;
        }
    }
    Ok(())
}
