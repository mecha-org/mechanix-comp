//! `mx_input_device_manager_v1`: the external input devices attached, for
//! the shell (say, to hide its on-screen keyboard while a physical one is
//! plugged in). What counts as one is the backend's to decide; this module
//! only keeps the list and tells every bound manager. The bookkeeping is
//! display-free: generic over the handle type (the protocol resource in
//! production, `u32` in tests).

use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::wayland::{Dispatch2, GlobalDispatch2};
use tracing::{info, warn};

use crate::backend::Backend;
use crate::protocols::input_device::mx_input_device_manager_v1::{self, MxInputDeviceManagerV1};
use crate::protocols::input_device::mx_input_device_v1::{self, MxInputDeviceV1};
use crate::state::State;

const VERSION: u32 = 1;

/// What a device is. Gamepads are to come: they are not libinput devices,
/// so a separate source will report them through the same calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDeviceKind {
    Keyboard,
}

impl From<InputDeviceKind> for mx_input_device_v1::Kind {
    fn from(kind: InputDeviceKind) -> Self {
        match kind {
            InputDeviceKind::Keyboard => Self::Keyboard,
        }
    }
}

/// The bus a device is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bus {
    Unknown,
    Usb,
    Bluetooth,
    Other,
}

impl Bus {
    /// From a kernel `BUS_*` number (`linux/input.h`).
    pub fn from_kernel(bustype: u16) -> Self {
        match bustype {
            0x03 => Self::Usb,
            0x05 => Self::Bluetooth,
            _ => Self::Other,
        }
    }

    /// Whether a device on this bus is external: plugged in or paired, not
    /// built in.
    pub fn is_external(self) -> bool {
        matches!(self, Self::Usb | Self::Bluetooth)
    }
}

impl From<Bus> for mx_input_device_v1::Bus {
    fn from(bus: Bus) -> Self {
        match bus {
            Bus::Unknown => Self::Unknown,
            Bus::Usb => Self::Usb,
            Bus::Bluetooth => Self::Bluetooth,
            Bus::Other => Self::Other,
        }
    }
}

/// One attached device, as the backend found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDeviceInfo {
    /// The backend's id for the device, unique while it is attached.
    pub key: String,
    pub kind: InputDeviceKind,
    pub name: String,
    /// USB (vendor, product), when known.
    pub usb_id: Option<(u32, u32)>,
    pub bus: Bus,
}

/// The attached devices, and every handle announced for one.
#[derive(Debug)]
pub struct Devices<C> {
    devices: Vec<InputDeviceInfo>,
    handles: Vec<(C, String)>,
}

impl<C> Default for Devices<C> {
    fn default() -> Self {
        Self {
            devices: Vec::new(),
            handles: Vec::new(),
        }
    }
}

impl<C: PartialEq> Devices<C> {
    pub fn iter(&self) -> impl Iterator<Item = &InputDeviceInfo> {
        self.devices.iter()
    }

    /// Add a device. One already listed under the same key is replaced,
    /// and the handles announced for it returned, to be told it is gone.
    pub fn add(&mut self, info: InputDeviceInfo) -> Vec<C> {
        let stale = self.remove(&info.key).unwrap_or_default();
        self.devices.push(info);
        stale
    }

    /// Remove a device: the handles announced for it, or `None` if it was
    /// not listed.
    pub fn remove(&mut self, key: &str) -> Option<Vec<C>> {
        let i = self.devices.iter().position(|d| d.key == key)?;
        self.devices.remove(i);
        let (gone, kept) = std::mem::take(&mut self.handles)
            .into_iter()
            .partition(|(_, k)| k == key);
        self.handles = kept;
        Some(gone.into_iter().map(|(c, _)| c).collect())
    }

    /// Remember a handle announced for the device `key`.
    pub fn attach(&mut self, handle: C, key: &str) {
        self.handles.push((handle, key.to_owned()));
    }

