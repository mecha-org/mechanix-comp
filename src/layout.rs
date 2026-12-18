//! Comet layout: where windows go, which are shown, and the stacking order
//! rendering and hit-testing share.

use std::collections::HashSet;
use std::num::Saturating;
use std::sync::MutexGuard;

use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::desktop::{
    LayerMap, LayerSurface, Space, Window, WindowSurfaceType, layer_map_for_output,
};
use smithay::output::{Mode, Output, Scale};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::Point;
use smithay::utils::{Logical, Rectangle, Size};
use smithay::wayland::compositor::{SurfaceAttributes, with_states};
use smithay::wayland::session_lock::LockSurface;
use smithay::wayland::shell::wlr_layer::{Anchor, ExclusiveZone, Layer, LayerSurfaceCachedState};
use smithay::wayland::shell::xdg::ToplevelSurface;

use crate::backend::Backend;
use crate::handlers::shell_surface::{
    ShellRole, hidden, osk_role_held, scrim, shell_role, shown_layers,
};
use crate::state::State;
use crate::state::WindowMode;

pub fn is_dialog(toplevel: &ToplevelSurface) -> bool {
    toplevel.parent().is_some()
}

fn centered_loc(
    zone: Rectangle<i32, Logical>,
    geo: Rectangle<i32, Logical>,
) -> Point<i32, Logical> {
    Point::from((
        zone.loc.x + (zone.size.w - geo.size.w).max(0) / 2,
        zone.loc.y + (zone.size.h - geo.size.h).max(0) / 2,
    ))
}

/// An output's work zone (minus exclusive zones) and whole area, global.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputAreas {
    pub zone: Rectangle<i32, Logical>,
    pub full: Rectangle<i32, Logical>,
}

impl OutputAreas {
    /// The area `mode` places a window in: the whole output when fullscreen,
    /// else the work zone. Dialogs use the work zone even over a fullscreen
    /// window, so the bar and keyboard never cover them.
    pub(crate) fn for_mode(&self, mode: WindowMode) -> Rectangle<i32, Logical> {
        match mode {
            WindowMode::Fullscreen => self.full,
            WindowMode::Maximized | WindowMode::Floating => self.zone,
        }
    }
}

fn ancestor_chain(
    focused: &WlSurface,
    parent_of: impl Fn(&WlSurface) -> Option<WlSurface>,
) -> Vec<WlSurface> {
    let mut chain = vec![focused.clone()];
    let mut current = focused.clone();
    while let Some(parent) = parent_of(&current) {
        chain.push(parent.clone());
        current = parent;
    }
    chain.reverse();
    chain
}

impl<BackendData: Backend + 'static> State<BackendData> {
    /// Set a toplevel's pending size/bounds/states for `mode` over `area`.
    pub(crate) fn set_toplevel_placement(
        &self,
        toplevel: &ToplevelSurface,
        area: Rectangle<i32, Logical>,
        mode: WindowMode,
    ) {
        toplevel.with_pending_state(|pending| {
            pending.states.unset(xdg_toplevel::State::Maximized);
            pending.states.unset(xdg_toplevel::State::Fullscreen);
            match mode {
                WindowMode::Fullscreen => {
                    pending.size = Some(area.size);
                    pending.bounds = None;
                    pending.states.set(xdg_toplevel::State::Fullscreen);
                }
                WindowMode::Floating => {
                    pending.size = None;
                    pending.bounds = Some(area.size);
                }
                WindowMode::Maximized => {
                    pending.size = Some(area.size);
                    pending.bounds = None;
                    pending.states.set(xdg_toplevel::State::Maximized);
                }
            }
        });
    }

    /// `output`'s work zone for toplevels and whole area, both in global
    /// coordinates. The on-screen keyboard's exclusive zone only applies to
    /// toplevels while a toplevel has keyboard focus; layer-shell surfaces
    /// still obey it through `LayerMap`.
    pub(crate) fn output_areas(&self, output: &Output) -> Option<OutputAreas> {
        let full = self.space.output_geometry(output)?;
        let focus_is_toplevel = self
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .is_some_and(|s| self.is_toplevel_surface(&s));
        let mut zone = if focus_is_toplevel {
            layer_map_for_output(output).non_exclusive_zone()
        } else {
            let osk_held = osk_role_held(&self.layer_shell_state);
            let map = layer_map_for_output(output);
            non_exclusive_zone_without_osk(full.size, &map, osk_held)
        };
        zone.loc += full.loc;
        Some(OutputAreas { zone, full })
    }

    /// Whether `output` currently has a shown on-screen keyboard layer
    /// reserving an exclusive zone.
    pub(crate) fn output_has_osk_zone(&self, output: &Output) -> bool {
        let osk_held = osk_role_held(&self.layer_shell_state);
        layer_map_for_output(output).layers().any(|layer| {
            !layer.exclusive_zone_ignored()
                && stack_slot(layer, osk_held) == Some(Slot::Keyboard)
                && reserves_edge(&layer.cached_state())
        })
    }

    /// The area `mode` places `surface` in on its window's output.
    pub(crate) fn placement_area_of(
        &self,
        surface: &WlSurface,
        mode: WindowMode,
    ) -> Option<Rectangle<i32, Logical>> {
        Some(self.output_areas(&self.output_of(surface)?)?.for_mode(mode))
    }

    /// The placement a toplevel's mode implies: fullscreen, dialog, or maximized.
    pub(crate) fn placement_mode(
        &self,
        surface: &WlSurface,
        toplevel: &ToplevelSurface,
    ) -> WindowMode {
        if self
            .toplevels
            .get(surface)
            .is_some_and(|ws| ws.mode == WindowMode::Fullscreen)
        {
            WindowMode::Fullscreen
        } else if is_dialog(toplevel) {
            WindowMode::Floating
        } else {
            WindowMode::Maximized
        }
    }
}

