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
    /// The physical device, unique while it is attached: every node of one
    /// device (a keyboard's typing, media and power keys are often three)
    /// shares it.
    pub key: String,
    pub kind: InputDeviceKind,
    pub name: String,
    /// USB (vendor, product), when known.
    pub usb_id: Option<(u32, u32)>,
    pub bus: Bus,
}

/// One physical device and its nodes.
#[derive(Debug)]
struct Group {
    /// What is announced: what its first node said of itself.
    info: InputDeviceInfo,
    /// The backend's id of each node.
    nodes: Vec<String>,
}

/// The attached devices, and every handle announced for one.
///
/// A device is listed as soon as its first node appears, and goes with its
/// last. Plenty of mouse receivers and remotes declare a whole keyboard's
/// keys: no capability tells them from a real keyboard, so telling them
/// apart is left to the client.
#[derive(Debug)]
pub struct Devices<C> {
    groups: Vec<Group>,
    handles: Vec<(C, String)>,
}

impl<C> Default for Devices<C> {
    fn default() -> Self {
        Self {
            groups: Vec::new(),
            handles: Vec::new(),
        }
    }
}

impl<C: PartialEq> Devices<C> {
    /// The listed devices.
    pub fn iter(&self) -> impl Iterator<Item = &InputDeviceInfo> {
        self.groups.iter().map(|g| &g.info)
    }

    /// A node appeared: its device, if this is the device's first node and
    /// the device is to be announced.
    pub fn add_node(&mut self, node: &str, info: InputDeviceInfo) -> Option<InputDeviceInfo> {
        if self
            .groups
            .iter()
            .any(|g| g.nodes.iter().any(|n| n == node))
        {
            return None;
        }
        if let Some(g) = self.groups.iter_mut().find(|g| g.info.key == info.key) {
            g.nodes.push(node.to_owned());
            return None;
        }
        self.groups.push(Group {
            info: info.clone(),
            nodes: vec![node.to_owned()],
        });
        Some(info)
    }

    /// A node went away. When it was its device's last, the device goes
    /// too: its handles, to be told it is gone.
    pub fn remove_node(&mut self, node: &str) -> Option<Vec<C>> {
        let i = self
            .groups
            .iter()
            .position(|g| g.nodes.iter().any(|n| n == node))?;
        let g = &mut self.groups[i];
        g.nodes.retain(|n| n != node);
        if !g.nodes.is_empty() {
            return None;
        }
        let key = self.groups.remove(i).info.key;
        let (gone, kept) = std::mem::take(&mut self.handles)
            .into_iter()
            .partition(|(_, k)| *k == key);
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
    /// A node of an external device appeared: list its device, if new, and
    /// tell every bound manager.
    pub fn input_device_node_added(&mut self, node: &str, info: InputDeviceInfo) {
        let state = &mut self.input_devices;
        let Some(info) = state.devices.add_node(node, info) else {
            return;
        };
        info!(
            name = %info.name,
            kind = ?info.kind,
            bus = ?info.bus,
            usb_id = ?info.usb_id.map(|(v, p)| format!("{v:04x}:{p:04x}")),
            "Input device attached"
        );
        for manager in &state.managers {
            match announce::<Self>(&self.display_handle, manager, &info) {
                Some(handle) => state.devices.attach(handle, &info.key),
                None => warn!("Failed to announce an input device to a client"),
            }
        }
    }

    /// A node went away: when its device was listed and this was its last
    /// node, tell every handle for it.
    pub fn input_device_node_removed(&mut self, node: &str) {
        let Some(handles) = self.input_devices.devices.remove_node(node) else {
            return;
        };
        info!(node, "Input device detached");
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

    fn kbd(key: &str, name: &str) -> InputDeviceInfo {
        InputDeviceInfo {
            key: key.into(),
            kind: InputDeviceKind::Keyboard,
            name: name.into(),
            usb_id: Some((0x046d, 0xc31c)),
            bus: Bus::Usb,
        }
    }

    fn names(d: &Devices<u32>) -> Vec<&str> {
        d.iter().map(|i| i.name.as_str()).collect()
    }

    #[test]
    fn a_device_is_listed_on_its_first_node() {
        let mut d = Devices::<u32>::default();
        let new = d.add_node("event5", kbd("usb1", "Keyboard"));
        assert_eq!(new.map(|i| i.key), Some("usb1".into()), "announced at once");
        assert_eq!(names(&d), ["Keyboard"]);
        assert!(
            d.add_node("event5", kbd("usb1", "Keyboard")).is_none(),
            "added once"
        );
    }

    #[test]
    fn nodes_of_one_device_are_one_device() {
        let mut d = Devices::<u32>::default();
        assert!(d.add_node("event18", kbd("usb3", "Keyboard")).is_some());
        assert!(d.add_node("event22", kbd("usb3", "Keyboard")).is_none());
        assert!(d.add_node("event23", kbd("usb3", "Keyboard")).is_none());
        assert_eq!(names(&d), ["Keyboard"]);
        d.attach(1, "usb3");
        assert_eq!(d.remove_node("event18"), None, "other nodes remain");
        assert_eq!(d.remove_node("event23"), None);
        assert_eq!(d.remove_node("event22"), Some(vec![1]), "the last node");
        assert!(names(&d).is_empty());
    }

    #[test]
    fn removing_one_of_two_devices_keeps_the_other() {
        let mut d = Devices::<u32>::default();
        d.add_node("event5", kbd("usb1", "A"));
        d.add_node("event6", kbd("usb2", "B"));
        d.attach(1, "usb1");
        d.attach(2, "usb2");
        assert_eq!(d.remove_node("event5"), Some(vec![1]));
        assert_eq!(names(&d), ["B"]);
    }

    #[test]
    fn removing_an_unknown_node_is_ignored() {
        let mut d = Devices::<u32>::default();
        d.add_node("event5", kbd("usb1", "A"));
        assert_eq!(d.remove_node("event9"), None);
        assert_eq!(names(&d), ["A"]);
    }

    #[test]
    fn a_destroyed_handle_is_not_told_of_removal() {
        let mut d = Devices::<u32>::default();
        d.add_node("event5", kbd("usb1", "A"));
        d.attach(1, "usb1");
        d.attach(2, "usb1");
        d.detach(&1);
        assert_eq!(d.remove_node("event5"), Some(vec![2]));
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
