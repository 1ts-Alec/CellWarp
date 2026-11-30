//! Minimal `zwlr_output_manager_v1` server for the virtual output.
//!
//! Purpose: let standard wlroots tooling (`wlr-randr`, test harnesses) *observe*
//! the headless output and its live mode, so output geometry can be verified from
//! outside the compositor. The output mode itself is owned by the streaming
//! client (via `VirtualOutputOffer`), so external configuration requests are
//! rejected cleanly with the protocol's `failed` event rather than silently
//! fighting over the resolution.

use std::sync::{Arc, Mutex};

use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use wayland_protocols_wlr::output_management::v1::server::zwlr_output_configuration_head_v1::{
    self, ZwlrOutputConfigurationHeadV1,
};
use wayland_protocols_wlr::output_management::v1::server::zwlr_output_configuration_v1::{
    self, ZwlrOutputConfigurationV1,
};
use wayland_protocols_wlr::output_management::v1::server::zwlr_output_head_v1::{
    self, ZwlrOutputHeadV1,
};
use wayland_protocols_wlr::output_management::v1::server::zwlr_output_manager_v1::{
    self, ZwlrOutputManagerV1,
};
use wayland_protocols_wlr::output_management::v1::server::zwlr_output_mode_v1::{
    self, ZwlrOutputModeV1,
};

use crate::compositor::state::{HeadlessState, OUTPUT_NAME};
use crate::compositor::AppliedMode;

/// Protocol version implemented for the manager/head/config objects.
const MANAGER_VERSION: u32 = 4;
/// Protocol version implemented for mode objects.
const MODE_VERSION: u32 = 3;

/// One advertised head plus its current mode object.
struct HeadEntry {
    manager: ZwlrOutputManagerV1,
    head: ZwlrOutputHeadV1,
    mode: ZwlrOutputModeV1,
}

/// Delegate serving `zwlr_output_manager_v1` for the single virtual output.
pub struct OutputManagementState {
    display_handle: DisplayHandle,
    entries: Arc<Mutex<Vec<HeadEntry>>>,
    serial: Arc<Mutex<u32>>,
}

impl OutputManagementState {
    /// Register the output-management global on `dh`.
    pub fn new(dh: &DisplayHandle) -> Self {
        dh.create_global::<HeadlessState, ZwlrOutputManagerV1, ()>(MANAGER_VERSION, ());
        Self {
            display_handle: dh.clone(),
            entries: Arc::new(Mutex::new(Vec::new())),
            serial: Arc::new(Mutex::new(0)),
        }
    }

    fn next_serial(&self) -> u32 {
        let mut serial = self.serial.lock().expect("output management serial");
        *serial = serial.wrapping_add(1);
        *serial
    }

    /// Notify every connected output-management client that the mode changed.
    pub fn notify_mode(&mut self, applied: AppliedMode) {
        let serial = self.next_serial();
        let mut entries = self.entries.lock().expect("output management entries");
        let mut survivors = Vec::with_capacity(entries.len());

        for entry in entries.drain(..) {
            if !entry.manager.is_alive() || !entry.head.is_alive() {
                continue;
            }
            entry.mode.finished();

            let new_mode = self
                .display_handle
                .get_client(entry.head.id())
                .ok()
                .and_then(|client| {
                    client
                        .create_resource::<ZwlrOutputModeV1, (), HeadlessState>(
                            &self.display_handle,
                            MODE_VERSION,
                            (),
                        )
                        .ok()
                });
            let Some(new_mode) = new_mode else {
                continue;
            };

            send_mode_events(&new_mode, applied);
            entry.head.mode(&new_mode);
            entry.head.current_mode(&new_mode);
            entry.manager.done(serial);
            survivors.push(HeadEntry {
                manager: entry.manager,
                head: entry.head,
                mode: new_mode,
            });
        }

        *entries = survivors;
    }
}