impl<BackendData: Backend + 'static> State<BackendData> {
    fn parent_of(&self, surface: &WlSurface) -> Option<WlSurface> {
        self.toplevels
            .get(surface)
            .and_then(|ws| ws.window.toplevel())
            .and_then(|t| t.parent())
    }

    fn window_for(&self, surface: &WlSurface) -> Option<Window> {
        self.toplevels.get(surface).map(|ws| ws.window.clone())
    }

    /// The output `surface`'s window is on; for one not yet placed, its
    /// nearest placed ancestor's, else the first output.
    pub(crate) fn output_of(&self, surface: &WlSurface) -> Option<Output> {
        std::iter::successors(Some(surface.clone()), |s| self.parent_of(s))
            .find_map(|s| self.toplevels.get(&s)?.output.clone())
            .or_else(|| self.space.outputs().next().cloned())
    }

    /// Lay out the output `surface`'s window is on. Whether that sent
    /// `surface` a configure.
    pub(crate) fn relayout(&mut self, surface: &WlSurface) -> bool {
        self.output_of(surface)
            .is_some_and(|output| self.apply_layout(&output).contains(surface))
    }

    /// Give `output` `mode`, if any, and its scale and transform, then refit
    /// everything on it.
    pub fn reconfigure_output(&mut self, output: &Output, mode: Option<Mode>) {
        let scale = self.output_scale(output);
        let scale = (scale != output.current_scale().fractional_scale())
            .then_some(Scale::Fractional(scale));
        let transform = self.output_transform();
        let transform = (transform != output.current_transform()).then_some(transform);
        if mode.is_none() && scale.is_none() && transform.is_none() {
            return;
        }
        output.change_current_state(mode, transform, scale, None);
        self.send_scale_transform_on(output);
        layer_map_for_output(output).arrange();
        self.apply_layout(output);
        self.update_capture_constraints(output);
        if !self.is_locked() {
            return;
        }
        let geometry = self.space.output_geometry(output);
        let size = geometry.map(|geo| Size::from((geo.size.w as u32, geo.size.h as u32)));
        let on_output = |surface: &&LockSurface| {
            self.lock_surface_outputs.get(&surface.wl_surface().id()) == Some(output)
        };
        for surface in self.lock_surfaces.iter().filter(on_output) {
            surface.with_pending_state(|pending| pending.size = size);
            surface.send_configure();
        }
    }

    /// Raise the active family, then size, position and configure `output`'s
    /// windows. The windows it sent a configure: those whose placement
    /// changed.
    pub fn apply_layout(&mut self, output: &Output) -> Vec<WlSurface> {
        let mut configured = Vec::new();
        for surface in self.active_family() {
            if let Some(window) = self.window_for(&surface) {
                self.space.raise_element(&window, false);
            }
        }

        let windows: Vec<Window> = self
            .space
            .elements()
            .filter(|window| {
                window
                    .toplevel()
                    .is_some_and(|t| self.is_on(t.wl_surface(), output))
            })
            .cloned()
            .collect();
        let Some(areas) = self.output_areas(output) else {
            self.schedule_render();
            return configured;
        };
        for window in &windows {
            let Some(toplevel) = window.toplevel() else {
                continue;
            };
            let surface = toplevel.wl_surface();

            // Dialogs are centered in their area, pinned to its top-left when too big.
            let mode = self.placement_mode(surface, toplevel);
            let area = areas.for_mode(mode);
            let loc = match mode {
                WindowMode::Floating => centered_loc(area, window.geometry()),
                WindowMode::Fullscreen | WindowMode::Maximized => area.loc,
            };

            if let Some(ws) = self.toplevels.get_mut(surface) {
                ws.mode = mode;
                ws.layout_size = window.geometry().size;
            }
            self.set_toplevel_placement(toplevel, area, mode);
            if toplevel.is_initial_configure_sent() && toplevel.send_pending_configure().is_some() {
                configured.push(surface.clone());
            }
            self.space.relocate_element(window, loc);
        }
        self.schedule_render();
        configured
    }
}

