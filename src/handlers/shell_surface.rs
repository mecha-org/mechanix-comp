//! `mx_shell_surface_manager_v1` and `mx_shell_surface_v1`
//! (`protocols/mx-shell-surface-v1.xml`).
//!
//! Lets privileged shell clients give a `zwlr_layer_surface_v1` shell state:
//! a [`ShellRole`], chosen before its initial configure, whether it is
//! hidden, and an optional backdrop scrim colour. All three are
//! double-buffered on the surface ([`ShellState`]) and apply on its commit. [`crate::layout`] reads [`shell_role`] to place the
//! layer surface in the corresponding stacking [`Slot`](crate::layout::Slot),
//! [`crate::input`] uses it to recognize edge gesture surfaces, and every
//! place that shows a layer surface, routes input or focus to it or reserves
//! its zone skips one that is [`hidden`].

use std::sync::atomic::{AtomicBool, Ordering};

use smithay::{
    backend::renderer::Color32F,
    desktop::{LayerMap, LayerSurface, WindowSurfaceType, layer_map_for_output},
    reexports::{
        wayland_protocols_wlr::layer_shell::v1::server::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        wayland_server::{
            Client, DataInit, DisplayHandle, New, Resource, WEnum,
            backend::{ClientId, GlobalId},
            protocol::wl_surface::WlSurface,
        },
    },
    wayland::{
        Dispatch2, GlobalDispatch2,
        compositor::{Cacheable, with_states},
        shell::wlr_layer::{LayerSurfaceData, WlrLayerShellState},
    },
};

use crate::{
    backend::Backend,
    protocols::shell_surface::{
        mx_shell_surface_manager_v1::{self, Error, MxShellSurfaceManagerV1},
        mx_shell_surface_v1::{self, MxShellSurfaceV1},
    },
    state::{State, client_is_unrestricted},
};

pub use crate::protocols::shell_surface::mx_shell_surface_manager_v1::Role as ShellRole;

const VERSION: u32 = 1;

/// A layer surface's shell state, double-buffered on its `wl_surface`:
/// pending as `mx_shell_surface_v1` sets it, current from the next commit.
#[derive(Debug, Default, Clone, Copy)]
pub struct ShellState {
    /// `None` for no role, `none` included.
    pub role: Option<ShellRole>,
    pub hidden: bool,
    /// Solid backdrop colour (premultiplied) drawn beneath a prompt surface.
    pub scrim: Option<Color32F>,
}

impl Cacheable for ShellState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// Whether a layer surface has a shell surface now: at most one at a time.
#[derive(Default)]
struct Constructed(AtomicBool);

/// The current shell state of the layer surface `surface`.
fn state_of(surface: &WlSurface) -> ShellState {
    with_states(surface, |states| {
        *states.cached_state.get::<ShellState>().current()
    })
}

/// Returns the [`ShellRole`] `layer` has now, if any.
pub fn shell_role(layer: &LayerSurface) -> Option<ShellRole> {
    state_of(layer.wl_surface()).role
}

/// Whether `layer` is hidden now: not shown, no input or focus, and no
/// reserved zone.
pub fn hidden(layer: &LayerSurface) -> bool {
    state_of(layer.wl_surface()).hidden
}

/// The solid scrim colour `layer` currently asks to show beneath it, if any.
pub fn scrim(layer: &LayerSurface) -> Option<Color32F> {
    state_of(layer.wl_surface()).scrim
}

/// Straight-alpha `0..=u32::MAX` channels to a premultiplied [`Color32F`],
/// or `None` when alpha is zero (scrim disabled).
fn scrim_color(r: u32, g: u32, b: u32, a: u32) -> Option<Color32F> {
    if a == 0 {
        return None;
    }
    let f = |c: u32| (f64::from(c) / f64::from(u32::MAX)) as f32;
    let alpha = f(a);
    Some(Color32F::new(
        f(r) * alpha,
        f(g) * alpha,
        f(b) * alpha,
        alpha,
    ))
}

/// The layer surfaces of `map` that are shown. Whatever draws a layer
/// surface, gives it input, focus or frames, or counts it as on screen goes
/// through this, so a hidden one is left out of all of them at once.
pub fn shown_layers(map: &LayerMap) -> impl DoubleEndedIterator<Item = &LayerSurface> {
    map.layers().filter(|layer| !hidden(layer))
}