fn send_mode_events(mode: &ZwlrOutputModeV1, applied: AppliedMode) {
    mode.size(i32::from(applied.width), i32::from(applied.height));
    mode.refresh((applied.refresh_mhz / 1_000) as i32);
    mode.preferred();
}

fn send_head_events(head: &ZwlrOutputHeadV1, mode: &ZwlrOutputModeV1, applied: AppliedMode) {
    head.name(OUTPUT_NAME.to_string());
    head.description("CellWarp headless virtual display".to_string());
    head.physical_size(
        i32::from(applied.width) * 254 / 960,
        i32::from(applied.height) * 254 / 960,
    );
    head.mode(mode);
    head.enabled(1);
    head.current_mode(mode);
    head.position(0, 0);
    head.transform(smithay::reexports::wayland_server::protocol::wl_output::Transform::Normal);
    head.scale(1.0);
    head.make("CellWarp".to_string());
    head.model("Headless Virtual Display".to_string());
    head.serial_number(String::new());
}

impl GlobalDispatch<ZwlrOutputManagerV1, ()> for HeadlessState {
    fn bind(
        state: &mut HeadlessState,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrOutputManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, HeadlessState>,
    ) {
        let manager = data_init.init(resource, ());
        let applied = state.applied;

        let Ok(head) = client.create_resource::<ZwlrOutputHeadV1, (), HeadlessState>(
            dh,
            MANAGER_VERSION,
            (),
        ) else {
            return;
        };
        let Ok(mode) =
            client.create_resource::<ZwlrOutputModeV1, (), HeadlessState>(dh, MODE_VERSION, ())
        else {
            return;
        };

        send_mode_events(&mode, applied);
        send_head_events(&head, &mode, applied);
        manager.head(&head);
        let serial = state.output_manager.next_serial();
        manager.done(serial);
        if let Ok(mut entries) = state.output_manager.entries.lock() {
            entries.push(HeadEntry {
                manager,
                head,
                mode,
            });
        }
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for HeadlessState {
    fn request(
        state: &mut HeadlessState,
        _client: &Client,
        resource: &ZwlrOutputManagerV1,
        request: zwlr_output_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, HeadlessState>,
    ) {
        match request {
            zwlr_output_manager_v1::Request::CreateConfiguration { id, serial: _ } => {
                let _config = data_init.init(id, ());
                let _ = state;
            }
            zwlr_output_manager_v1::Request::Stop => {
                resource.finished();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputHeadV1, ()> for HeadlessState {
    fn request(
        _state: &mut HeadlessState,
        _client: &Client,
        _resource: &ZwlrOutputHeadV1,
        _request: zwlr_output_head_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, HeadlessState>,
    ) {
    }
}

impl Dispatch<ZwlrOutputModeV1, ()> for HeadlessState {
    fn request(
        _state: &mut HeadlessState,
        _client: &Client,
        _resource: &ZwlrOutputModeV1,
        _request: zwlr_output_mode_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, HeadlessState>,
    ) {
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, ()> for HeadlessState {
    fn request(
        state: &mut HeadlessState,
        _client: &Client,
        resource: &ZwlrOutputConfigurationV1,
        request: zwlr_output_configuration_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, HeadlessState>,
    ) {
        match request {
            zwlr_output_configuration_v1::Request::EnableHead { id, head: _ } => {
                let _config_head = data_init.init(id, ());
            }
            zwlr_output_configuration_v1::Request::DisableHead { .. } => {
                // A streaming session always needs its output.
                resource.failed();
            }
            zwlr_output_configuration_v1::Request::Apply
            | zwlr_output_configuration_v1::Request::Test => {
                // The mode is owned by the streaming client negotiation; external
                // configuration is reported as failed instead of silently ignored.
                let _ = state;
                resource.failed();
            }
            zwlr_output_configuration_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, ()> for HeadlessState {
    fn request(
        _state: &mut HeadlessState,
        _client: &Client,
        _resource: &ZwlrOutputConfigurationHeadV1,
        _request: zwlr_output_configuration_head_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, HeadlessState>,
    ) {
    }
}