impl<BackendData: Backend + 'static> State<BackendData> {
    /// The focused window plus its ancestor chain.
    pub fn active_group(&self) -> HashSet<WlSurface> {
        let Some(focused) = &self.active_window else {
            return HashSet::new();
        };
        ancestor_chain(focused, |s| self.parent_of(s))
            .into_iter()
            .collect()
    }

    /// Whether a shown modal dialog has `window` as a parent, blocking its input.
    pub fn modal_blocks(&self, visible: &HashSet<WlSurface>, window: &WlSurface) -> bool {
        visible
            .iter()
            .filter(|s| *s != window && self.toplevels.get(*s).is_some_and(|ws| ws.modal))
            .any(|modal| ancestor_chain(modal, |s| self.parent_of(s)).contains(window))
    }

    /// The focused window's root and all its dialogs, in raise order: a
    /// dialog above its parent, the focused window's line above its siblings.
    /// Plain dialogs stay shown while their parent is focused, so a tap
    /// moves focus between them.
    pub fn active_family(&self) -> Vec<WlSurface> {
        let Some(focused) = &self.active_window else {
            return Vec::new();
        };
        let line = self.active_group();
        let root = self.root_of(focused);
        let mut family: Vec<_> = self
            .space
            .elements()
            .enumerate()
            .filter_map(|(z, window)| {
                let surface = window.toplevel()?.wl_surface().clone();
                let depth =
                    std::iter::successors(self.parent_of(&surface), |s| self.parent_of(s)).count();
                (self.root_of(&surface) == root)
                    .then(|| (depth, line.contains(&surface), z, surface))
            })
            .collect();
        family.sort_by_key(|(depth, on_line, z, _)| (*depth, *on_line, *z));
        family.into_iter().map(|(.., surface)| surface).collect()
    }

    fn root_of(&self, surface: &WlSurface) -> WlSurface {
        std::iter::successors(Some(surface.clone()), |s| self.parent_of(s))
            .last()
            .unwrap()
    }

    /// The active family's windows mapped on `output`, the ones it shows:
    /// none while it shows home.
    pub fn visible_surfaces(&self, output: &Output) -> HashSet<WlSurface> {
        let Some(focused) = &self.active_window else {
            return HashSet::new();
        };
        if self.showing_home.contains(output) {
            return HashSet::new();
        }
        let root = self.root_of(focused);
        self.space
            .elements()
            .filter_map(|window| {
                let surface = window.toplevel()?.wl_surface();
                let on = self.toplevels.get(surface)?.output.as_ref() == Some(output);
                (on && self.root_of(surface) == root).then(|| surface.clone())
            })
            .collect()
    }

    /// How `output` stacks: whether its shown windows are a fullscreen family,
    /// and the role of the shell surface with the keyboard focus, if that
    /// role stacks above the keyboard's.
    pub fn stack_mode(&self, output: &Output) -> StackMode {
        let fullscreen = !self.showing_home.contains(output)
            && self.active_window.as_ref().is_some_and(|focused| {
                let root = self.root_of(focused);
                self.is_on(&root, output)
                    && self
                        .toplevels
                        .get(&root)
                        .is_some_and(|ws| ws.mode == WindowMode::Fullscreen)
            });
        let focus = self.seat.get_keyboard().and_then(|k| k.current_focus());
        let focused_role = focus.and_then(|focus| {
            layer_map_for_output(output)
                .layer_for_surface(&focus, WindowSurfaceType::ALL)
                .filter(|layer| !hidden(layer))
                .and_then(role_slot)
        });
        StackMode {
            fullscreen,
            keyboard_over: focused_role.filter(|slot| *slot < Slot::Keyboard),
            osk_role_held: osk_role_held(&self.layer_shell_state),
        }
    }

    /// Whether `surface` is a toplevel mapped on `output`.
    fn is_on(&self, surface: &WlSurface, output: &Output) -> bool {
        self.toplevels.get(surface).is_some_and(|ws| {
            ws.output.as_ref() == Some(output) && self.space.elements().any(|w| w == &ws.window)
        })
    }

    /// Whether `surface` is a toplevel mapped into the space.
    pub fn is_mapped(&self, surface: &WlSurface) -> bool {
        let Some(ws) = self.toplevels.get(surface) else {
            return false;
        };
        self.space.elements().any(|window| window == &ws.window)
    }
}