/// The layer surface on `surface` is gone: its shell state goes with it, so
/// a new layer surface on the same `wl_surface` starts shown, without a
/// role, and may get a shell surface of its own.
pub fn layer_destroyed(surface: &WlSurface) {
    // A `wl_surface` destroyed first takes its state with it.
    if !surface.is_alive() {
        return;
    }
    release(surface);
    with_states(surface, |states| {
        *states.cached_state.get::<ShellState>().current() = ShellState::default();
    });
}

/// The layer surface on `surface` gives up its shell state: shown and
/// without a role from its next commit, and free to get a new shell surface.
fn release(surface: &WlSurface) {
    with_states(surface, |states| {
        *states.cached_state.get::<ShellState>().pending() = ShellState::default();
        if let Some(constructed) = states.data_map.get::<Constructed>() {
            constructed.0.store(false, Ordering::Relaxed);
        }
    });
}

/// Whether some layer surface has the osk role, on any layer, mapped or
/// hidden or not.
pub fn osk_role_held(layer_shell: &WlrLayerShellState) -> bool {
    layer_shell
        .layer_surfaces()
        .any(|layer| state_of(layer.wl_surface()).role == Some(ShellRole::Osk))
}

/// Marker so the `mx_shell_surface_manager_v1` global and resources dispatch here.
pub struct ShellSurfaceManagerUdata;

/// The layer surface a `mx_shell_surface_v1` extends, and its `wl_surface`.
struct Extended {
    layer_surface: ZwlrLayerSurfaceV1,
    surface: WlSurface,
}

/// What a `mx_shell_surface_v1` extends; `None` for one made inert because
/// its layer surface was already gone.
pub struct ShellSurfaceUdata(Option<Extended>);

impl ShellSurfaceUdata {
    /// The `wl_surface` this shell surface drives, while its layer surface
    /// lives: once that is destroyed the shell surface is inert, even if the
    /// `wl_surface` gets a new layer surface.
    fn surface(&self) -> Option<&WlSurface> {
        self.0
            .as_ref()
            .filter(|extended| extended.layer_surface.is_alive())
            .map(|extended| &extended.surface)
    }
}

/// Registers the `mx_shell_surface_manager_v1` global, restricted to
/// unrestricted (host/shell) clients.
pub fn init_shell_surface_manager<D>(dh: &DisplayHandle) -> GlobalId
where
    D: smithay::reexports::wayland_server::GlobalDispatch<
            MxShellSurfaceManagerV1,
            ShellSurfaceManagerUdata,
        > + 'static,
{
    dh.create_global::<D, MxShellSurfaceManagerV1, _>(VERSION, ShellSurfaceManagerUdata)
}

impl<BackendData: Backend + 'static> GlobalDispatch2<MxShellSurfaceManagerV1, State<BackendData>>
    for ShellSurfaceManagerUdata
{
    fn can_view(&self, client: &Client) -> bool {
        client_is_unrestricted(client)
    }

    fn bind(
        &self,
        _state: &mut State<BackendData>,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<MxShellSurfaceManagerV1>,
        data_init: &mut DataInit<'_, State<BackendData>>,
    ) {
        data_init.init(resource, ShellSurfaceManagerUdata);
    }
}

impl<BackendData: Backend + 'static> Dispatch2<MxShellSurfaceManagerV1, State<BackendData>>
    for ShellSurfaceManagerUdata
{
    fn request(
        &self,
        state: &mut State<BackendData>,
        _client: &Client,
        resource: &MxShellSurfaceManagerV1,
        request: mx_shell_surface_manager_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, State<BackendData>>,
    ) {
        match request {
            mx_shell_surface_manager_v1::Request::Destroy => {}
            mx_shell_surface_manager_v1::Request::GetShellSurface {
                id,
                layer_surface,
                role,
            } => {
                let WEnum::Value(role) = role else {
                    resource.post_error(Error::InvalidRole, "invalid shell surface role");
                    return;
                };
                let role = (role != ShellRole::None).then_some(role);
                match construct(state, &layer_surface, role) {
                    Ok(surface) => {
                        data_init.init(id, ShellSurfaceUdata(surface));
                    }
                    Err(Error::AlreadyConfigured) => resource.post_error(
                        Error::AlreadyConfigured,
                        "layer_surface was already configured",
                    ),
                    Err(err) => {
                        resource.post_error(err, "layer_surface already has a shell surface")
                    }
                }
            }
        }
    }
}

