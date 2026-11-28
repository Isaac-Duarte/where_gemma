//! The global shortcut through the XDG GlobalShortcuts portal. KDE asks the user to confirm the
//! key once and remembers it in kglobalaccel; `where-gemma` over the socket stays the fallback.

use anyhow::{Context as _, Result};
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use async_channel::Sender;
use futures_lite::StreamExt as _;

use crate::{APP_ID, Cmd};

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
    }
    while let Some(hit) = hits.next().await {
        if hit.shortcut_id() == "toggle" {
            tx.send(Cmd::Toggle).await?;
        }
    }
    Ok(())
}