/// One entry of the stacking order, at its location in global coordinates.
pub struct Stacked<'a> {
    pub entry: StackEntry<'a>,
    pub loc: Point<i32, Logical>,
}

/// What a stacking order entry draws and takes input for.
pub enum StackEntry<'a> {
    /// A layer surface's popups and/or its own surface tree, as `kind` selects.
    Layer(&'a LayerSurface, WindowSurfaceType),
    /// A solid full-output backdrop requested by a shown prompt surface.
    Scrim(Color32F),
    /// A shown window with its popups.
    Window(&'a Window),
}

/// How an output stacks, beyond its layer surfaces' own roles.
#[derive(Debug, Clone, Copy, Default)]
pub struct StackMode {
    /// The shown windows are a fullscreen family: they go above Top layers.
    pub fullscreen: bool,
    /// The role of the shell surface with the keyboard focus, when that role
    /// stacks above the keyboard: the keyboard goes directly above it, so
    /// the surface can be typed into. The lock, any app and any surface
    /// already below the keyboard leave it in its own slot.
    pub(crate) keyboard_over: Option<Slot>,
    /// Some surface has the osk role: no other is taken for the keyboard by
    /// its `"osk"` namespace.
    pub osk_role_held: bool,
}

/// Where surfaces stack, front to back. Shell roles come from
/// `mx_shell_surface_manager_v1` and only count in Overlay (the `"osk"`
/// namespace fallback in Top too, see [`stack_slot`]); everything else keeps
/// the protocol's layer order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Slot {
    Prompt,
    Scrim,
    Bar,
    Osd,
    Panel,
    Edge,
    Keyboard,
    View,
    Overlay,
    FullscreenWindows,
    Top,
    BottomPopups,
    BackgroundPopups,
    Windows,
    Bottom,
    Background,
}

/// Where a surface in `slot` sorts, front to back: by its slot, except the
/// keyboard, which goes directly in front of `keyboard_over`'s surfaces (see
/// [`StackMode::keyboard_over`]).
fn order_key(slot: Slot, keyboard_over: Option<Slot>) -> (Slot, u8) {
    match (slot, keyboard_over) {
        (Slot::Keyboard, Some(over)) => (over, 0),
        _ => (slot, 1),
    }
}

/// An Overlay layer surface's shell role, from `mx_shell_surface_manager_v1`.
pub(crate) fn role_slot(layer: &LayerSurface) -> Option<Slot> {
    if layer.layer() != Layer::Overlay {
        return None;
    }
    shell_role(layer).and_then(slot_of)
}

fn slot_of(role: ShellRole) -> Option<Slot> {
    match role {
        ShellRole::None => None,
        ShellRole::Prompt => Some(Slot::Prompt),
        ShellRole::Edge => Some(Slot::Edge),
        ShellRole::Bar => Some(Slot::Bar),
        ShellRole::Osd => Some(Slot::Osd),
        ShellRole::Panel => Some(Slot::Panel),
        ShellRole::Osk => Some(Slot::Keyboard),
        ShellRole::View => Some(Slot::View),
    }
}

/// Whether `layer` is a standalone on-screen keyboard's: no role, in the
/// `"osk"` namespace.
fn standalone_osk(layer: &LayerSurface) -> bool {
    layer.namespace() == "osk" && shell_role(layer).is_none()
}