/// Give the layer surface its shell state, pending its next commit. `None`
/// when its surface is gone: the shell surface is then inert.
fn construct<BackendData: Backend>(
    state: &mut State<BackendData>,
    layer_surface: &ZwlrLayerSurfaceV1,
    role: Option<ShellRole>,
) -> Result<Option<Extended>, Error> {
    // On the surface, not the mapped layer: a surface that is not on an
    // output yet keeps its state for when it is.
    let Some(layer) = state
        .layer_shell_state
        .layer_surfaces()
        .find(|l| l.shell_surface() == layer_surface)
    else {
        return Ok(None);
    };
    let surface = layer.wl_surface().clone();
    with_states(&surface, |states| {
        let configured = states
            .data_map
            .get::<LayerSurfaceData>()
            .is_some_and(|d| d.lock().unwrap().initial_configure_sent);
        if configured {
            return Err(Error::AlreadyConfigured);
        }
        states
            .data_map
            .insert_if_missing_threadsafe(Constructed::default);
        let constructed = &states.data_map.get::<Constructed>().unwrap().0;
        if constructed.swap(true, Ordering::Relaxed) {
            return Err(Error::AlreadyConstructed);
        }
        *states.cached_state.get::<ShellState>().pending() = ShellState {
            role,
            hidden: false,
            scrim: None,
        };
        Ok(())
    })?;
    Ok(Some(Extended {
        layer_surface: layer_surface.clone(),
        surface,
    }))
}

impl<BackendData: Backend + 'static> Dispatch2<MxShellSurfaceV1, State<BackendData>>
    for ShellSurfaceUdata
{
    fn request(
        &self,
        state: &mut State<BackendData>,
        _client: &Client,
        resource: &MxShellSurfaceV1,
        request: mx_shell_surface_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State<BackendData>>,
    ) {
        let Some(surface) = self.surface() else {
            return;
        };
        match request {
            mx_shell_surface_v1::Request::SetHidden { hidden } => {
                with_states(surface, |states| {
                    states.cached_state.get::<ShellState>().pending().hidden = hidden != 0;
                });
            }
            mx_shell_surface_v1::Request::SetScrim { r, g, b, a } => {
                let scrim = scrim_color(r, g, b, a);
                with_states(surface, |states| {
                    states.cached_state.get::<ShellState>().pending().scrim = scrim;
                });
            }
            mx_shell_surface_v1::Request::SetShowingHome { showing } => {
                // On the output its layer surface is on; none, nothing to show.
                let Some(output) = state
                    .space
                    .outputs()
                    .find(|o| {
                        layer_map_for_output(o)
                            .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                            .is_some()
                    })
                    .cloned()
                else {
                    return;
                };
                if !state.home_watchers.iter().any(|(w, _)| w == resource) {
                    state
                        .home_watchers
                        .push((resource.clone(), surface.clone()));
                }
                state.set_showing_home(&output, showing != 0);
            }
            mx_shell_surface_v1::Request::Destroy => {}
        }
    }

    /// From the next commit, shown and without a role; a new shell surface
    /// may then be made, before the first configure only.
    fn destroyed(
        &self,
        state: &mut State<BackendData>,
        _client: ClientId,
        resource: &MxShellSurfaceV1,
    ) {
        state.home_watchers.retain(|(w, _)| w != resource);
        if let Some(surface) = self.surface() {
            release(surface);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_surface_starts_shown_without_a_role() {
        let state = ShellState::default();
        assert_eq!(state.role, None);
        assert!(!state.hidden);
        assert_eq!(state.scrim, None);
    }

    #[test]
    fn scrim_color_premultiplies_and_zero_alpha_disables() {
        assert_eq!(scrim_color(u32::MAX, 0, 0, 0), None);
        let half = u32::MAX / 2;
        let c = scrim_color(u32::MAX, half, 0, half).unwrap();
        assert!((c.r() - 0.5).abs() < 1e-4);
        assert!((c.g() - 0.25).abs() < 1e-4);
        assert_eq!(c.b(), 0.0);
        assert!((c.a() - 0.5).abs() < 1e-4);
    }
}
