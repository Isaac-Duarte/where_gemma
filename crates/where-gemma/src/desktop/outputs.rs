//! Where each output is in the compositor's logical space, from xdg-output over a connection of
//! our own: gpui divides by the integer scale, so it can't say for a fractionally scaled one.

use anyhow::Result;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{Event, ZxdgOutputV1};

#[derive(Default)]
pub struct Output {
    /// The connector, such as `eDP-1`.
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

struct State(Vec<Output>);

delegate_noop!(State: ignore WlOutput);
delegate_noop!(State: ZxdgOutputManagerV1);

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutputV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: Event,
        &index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let o = &mut state.0[index];
        match event {
            Event::Name { name } => o.name = name,
            Event::LogicalPosition { x, y } => (o.x, o.y) = (x, y),
            Event::LogicalSize { width, height } => (o.width, o.height) = (width, height),
            _ => {}
        }
    }
}

/// The connected outputs, as they are now: two round trips to the compositor.
pub fn all() -> Result<Vec<Output>> {
    let connection = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
    let qh = queue.handle();
    // Version 2 has the names.
    let manager: ZxdgOutputManagerV1 = globals.bind(&qh, 2..=3, ())?;
    let mut state = State(Vec::new());
    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            let version = global.version.min(4);
            let output: WlOutput = globals.registry().bind(global.name, version, &qh, ());
            manager.get_xdg_output(&output, &qh, state.0.len());
            state.0.push(Output::default());
        }
    }
    queue.roundtrip(&mut state)?;
    Ok(state.0)
}