/// A layer surface's [`role_slot`], else the keyboard's for a Top or Overlay
/// [`standalone_osk`] one, while no surface holds the osk role.
pub(crate) fn stack_slot(layer: &LayerSurface, osk_role_held: bool) -> Option<Slot> {
    role_slot(layer).or_else(|| {
        let fallback = matches!(layer.layer(), Layer::Top | Layer::Overlay)
            && standalone_osk(layer)
            && !osk_role_held;
        fallback.then_some(Slot::Keyboard)
    })
}

/// An output's shown surfaces, holding its layer map while in use.
pub struct StackingOrder<'a> {
    space: &'a Space<Window>,
    map: MutexGuard<'a, LayerMap>,
    origin: Point<i32, Logical>,
    visible: &'a HashSet<WlSurface>,
    mode: StackMode,
}

impl<'a> StackingOrder<'a> {
    pub fn new(
        space: &'a Space<Window>,
        output: &'a Output,
        visible: &'a HashSet<WlSurface>,
        mode: StackMode,
    ) -> Self {
        Self {
            space,
            map: layer_map_for_output(output),
            origin: space.output_geometry(output).unwrap_or_default().loc,
            visible,
            mode,
        }
    }

    /// Front to back, by [`Slot`]: prompts, their scrim, bars, OSDs, panels,
    /// edges, the keyboard, views, other Overlay layers, a fullscreen family,
    /// other Top layers, Bottom/Background popups, other windows,
    /// Bottom/Background surfaces; the keyboard moves directly above the role
    /// with the focus ([`order_key`]). Within a slot, newest first. Hidden
    /// layer surfaces are left out.
    pub fn iter(&self) -> impl Iterator<Item = Stacked<'_>> {
        let popups = WindowSurfaceType::POPUP | WindowSurfaceType::SUBSURFACE;
        let own = WindowSurfaceType::TOPLEVEL | WindowSurfaceType::SUBSURFACE;
        let mut layers = Vec::new();
        let mut active_scrim = None;
        let keyboard_over = self.mode.keyboard_over;
        // Hidden ones: not drawn, and no input reaches them.
        for surface in shown_layers(&self.map).rev() {
            let Some(geo) = self.map.layer_geometry(surface) else {
                continue;
            };
            let loc = geo.loc + self.origin;
            let mut push = |slot, kind| {
                let entry = StackEntry::Layer(surface, kind);
                layers.push((order_key(slot, keyboard_over), Stacked { entry, loc }));
            };
            match (
                surface.layer(),
                stack_slot(surface, self.mode.osk_role_held),
            ) {
                (_, Some(slot)) => {
                    if slot == Slot::Prompt
                        && active_scrim.is_none()
                        && has_buffer(surface.wl_surface())
                    {
                        active_scrim = scrim(surface);
                    }
                    push(slot, WindowSurfaceType::ALL);
                }
                (Layer::Overlay, None) => push(Slot::Overlay, WindowSurfaceType::ALL),
                (Layer::Top, None) => push(Slot::Top, WindowSurfaceType::ALL),
                (Layer::Bottom, None) => {
                    push(Slot::BottomPopups, popups);
                    push(Slot::Bottom, own);
                }
                (Layer::Background, None) => {
                    push(Slot::BackgroundPopups, popups);
                    push(Slot::Background, own);
                }
            }
        }
        if let Some(color) = active_scrim {
            layers.push((
                order_key(Slot::Scrim, keyboard_over),
                Stacked {
                    entry: StackEntry::Scrim(color),
                    loc: self.origin,
                },
            ));
        }
        layers.sort_by_key(|(key, _)| *key);
        let windows_slot = if self.mode.fullscreen {
            Slot::FullscreenWindows
        } else {
            Slot::Windows
        };
        let below = layers.split_off(layers.partition_point(|((slot, _), _)| *slot < windows_slot));
        layers
            .into_iter()
            .map(|(_, stacked)| stacked)
            .chain(self.windows())
            .chain(below.into_iter().map(|(_, stacked)| stacked))
    }

    /// The shown windows, topmost first.
    fn windows(&self) -> impl Iterator<Item = Stacked<'_>> {
        self.space.elements().rev().filter_map(move |window| {
            if !self.visible.contains(window.toplevel()?.wl_surface()) {
                return None;
            }
            let loc = self.space.element_location(window)? - window.geometry().loc;
            Some(Stacked {
                entry: StackEntry::Window(window),
                loc,
            })
        })
    }
}