    /// Forget a handle the client destroyed.
    pub fn detach(&mut self, handle: &C) {
        self.handles.retain(|(c, _)| c != handle);
    }
}

/// Every bound manager and the device list.
#[derive(Default)]
pub struct InputDeviceState {
    pub devices: Devices<MxInputDeviceV1>,
    managers: Vec<MxInputDeviceManagerV1>,
}

impl InputDeviceState {
    /// Advertise `mx_input_device_manager_v1`, to unrestricted clients only.
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<MxInputDeviceManagerV1, InputDeviceUdata> + 'static,
    {
        dh.create_global::<D, MxInputDeviceManagerV1, _>(VERSION, InputDeviceUdata);
        Self::default()
    }
}

/// Marker so the global and its objects dispatch here.
pub struct InputDeviceUdata;

/// Announce `info` to `manager`'s client: a new handle and its details.
fn announce<D>(
    dh: &DisplayHandle,
    manager: &MxInputDeviceManagerV1,
    info: &InputDeviceInfo,
) -> Option<MxInputDeviceV1>
where
    D: Dispatch<MxInputDeviceV1, InputDeviceUdata> + 'static,
{
    let client = manager.client()?;
    let handle = client
        .create_resource::<MxInputDeviceV1, _, D>(dh, manager.version(), InputDeviceUdata)
        .ok()?;
    manager.device(&handle);
    handle.kind(info.kind.into());
    handle.name(info.name.clone());
    if let Some((vendor, product)) = info.usb_id {
        handle.usb_id(vendor, product);
    }
    handle.bus(info.bus.into());
    handle.done();
    Some(handle)
}

impl<BackendData: Backend + 'static> State<BackendData> {
    /// A device was attached: list it and tell every bound manager.
    pub fn input_device_added(&mut self, info: InputDeviceInfo) {
        info!(
            name = %info.name,
            kind = ?info.kind,
            bus = ?info.bus,
            usb_id = ?info.usb_id.map(|(v, p)| format!("{v:04x}:{p:04x}")),
            "Input device attached"
        );
        let state = &mut self.input_devices;
        for stale in state.devices.add(info.clone()) {
            stale.removed();
        }
        for manager in &state.managers {
            match announce::<Self>(&self.display_handle, manager, &info) {
                Some(handle) => state.devices.attach(handle, &info.key),
                None => warn!("Failed to announce an input device to a client"),
            }
        }
    }

    /// A device was detached: tell every handle for it. A device that was
    /// never listed is ignored.
    pub fn input_device_removed(&mut self, key: &str) {
        let Some(handles) = self.input_devices.devices.remove(key) else {
            return;
        };
        info!(key, "Input device detached");
        for handle in handles {
            handle.removed();
        }
    }
}

impl<BackendData: Backend + 'static> GlobalDispatch2<MxInputDeviceManagerV1, State<BackendData>>
    for InputDeviceUdata
{
    fn can_view(&self, client: &Client) -> bool {
        crate::state::client_is_unrestricted(client)
    }

    fn bind(
        &self,
        state: &mut State<BackendData>,
        dh: &DisplayHandle,
        _client: &Client,
        resource: New<MxInputDeviceManagerV1>,
        data_init: &mut DataInit<'_, State<BackendData>>,
    ) {
        let manager = data_init.init(resource, InputDeviceUdata);
        let state = &mut state.input_devices;
        let announced: Vec<_> = state
            .devices
            .iter()
            .filter_map(|info| {
                announce::<State<BackendData>>(dh, &manager, info).map(|h| (h, info.key.clone()))
            })
            .collect();
        for (handle, key) in announced {
            state.devices.attach(handle, &key);
        }
        manager.done();
        state.managers.push(manager);
    }
}