impl Stacked<'_> {
    /// The surface of this entry under `pos`, and that surface's location.
    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        let local = pos - self.loc.to_f64();
        let hit = match self.entry {
            StackEntry::Layer(layer, kind) => layer_under(layer, local, kind),
            StackEntry::Scrim(_) => None,
            StackEntry::Window(window) => window.surface_under(local, WindowSurfaceType::ALL),
        };
        hit.map(|(surface, loc)| (surface, (loc + self.loc).to_f64()))
    }
}

/// The surface of `layer` under `local`, its main surface only within its
/// viewport-scaled rectangle and input region so click-through layers pass the point on.
fn layer_under(
    layer: &LayerSurface,
    local: Point<f64, Logical>,
    kind: WindowSurfaceType,
) -> Option<(WlSurface, Point<i32, Logical>)> {
    let main = layer.wl_surface();
    if let Some(hit) = layer.surface_under(local, kind).filter(|(s, _)| s != main) {
        return Some(hit);
    }
    let hits = kind.contains(WindowSurfaceType::TOPLEVEL)
        && layer.geometry().to_f64().contains(local)
        && with_states(main, |states| {
            let mut attributes = states.cached_state.get::<SurfaceAttributes>();
            let region = attributes.current().input_region.as_ref();
            region.is_none_or(|region| region.contains(local.to_i32_round()))
        });
    hits.then(|| (main.clone(), Point::default()))
}

/// Whether `surface` currently has a committed buffer (i.e. is mapped).
fn has_buffer(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}

/// The edge a layer's exclusive zone reserves from, matching Smithay's
/// `LayerMap::arrange`.
fn exclusive_edge(data: &LayerSurfaceCachedState) -> Option<Anchor> {
    data.exclusive_edge
        .or_else(|| match data.anchor.bits().count_ones() {
            1 => Some(data.anchor),
            3 => Some(match data.anchor.complement() {
                Anchor::TOP => Anchor::BOTTOM,
                Anchor::BOTTOM => Anchor::TOP,
                Anchor::LEFT => Anchor::RIGHT,
                Anchor::RIGHT => Anchor::LEFT,
                _ => unreachable!(),
            }),
            _ => None,
        })
}

/// Whether `data` actually reserves an exclusive zone against an edge.
fn reserves_edge(data: &LayerSurfaceCachedState) -> bool {
    matches!(data.exclusive_zone, ExclusiveZone::Exclusive(_)) && exclusive_edge(data).is_some()
}

/// Subtract `data`'s exclusive zone (if any) from `zone`, matching Smithay's
/// `LayerMap::arrange`.
fn subtract_exclusive_zone(
    zone: &mut Rectangle<Saturating<i32>, Logical>,
    data: &LayerSurfaceCachedState,
) {
    let ExclusiveZone::Exclusive(amount) = data.exclusive_zone else {
        return;
    };
    let amount = Saturating(amount as i32);
    match exclusive_edge(data) {
        Some(Anchor::TOP) => {
            let sum = amount + Saturating(data.margin.top);
            zone.loc.y += sum;
            zone.size.h -= sum;
        }
        Some(Anchor::BOTTOM) => {
            zone.size.h -= amount + Saturating(data.margin.bottom);
        }
        Some(Anchor::LEFT) => {
            let sum = amount + Saturating(data.margin.left);
            zone.loc.x += sum;
            zone.size.w -= sum;
        }
        Some(Anchor::RIGHT) => {
            zone.size.w -= amount + Saturating(data.margin.right);
        }
        _ => {}
    }
}

/// `output_size` minus every non-ignored exclusive layer's zone except
/// [`Slot::Keyboard`]'s.
fn non_exclusive_zone_without_osk(
    output_size: Size<i32, Logical>,
    map: &LayerMap,
    osk_held: bool,
) -> Rectangle<i32, Logical> {
    let mut zone: Rectangle<Saturating<i32>, Logical> = Rectangle::new(
        Point::new(Saturating(0), Saturating(0)),
        Size::new(Saturating(output_size.w), Saturating(output_size.h)),
    );
    for layer in map.layers() {
        if layer.exclusive_zone_ignored() || stack_slot(layer, osk_held) == Some(Slot::Keyboard) {
            continue;
        }
        subtract_exclusive_zone(&mut zone, &layer.cached_state());
    }
    Rectangle::new(
        Point::new(zone.loc.x.0, zone.loc.y.0),
        Size::new(zone.size.w.0.max(0), zone.size.h.0.max(0)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panel goes over edge regions, the keyboard and views, under OSDs
    /// and the bar, as the protocol orders the roles.
    #[test]
    fn a_panel_stacks_between_osds_and_the_keyboard() {
        let slot = |role| slot_of(role).unwrap();
        assert!(slot(ShellRole::Bar) < slot(ShellRole::Panel));
        assert!(slot(ShellRole::Osd) < slot(ShellRole::Panel));
        assert!(slot(ShellRole::Panel) < slot(ShellRole::Edge));
        assert!(slot(ShellRole::Edge) < slot(ShellRole::Osk));
        assert!(slot(ShellRole::Panel) < slot(ShellRole::View));
    }

    /// A scrim goes directly beneath prompts, over the bar and everything
    /// below it; a keyboard typing into a prompt stays over it.
    #[test]
    fn a_scrim_stacks_directly_beneath_prompts() {
        let slot = |role| slot_of(role).unwrap();
        assert!(slot(ShellRole::Prompt) < Slot::Scrim);
        assert!(Slot::Scrim < slot(ShellRole::Bar));
        assert!(Slot::Scrim < slot(ShellRole::Edge));
        let keyboard = order_key(Slot::Keyboard, Some(Slot::Prompt));
        assert!(keyboard < order_key(Slot::Scrim, Some(Slot::Prompt)));
    }

    /// The keyboard over a focused role goes directly in front of it, and
    /// stays behind every role in front of that one.
    #[test]
    fn the_keyboard_goes_directly_over_the_focused_role() {
        let key = |slot| order_key(slot, Some(Slot::Panel));
        let keyboard = key(Slot::Keyboard);
        assert!(keyboard < key(Slot::Panel));
        // Panels stack over edge regions, so the keyboard typing into a
        // panel does too, while bars and OSDs remain in front of it.
        assert!(keyboard < key(Slot::Edge));
        assert!(key(Slot::Bar) < keyboard);
        assert!(key(Slot::Osd) < keyboard);

        // Over a prompt, it goes over everything: a prompt takes the
        // gestures anyway.
        let over_prompt = order_key(Slot::Keyboard, Some(Slot::Prompt));
        assert!(over_prompt < order_key(Slot::Prompt, Some(Slot::Prompt)));
        assert!(over_prompt < order_key(Slot::Edge, Some(Slot::Prompt)));
    }

    #[test]
    fn without_a_focused_role_the_keyboard_keeps_its_slot() {
        let key = |slot| order_key(slot, None);
        assert!(key(Slot::Panel) < key(Slot::Keyboard));
        assert!(key(Slot::Keyboard) < key(Slot::View));
    }

    /// Exclusive-zone subtraction preserves top/bottom/side bars and margins,
    /// and clamps collapsed dimensions at zero.
    #[test]
    fn subtract_exclusive_zone_matches_layer_map_edges() {
        use smithay::wayland::shell::wlr_layer::Margins;

        let mut zone: Rectangle<Saturating<i32>, Logical> = Rectangle::new(
            Point::new(Saturating(0), Saturating(0)),
            Size::new(Saturating(540), Saturating(620)),
        );
        let top_bar = LayerSurfaceCachedState {
            anchor: Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            exclusive_zone: ExclusiveZone::Exclusive(36),
            ..Default::default()
        };
        let bottom_bar = LayerSurfaceCachedState {
            anchor: Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            exclusive_zone: ExclusiveZone::Exclusive(32),
            margin: Margins {
                bottom: 4,
                ..Default::default()
            },
            ..Default::default()
        };
        let all_sides = LayerSurfaceCachedState {
            anchor: Anchor::all(),
            exclusive_zone: ExclusiveZone::Exclusive(200),
            ..Default::default()
        };
        subtract_exclusive_zone(&mut zone, &top_bar);
        subtract_exclusive_zone(&mut zone, &bottom_bar);
        subtract_exclusive_zone(&mut zone, &all_sides);
        assert_eq!(zone.loc.y.0, 36);
        assert_eq!(zone.size.h.0, 620 - 36 - 36);
        assert_eq!(zone.size.w.0, 540);
        assert!(reserves_edge(&top_bar));
        assert!(!reserves_edge(&all_sides));
    }
}