impl<BackendData: Backend + 'static> Dispatch2<MxInputDeviceManagerV1, State<BackendData>>
    for InputDeviceUdata
{
    fn request(
        &self,
        state: &mut State<BackendData>,
        _client: &Client,
        resource: &MxInputDeviceManagerV1,
        request: mx_input_device_manager_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State<BackendData>>,
    ) {
        match request {
            mx_input_device_manager_v1::Request::Destroy => {
                state.input_devices.managers.retain(|m| m != resource);
            }
        }
    }

    fn destroyed(
        &self,
        state: &mut State<BackendData>,
        _client: ClientId,
        resource: &MxInputDeviceManagerV1,
    ) {
        state.input_devices.managers.retain(|m| m != resource);
    }
}

impl<BackendData: Backend + 'static> Dispatch2<MxInputDeviceV1, State<BackendData>>
    for InputDeviceUdata
{
    fn request(
        &self,
        state: &mut State<BackendData>,
        _client: &Client,
        resource: &MxInputDeviceV1,
        request: mx_input_device_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State<BackendData>>,
    ) {
        match request {
            mx_input_device_v1::Request::Destroy => state.input_devices.devices.detach(resource),
        }
    }

    fn destroyed(
        &self,
        state: &mut State<BackendData>,
        _client: ClientId,
        resource: &MxInputDeviceV1,
    ) {
        state.input_devices.devices.detach(resource);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kbd(key: &str) -> InputDeviceInfo {
        InputDeviceInfo {
            key: key.into(),
            kind: InputDeviceKind::Keyboard,
            name: format!("Keyboard {key}"),
            usb_id: Some((0x046d, 0xc31c)),
            bus: Bus::Usb,
        }
    }

    #[test]
    fn add_then_remove_returns_its_handles() {
        let mut d = Devices::<u32>::default();
        assert!(d.add(kbd("event5")).is_empty());
        d.attach(1, "event5");
        d.attach(2, "event5");
        assert_eq!(d.remove("event5"), Some(vec![1, 2]));
        assert_eq!(d.iter().count(), 0);
    }

    #[test]
    fn removing_one_of_two_keeps_the_other() {
        let mut d = Devices::<u32>::default();
        d.add(kbd("event5"));
        d.add(kbd("event6"));
        d.attach(1, "event5");
        d.attach(2, "event6");
        assert_eq!(d.remove("event5"), Some(vec![1]));
        let keys: Vec<_> = d.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["event6"]);
        assert_eq!(d.remove("event6"), Some(vec![2]));
    }

    #[test]
    fn removing_an_unknown_device_is_ignored() {
        let mut d = Devices::<u32>::default();
        d.add(kbd("event5"));
        assert_eq!(d.remove("event9"), None);
        assert_eq!(d.iter().count(), 1);
    }

    #[test]
    fn adding_a_listed_key_again_replaces_it() {
        let mut d = Devices::<u32>::default();
        d.add(kbd("event5"));
        d.attach(1, "event5");
        assert_eq!(d.add(kbd("event5")), vec![1], "the stale handle is gone");
        assert_eq!(d.iter().count(), 1);
    }

    #[test]
    fn a_destroyed_handle_is_not_told_of_removal() {
        let mut d = Devices::<u32>::default();
        d.add(kbd("event5"));
        d.attach(1, "event5");
        d.attach(2, "event5");
        d.detach(&1);
        assert_eq!(d.remove("event5"), Some(vec![2]));
    }

    #[test]
    fn only_usb_and_bluetooth_are_external() {
        assert_eq!(Bus::from_kernel(0x03), Bus::Usb);
        assert_eq!(Bus::from_kernel(0x05), Bus::Bluetooth);
        assert!(Bus::from_kernel(0x03).is_external());
        assert!(Bus::from_kernel(0x05).is_external());
        // i8042, host, virtual.
        assert!(!Bus::from_kernel(0x11).is_external());
        assert!(!Bus::from_kernel(0x19).is_external());
        assert!(!Bus::from_kernel(0x06).is_external());
        assert!(!Bus::Unknown.is_external());
    }
}
