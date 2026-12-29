use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use smithay::backend::input::InputTime;
use smithay::backend::renderer::element::{
    RenderElementStates, default_primary_scanout_output_compare,
};
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::desktop::utils::{
    OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
    surface_primary_scanout_output, take_presentation_feedback_surface_tree,
    update_surface_primary_scanout_output, with_surfaces_surface_tree,
};
use smithay::desktop::{
    PopupKeyboardGrab, PopupManager, PopupPointerGrab, Space, Window, WindowSurfaceType,
    find_popup_root_surface, layer_map_for_output,
};
use smithay::input::keyboard::Keysym;
use smithay::input::pointer::{
    CursorImageAttributes, CursorImageStatus, MotionEvent, PointerHandle,
};
use smithay::input::{Seat, SeatState};
use smithay::output::Output;
use smithay::reexports::calloop::{
    EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction, generic::Generic,
};
use smithay::reexports::wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::backend::{
    ClientData, ClientId, DisconnectReason, ObjectId,
};
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle};
use smithay::utils::{Clock, Logical, Monotonic, Point, SERIAL_COUNTER, Serial, Size, Time};
use smithay::wayland::commit_timing::{
    CommitTimerBarrierStateUserData, CommitTimingManagerState, Timestamp,
};
use smithay::wayland::compositor::{
    CompositorClientState, CompositorHandler, CompositorState, SurfaceData, get_parent,
    send_surface_state, with_states,
};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::dmabuf::{DmabufGlobal, DmabufState};
use smithay::wayland::drm_syncobj::DrmSyncobjState;
use smithay::wayland::fifo::{FifoBarrierCachedState, FifoManagerState};
use smithay::wayland::fractional_scale::{FractionalScaleManagerState, with_fractional_scale};
use smithay::wayland::image_capture_source::{
    OutputCaptureSourceState, ToplevelCaptureSourceState,
};
use smithay::wayland::image_copy_capture::ImageCopyCaptureState;
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::presentation::{PresentationFeedbackCachedState, PresentationState, Refresh};
use smithay::wayland::session_lock::{LockSurface, SessionLocker};
use smithay::wayland::shell::wlr_layer::{KeyboardInteractivity, Layer, WlrLayerShellState};
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shell::xdg::decoration::XdgDecorationState;
use smithay::wayland::shm::ShmState;
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::viewporter::ViewporterState;

use smithay::wayland::foreign_toplevel_list::ForeignToplevelListState;
use smithay::wayland::idle_inhibit::IdleInhibitManagerState;
use smithay::wayland::idle_notify::IdleNotifierState;
use smithay::wayland::input_method::InputMethodManagerState;
use smithay::wayland::security_context::SecurityContextState;
use smithay::wayland::selection::data_device::DataDeviceState;
use smithay::wayland::selection::primary_selection::PrimarySelectionState;
use smithay::wayland::selection::wlr_data_control::DataControlState;
use smithay::wayland::session_lock::SessionLockManagerState;
use smithay::wayland::shell::xdg::dialog::XdgDialogState;
use smithay::wayland::text_input::TextInputManagerState;
use smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState;
use smithay::wayland::xdg_activation::XdgActivationState;
use smithay::wayland::xdg_foreign::XdgForeignState;
use smithay::wayland::xdg_toplevel_icon::XdgToplevelIconManager;

use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

use crate::backend::Backend;
use crate::config::Config;
use crate::handlers::accelerators::KeyboardGrabState;
use crate::handlers::foreign_toplevel::ForeignToplevelManagerState;
use crate::handlers::image_copy_capture::CaptureSession;
use crate::handlers::output_power::OutputPowerManagerState;
use crate::handlers::shell_surface::{osk_role_held, shown_layers};
use crate::handlers::thumbnail_view::ThumbnailViewState;
use crate::protocols::shell_surface::mx_shell_surface_v1::MxShellSurfaceV1;

/// How a toplevel is arranged right now.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum WindowMode {
    /// Fills the work zone (default; re-applied on zone changes).
    Maximized,
    /// Dialogs: never sized or maximized, kept centered over their parent.
    Floating,
    /// Fullscreen request honored: rendered above the top layer.
    Fullscreen,
}

/// A toplevel's mapping state, keyed in `State::toplevels` by its `wl_surface`.
pub struct WindowState {
    pub window: Window,
    pub mode: WindowMode,
    /// The output the window is laid out on, set when it maps.
    pub output: Option<Output>,
    /// The xdg-dialog modal hint, cached so input handling needn't lock
    /// surface data on every click.
    pub modal: bool,
    /// Size at the last layout.
    pub layout_size: Size<i32, Logical>,
    /// The activation token the toplevel last asked to be activated with.
    pub activated_with: Option<ActivatedWith>,
    /// The client made its initial commit, since the role was created or
    /// the surface last unmapped (when xdg-shell has it commit again).
    pub initial_commit: bool,
}

/// An `xdg_activation_v1` token a toplevel asked to be activated with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivatedWith {
    pub token: String,
    /// The client that got the token.
    pub client: ClientId,
}

/// The icon surface a client sets for an active drag-and-drop, drawn next to
/// the cursor while the grab is running.
#[derive(Debug)]
pub struct DndIcon {
    pub surface: WlSurface,
    pub offset: Point<i32, Logical>,
}

/// Whether this output has queued or presented a lock frame for the current lock.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum LockFrame {
    #[default]
    None,
    Queued,
    Presented,
}

/// Session lock lifecycle. `is_locked()` is true for both `Locking` and `Locked`.
#[derive(Default)]
pub enum LockPhase {
    #[default]
    Unlocked,
    Locking(SessionLocker),
    /// Locked by this lock object's client.
    Locked(ExtSessionLockV1),
}

impl LockPhase {
    pub fn is_locked(&self) -> bool {
        !matches!(self, Self::Unlocked)
    }

    /// Locked by a client still alive. One that died leaves the session
    /// locked, for a new client to take over.
    pub fn is_held(&self) -> bool {
        match self {
            Self::Unlocked => false,
            Self::Locking(locker) => locker.ext_session_lock().is_alive(),
            Self::Locked(lock) => lock.is_alive(),
        }
    }
}

fn output_lock_frame(output: &Output) -> LockFrame {
    output
        .user_data()
        .insert_if_missing(Cell::<LockFrame>::default);
    output.user_data().get::<Cell<LockFrame>>().unwrap().get()
}

fn set_output_lock_frame(output: &Output, frame: LockFrame) {
    output
        .user_data()
        .insert_if_missing(Cell::<LockFrame>::default);
    output
        .user_data()
        .get::<Cell<LockFrame>>()
        .unwrap()
        .set(frame);
}

pub struct State<BackendData: Backend + 'static> {
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,

    pub space: Space<Window>,
    pub loop_handle: LoopHandle<'static, Self>,
    pub loop_signal: LoopSignal,

    /// All xdg toplevels ever created, keyed by `wl_surface`, whether or not
    /// mapped into `space` yet (mapping happens on the first commit). Dead
    /// entries are pruned by `cleanup_toplevels`.
    pub toplevels: HashMap<WlSurface, WindowState>,

    // Smithay State
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub layer_shell_state: WlrLayerShellState,
    pub shm_state: ShmState,
    pub seat_state: SeatState<State<BackendData>>,
    pub popups: PopupManager,
    pub xdg_activation_state: XdgActivationState,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub data_control_state: DataControlState,
    pub xdg_foreign_state: XdgForeignState,
    pub session_lock_state: SessionLockManagerState,
    pub foreign_toplevel: ForeignToplevelManagerState,
    pub foreign_toplevel_list: ForeignToplevelListState,
    pub idle_notifier_state: IdleNotifierState<State<BackendData>>,
    /// Inhibitor count per surface.
    pub idle_inhibitors: HashMap<WlSurface, usize>,
    pub output_power: OutputPowerManagerState,

    /// Screen capture (ext-image-capture-source, ext-image-copy-capture).
    pub output_capture_source_state: OutputCaptureSourceState,
    pub toplevel_capture_source_state: ToplevelCaptureSourceState,
    pub image_copy_capture_state: ImageCopyCaptureState,
    /// Live capture sessions and their in-flight frames.
    pub capture_sessions: Vec<CaptureSession>,
    /// `mx_thumbnail_view_v1` thumbnails drawn onto layer surfaces.
    pub thumbnail_view: ThumbnailViewState,
    /// `mx_accelerators_v1` grabs and their repeat.
    pub keyboard_grabs: KeyboardGrabState,

    pub seat: Seat<Self>,
    pub suppressed_keys: Vec<Keysym>,
    pub cursor_status: CursorImageStatus,
    pub clock: Clock<Monotonic>,
    pub pointer: PointerHandle<State<BackendData>>,
    pub cursor_position_hint: Option<(WlSurface, Point<f64, Logical>)>,

    /// The drag-and-drop icon, set on `dnd_requested` and cleared on drop.
    pub dnd_icon: Option<DndIcon>,

    // Rendering backend + dmabuf import. The dmabuf global is created lazily by
    // each backend once its renderer (and thus its format list) exists.
    pub backend_data: BackendData,
    pub config: Config,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: Option<DmabufGlobal>,
    pub drm_syncobj_state: Option<DrmSyncobjState>,
    pub lock_phase: LockPhase,
    pub lock_surfaces: Vec<LockSurface>,
    pub lock_surface_outputs: HashMap<ObjectId, Output>,
    /// The `OnDemand` layer surface last opened or clicked. `update_keyboard_focus`
    /// focuses it while it stays a mapped OnDemand layer, so launchers and
    /// panels take keyboard focus on open.
    pub layer_shell_on_demand_focus: Option<WlSurface>,
    /// The outputs showing home: their toplevels hidden, so what the shell
    /// shows below them is what shows (`mx_shell_surface_v1`).
    pub showing_home: HashSet<Output>,
    /// The shell surfaces that asked to show home, and their surfaces: told
    /// when their output starts or stops showing it.
    pub home_watchers: Vec<(MxShellSurfaceV1, WlSurface)>,
    /// The surface the last first touch went down on, and its serial: what
    /// the keyboard's and pointer's focus and last enter are to them.
    pub last_touch_down: Option<(WlSurface, Serial)>,
    /// The toplevel surface last focused; the fallback keyboard focus when no
    /// layer-shell surface holds it.
    pub active_window: Option<WlSurface>,
}

impl<BackendData: Backend + 'static> State<BackendData> {
    pub fn new(
        event_loop: &mut EventLoop<'static, Self>,
        display: Display<Self>,
        backend_data: BackendData,
    ) -> Self {
        let dh = display.handle();
        let clock = Clock::new();

        // The zwp_linux_dmabuf_v1 global is created lazily by each backend once
        // its renderer's format list is available. Dispatch is handled by the
        // blanket `delegate_dispatch2!`.
        let dmabuf_state = DmabufState::new();
        // `wp_commit_timing`: holds client commits until their requested time.
        CommitTimingManagerState::new::<Self>(&dh);
        // `wp_fifo`: holds commits until the previous frame was presented.
        FifoManagerState::new::<Self>(&dh);
        // `wp_presentation`: reports when a frame was actually presented.
        PresentationState::new::<Self>(&dh, clock.id() as u32);

        let seat_name = backend_data.seat_name();

        // Version 6 lets clients without fractional scale size their
        // buffers from `preferred_buffer_scale` (see `send_scale_transform`).
        let compositor_state = CompositorState::new_v6::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new_with_capabilities::<Self>(
            &dh,
            [
                xdg_toplevel::WmCapabilities::Maximize,
                xdg_toplevel::WmCapabilities::Fullscreen,
            ],
        );
        XdgDecorationState::new::<Self>(&dh);
        let layer_shell_state =
            WlrLayerShellState::new_with_filter::<Self, _>(&dh, client_is_unrestricted);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let space = Space::default();
        let popups = PopupManager::default();
        let mut seat_state = SeatState::new();
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&dh, seat_name);
        seat.add_keyboard(Default::default(), 500, 15).unwrap();
        let pointer = seat.add_pointer();

        ViewporterState::new::<Self>(&dh);
        FractionalScaleManagerState::new::<Self>(&dh);
        CursorShapeManagerState::new::<Self>(&dh);
        let mut xdg_toplevel_icon = XdgToplevelIconManager::new::<Self>(&dh);
        // Advertise two sizes; a scaled output picks the larger.
        xdg_toplevel_icon.add_icon_size(64);
        xdg_toplevel_icon.add_icon_size(128);
        TextInputManagerState::new::<Self>(&dh);
        InputMethodManagerState::new::<Self, _>(&dh, client_is_unrestricted);
        VirtualKeyboardManagerState::new::<Self, _>(&dh, client_is_unrestricted);
        let xdg_activation_state = XdgActivationState::new::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        let data_control_state = DataControlState::new::<Self, _>(
            &dh,
            Some(&primary_selection_state),
            client_is_unrestricted,
        );
        let xdg_foreign_state = XdgForeignState::new::<Self>(&dh);
        SinglePixelBufferState::new::<Self>(&dh);
        let session_lock_state =
            SessionLockManagerState::new::<Self, _>(&dh, client_is_unrestricted);
        let foreign_toplevel = ForeignToplevelManagerState::new::<Self>(&dh);
        let foreign_toplevel_list =
            ForeignToplevelListState::new_with_filter::<Self>(&dh, client_is_unrestricted);
        XdgDialogState::new::<Self>(&dh);
        let idle_notifier_state = IdleNotifierState::new(&dh, event_loop.handle());
        IdleInhibitManagerState::new::<Self>(&dh);
        crate::handlers::user_activity::init_user_activity::<Self>(&dh);
        let output_power = OutputPowerManagerState::new::<Self>(&dh);
        SecurityContextState::new::<Self, _>(&dh, client_is_unrestricted);
        let output_capture_source_state =
            OutputCaptureSourceState::new_with_filter::<Self, _>(&dh, client_is_unrestricted);
        let toplevel_capture_source_state =
            ToplevelCaptureSourceState::new_with_filter::<Self, _>(&dh, client_is_unrestricted);
        let image_copy_capture_state =
            ImageCopyCaptureState::new_with_filter::<Self, _>(&dh, client_is_unrestricted);
        let thumbnail_view = ThumbnailViewState::new::<Self>(&dh);
        let keyboard_grabs = KeyboardGrabState::new::<Self>(&dh);
        crate::handlers::shell_surface::init_shell_surface_manager::<Self>(&dh);

        let socket_name = Self::init_wayland_listener(display, event_loop);
        let loop_signal = event_loop.get_signal();
        let config = Config::new(&event_loop.handle());

        let mut state = Self {
            socket_name,
            config,
            xdg_activation_state,
            data_device_state,
            primary_selection_state,
            xdg_foreign_state,
            session_lock_state,
            foreign_toplevel,
            foreign_toplevel_list,
            idle_notifier_state,
            data_control_state,
            output_power,
            output_capture_source_state,
            toplevel_capture_source_state,
            image_copy_capture_state,
            capture_sessions: Vec::new(),
            thumbnail_view,
            keyboard_grabs,
            idle_inhibitors: HashMap::new(),
            display_handle: dh,
            space,
            toplevels: HashMap::new(),
            loop_handle: event_loop.handle(),
            loop_signal,
            drm_syncobj_state: None,
            compositor_state,
            xdg_shell_state,
            layer_shell_state,
            shm_state,
            seat_state,
            popups,
            seat,
            suppressed_keys: Vec::new(),
            cursor_status: CursorImageStatus::default_named(),
            pointer,
            cursor_position_hint: None,
            dnd_icon: None,
            clock,
            backend_data,
            dmabuf_state,
            dmabuf_global: None,
            lock_phase: LockPhase::Unlocked,
            lock_surfaces: Vec::new(),
            lock_surface_outputs: HashMap::new(),
            layer_shell_on_demand_focus: None,
            showing_home: HashSet::new(),
            home_watchers: Vec::new(),
            last_touch_down: None,
            active_window: None,
        };
        // From files, the settings open now.
        state.drain_config();
        state
    }

    fn init_wayland_listener(display: Display<Self>, event_loop: &mut EventLoop<Self>) -> OsString {
        let listening_socket = ListeningSocketSource::new_auto().unwrap();
        let socket_name = listening_socket.socket_name().to_os_string();

        let loop_handle = event_loop.handle();

        loop_handle
            .insert_source(listening_socket, move |client_stream, _, state| {
                state
                    .display_handle
                    .insert_client(client_stream, Arc::new(ClientState::default()))
                    .unwrap();
            })
            .expect("Failed to init the wayland event source.");

        loop_handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    unsafe {
                        display.get_mut().dispatch_clients(state).unwrap();
                    }
                    let _ = state.display_handle.flush_clients();
                    Ok(PostAction::Continue)
                },
            )
            .unwrap();

        socket_name
    }

    /// Refresh the space and input focus.
    /// Callers flush after any work that still queues client events.
    pub fn refresh_space(&mut self) {
        self.space.refresh();
        self.update_keyboard_focus();
        self.refresh_pointer_focus();
    }

    /// Re-target the pointer when what's under it changed while it stood still.
    pub fn refresh_pointer_focus(&mut self) {
        // A hidden cursor whose focus is already cleared has nothing to re-target.
        if !self.backend_data.pointer_visible() && self.pointer.current_focus().is_none() {
            return;
        }
        let pointer = self.pointer.clone();
        if pointer.is_grabbed() {
            return;
        }
        let location = pointer.current_location();
        // A hidden cursor points at nothing.
        let under = self
            .backend_data
            .pointer_visible()
            .then(|| self.pointer_under(location))
            .flatten();
        if under.as_ref().map(|(surface, _)| surface) == pointer.current_focus().as_ref() {
            return;
        }
        let event = MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time: InputTime::now(),
        };
        pointer.motion(self, under, &event);
        pointer.frame(self);
    }

    pub fn is_locked(&self) -> bool {
        self.lock_phase.is_locked()
    }

    /// Queue a redraw on every output; the backend skips ones already pending.
    pub fn schedule_render(&mut self) {
        for output in self.space.outputs() {
            self.backend_data.schedule_render(output);
        }
    }

    /// Queue a redraw of the outputs showing `layers`; every output if one of
    /// them is no longer in any layer map.
    pub fn schedule_render_for_layers(&mut self, layers: &[WlSurface]) {
        if layers.is_empty() {
            return;
        }
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let mut found = 0;
        for output in &outputs {
            let shows = {
                let map = layer_map_for_output(output);
                layers
                    .iter()
                    .filter(|layer| map.layers().any(|l| l.wl_surface() == *layer))
                    .count()
            };
            if shows > 0 {
                found += shows;
                self.backend_data.schedule_render(output);
            }
        }
        if found < layers.len() {
            self.schedule_render();
        }
    }

    /// Forget `surface` in the thumbnail state and redraw what that changes.
    pub fn forget_thumbnail_surface(&mut self, surface: &WlSurface) {
        let layers = self.thumbnail_view.forget_surface(surface);
        self.schedule_render_for_layers(&layers);
    }

    /// Send frame callbacks for a presented frame; `now` is its presentation time.
    pub fn send_frame_callbacks(&mut self, output: &Output, now: Duration) {
        if self.is_locked() {
            // Send frame callbacks only to live surfaces.
            for lock_surface in self.lock_surfaces.iter().filter(|s| s.alive()) {
                smithay::desktop::utils::send_frames_surface_tree(
                    lock_surface.wl_surface(),
                    output,
                    now,
                    Some(Duration::ZERO),
                    |_, _| Some(output.clone()),
                );
            }
            return;
        }
        let thumbnailed = self.thumbnailed_on(output);
        // Only presented surfaces are acked; hidden ones are suspended instead,
        // unless a thumbnail on this output shows them.
        for window in self.space.elements() {
            let shown = thumbnailed.contains(window.toplevel().unwrap().wl_surface());
            window.send_frame(output, now, None, |surface, data| {
                frame_output(surface_primary_scanout_output(surface, data), shown, output)
            });
        }
        // A hidden layer surface gets none: its callbacks wait for the frame
        // that shows it.
        for layer_surface in shown_layers(&layer_map_for_output(output)) {
            let edge = crate::layout::role_slot(layer_surface) == Some(crate::layout::Slot::Edge);
            layer_surface.send_frame(output, now, None, |surface, data| {
                frame_output(surface_primary_scanout_output(surface, data), edge, output)
            });
            // Edge surfaces are never drawn, so their content is never presented.
            if edge {
                layer_surface.with_surfaces(|_, states| {
                    let mut cached = states.cached_state.get::<PresentationFeedbackCachedState>();
                    for callback in cached.current().callbacks.drain(..) {
                        callback.discarded();
                    }
                });
            }
        }
    }

    /// The cursor's hotspot: the client surface's, or the origin for shapes.
    pub fn cursor_hotspot(&self) -> Point<i32, Logical> {
        let CursorImageStatus::Surface(surface) = &self.cursor_status else {
            return (0, 0).into();
        };
        with_states(surface, |states| {
            states
                .data_map
                .get::<Mutex<CursorImageAttributes>>()
                .unwrap()
                .lock()
                .unwrap()
                .hotspot
        })
    }

    /// Toplevels drawn through a thumbnail on one of `output`'s shown layer
    /// surfaces.
    pub fn thumbnailed_on(&self, output: &Output) -> HashSet<WlSurface> {
        shown_layers(&layer_map_for_output(output))
            .flat_map(|layer| {
                self.thumbnail_view
                    .for_layer(layer.wl_surface())
                    .map(|thumbnail| thumbnail.toplevel.clone())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Whether a thumbnail on a shown layer surface shows the toplevel
    /// `toplevel`.
    pub fn is_thumbnailed(&self, toplevel: &WlSurface) -> bool {
        self.space.outputs().any(|output| {
            shown_layers(&layer_map_for_output(output)).any(|layer| {
                self.thumbnail_view
                    .for_layer(layer.wl_surface())
                    .any(|thumbnail| thumbnail.toplevel == *toplevel)
            })
        })
    }

    /// Suspend mapped toplevels nothing shows, unless they are being recorded.
    /// Runs every event-loop iteration, so thumbnail changes are picked up too.
    pub fn update_suspended(&mut self) {
        let (visible, thumbnailed): (HashSet<WlSurface>, HashSet<WlSurface>) = if self.is_locked() {
            Default::default()
        } else {
            let outputs: Vec<Output> = self
                .space
                .outputs()
                .filter(|output| !self.output_power.is_off(output))
                .cloned()
                .collect();
            (
                outputs
                    .iter()
                    .flat_map(|output| self.visible_surfaces(output))
                    .collect(),
                outputs
                    .iter()
                    .flat_map(|output| self.thumbnailed_on(output))
                    .collect(),
            )
        };
        for (surface, window_state) in &self.toplevels {
            let Some(toplevel) = window_state.window.toplevel() else {
                continue;
            };
            // Unmapped windows still have to draw their first buffer.
            let suspend = self.is_mapped(surface)
                && should_suspend(
                    visible.contains(surface),
                    self.is_toplevel_recorded(surface),
                    thumbnailed.contains(surface),
                );
            let changed = toplevel.with_pending_state(|pending| {
                if pending.states.contains(xdg_toplevel::State::Suspended) == suspend {
                    return false;
                }
                if suspend {
                    pending.states.set(xdg_toplevel::State::Suspended);
                } else {
                    pending.states.unset(xdg_toplevel::State::Suspended);
                }
                true
            });
            if changed && toplevel.is_initial_configure_sent() {
                toplevel.send_pending_configure();
            }
        }
    }

    pub fn lock_frame_queued(&mut self, output: &Output) {
        if self.is_locked() {
            set_output_lock_frame(output, LockFrame::Queued);
        }
    }

    pub fn lock_frame_presented(&mut self, output: &Output) {
        if output_lock_frame(output) != LockFrame::Queued {
            return;
        }
        set_output_lock_frame(output, LockFrame::Presented);
        self.maybe_send_locked();
    }

    /// Send `locked` if every on output has already presented.
    pub fn maybe_send_locked(&mut self) {
        let LockPhase::Locking(_) = self.lock_phase else {
            return;
        };
        let done = self
            .space
            .outputs()
            .filter(|output| !self.output_power.is_off(output))
            .all(|output| output_lock_frame(output) == LockFrame::Presented);
        if done && let LockPhase::Locking(locker) = std::mem::take(&mut self.lock_phase) {
            let lock = locker.ext_session_lock().clone();
            locker.lock();
            self.lock_phase = LockPhase::Locked(lock);
        }
    }

    pub fn reset_lock_frames(&self) {
        for output in self.space.outputs() {
            set_output_lock_frame(output, LockFrame::None);
        }
    }

    /// Visit every surface the compositor knows about (windows, layers, cursor,
    /// DnD icon, and lock surfaces).
    fn for_each_surface(&self, mut f: impl FnMut(&WlSurface, &SurfaceData)) {
        for window in self.space.elements() {
            window.with_surfaces(&mut f);
        }
        for output in self.space.outputs() {
            for layer in layer_map_for_output(output).layers() {
                layer.with_surfaces(&mut f);
            }
        }
        if let CursorImageStatus::Surface(surface) = &self.cursor_status {
            with_surfaces_surface_tree(surface, &mut f);
        }
        if let Some(icon) = &self.dnd_icon {
            with_surfaces_surface_tree(&icon.surface, &mut f);
        }
        for lock_surface in &self.lock_surfaces {
            with_surfaces_surface_tree(lock_surface.wl_surface(), &mut f);
        }
    }

    /// Visit the surfaces on `output`: its windows, its layers, and lock
    /// surfaces while locked.
    fn for_each_surface_on(&self, output: &Output, mut f: impl FnMut(&WlSurface, &SurfaceData)) {
        for window in self.space.elements_for_output(output) {
            window.with_surfaces(&mut f);
        }
        for layer in layer_map_for_output(output).layers() {
            layer.with_surfaces(&mut f);
        }
        if self.is_locked() {
            for lock_surface in self.lock_surfaces.iter().filter(|s| s.alive()) {
                with_surfaces_surface_tree(lock_surface.wl_surface(), &mut f);
            }
        }
    }

    /// Wake the backend after `delay` to release commit-timing barriers that are due.
    pub fn wake_at(&mut self, deadline: Timestamp) {
        let now = self.clock.now();
        self.backend_data
            .arm_commit_timer(Time::elapsed(&now, deadline.into()));
    }

    /// Arm a wakeup at the earliest pending commit-timing deadline, if any.
    pub fn reschedule_commit_timer(&mut self) {
        if let Some(deadline) = self.next_commit_deadline() {
            self.wake_at(deadline);
        }
    }

    /// Signal per-surface barriers, then resume the clients they were holding back.
    /// `signal` returns whether the surface had a barrier worth reporting. When
    /// `output` is set, only that output's surfaces are visited.
    fn release_blockers(
        &mut self,
        output: Option<&Output>,
        mut signal: impl FnMut(&WlSurface, &SurfaceData) -> bool,
    ) {
        let mut clients: HashMap<ClientId, Client> = HashMap::new();
        {
            let mut visit = |surface: &WlSurface, states: &SurfaceData| {
                if signal(surface, states)
                    && let Some(client) = surface.client()
                {
                    clients.insert(client.id(), client);
                }
            };
            match output {
                Some(output) => self.for_each_surface_on(output, &mut visit),
                None => self.for_each_surface(&mut visit),
            }
        }
        let dh = self.display_handle.clone();
        for client in clients.into_values() {
            self.client_compositor_state(&client)
                .blocker_cleared(self, &dh);
        }
    }

    /// Release commit-timing barriers whose requested time has passed.
    pub fn release_commit_timers(&mut self, deadline: impl Into<Timestamp>) {
        let deadline = deadline.into();
        self.release_blockers(None, |_surface, states| match states
            .data_map
            .get::<CommitTimerBarrierStateUserData>(
        ) {
            Some(barrier) => barrier.lock().unwrap().signal_until(deadline),
            None => false,
        });
    }

    /// The earliest commit-timing deadline still pending across all surfaces.
    pub fn next_commit_deadline(&self) -> Option<Timestamp> {
        let mut earliest: Option<Timestamp> = None;
        {
            let mut visit = |_surface: &WlSurface, states: &SurfaceData| {
                if let Some(barrier) = states.data_map.get::<CommitTimerBarrierStateUserData>()
                    && let Some(deadline) = barrier.lock().unwrap().next_deadline()
                {
                    earliest = Some(earliest.map_or(deadline, |earliest| earliest.min(deadline)));
                }
            };
            self.for_each_surface(&mut visit);
        }
        earliest
    }

    /// Signal pending `wp_fifo` barriers for surfaces on `output`.
    pub fn release_fifo_barriers(&mut self, output: &Output) {
        self.release_blockers(Some(output), |_surface, states| {
            states
                .cached_state
                .get::<FifoBarrierCachedState>()
                .current()
                .barrier
                .take()
                .map(|barrier| barrier.signal())
                .is_some()
        });
    }

    /// Drain the `wp_presentation` feedback committed for the frame just rendered.
    pub fn take_presentation_feedback(
        &self,
        output: &Output,
        states: &RenderElementStates,
    ) -> OutputPresentationFeedback {
        let mut feedback = OutputPresentationFeedback::new(output);
        for window in self.space.elements_for_output(output) {
            window.take_presentation_feedback(
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| surface_presentation_feedback_flags_from_states(surface, None, states),
            );
        }
        for layer in layer_map_for_output(output).layers() {
            layer.take_presentation_feedback(
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| surface_presentation_feedback_flags_from_states(surface, None, states),
            );
        }
        for lock_surface in self.lock_surfaces.iter().filter(|s| s.alive()) {
            if self
                .lock_surface_outputs
                .get(&lock_surface.wl_surface().id())
                == Some(output)
            {
                take_presentation_feedback_surface_tree(
                    lock_surface.wl_surface(),
                    &mut feedback,
                    |_, _| Some(output.clone()),
                    |surface, _| {
                        surface_presentation_feedback_flags_from_states(surface, None, states)
                    },
                );
            }
        }
        feedback
    }

    /// Report a presented frame to its clients, at the real vblank time.
    pub fn send_presentation_feedback(
        &self,
        output: &Output,
        mut feedback: OutputPresentationFeedback,
        vblank: Option<Time<Monotonic>>,
        now: Time<Monotonic>,
        seq: u64,
    ) {
        let (presented, flags) = match vblank {
            Some(vblank) => (
                vblank,
                wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwClock
                    | wp_presentation_feedback::Kind::HwCompletion,
            ),
            None => (now, wp_presentation_feedback::Kind::Vsync),
        };
        let refresh = crate::backend::output_refresh(output);
        feedback.presented(
            presented,
            refresh.map(Refresh::fixed).unwrap_or(Refresh::Unknown),
            seq,
            flags,
        );
    }

    /// Record the output each surface was presented on from the last render
    /// report; surfaces not presented (hidden windows) lose their record.
    pub fn update_surface_scanout(&mut self, output: &Output, states: &RenderElementStates) {
        for window in self.space.elements() {
            window.with_surfaces(|surface, data| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    data,
                    None,
                    states,
                    default_primary_scanout_output_compare,
                );
            });
        }
        for layer_surface in layer_map_for_output(output).layers() {
            layer_surface.with_surfaces(|surface, data| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    data,
                    None,
                    states,
                    default_primary_scanout_output_compare,
                );
            });
        }
        if let CursorImageStatus::Surface(surface) = &self.cursor_status {
            with_surfaces_surface_tree(surface, |surface, data| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    data,
                    None,
                    states,
                    default_primary_scanout_output_compare,
                );
            });
        }
        for lock_surface in self.lock_surfaces.iter().filter(|s| s.alive()) {
            with_surfaces_surface_tree(lock_surface.wl_surface(), |surface, data| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    data,
                    None,
                    states,
                    default_primary_scanout_output_compare,
                );
            });
        }
        if let Some(icon) = &self.dnd_icon {
            with_surfaces_surface_tree(&icon.surface, |surface, data| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    data,
                    None,
                    states,
                    default_primary_scanout_output_compare,
                );
            });
        }
        self.update_idle_inhibit();
    }

    /// The output `surface` shows on, through subsurfaces and popups: its
    /// window's, lock surface's or layer surface's.
    pub fn output_for_surface(&self, surface: &WlSurface) -> Option<Output> {
        let root = root_surface(surface);
        let root = (self.popups.find_popup(&root))
            .and_then(|popup| find_popup_root_surface(&popup).ok())
            .unwrap_or(root);
        if self.toplevels.contains_key(&root) {
            return self.output_of(&root);
        }
        if let Some(output) = self.lock_surface_outputs.get(&root.id()) {
            return Some(output.clone());
        }
        self.space
            .outputs()
            .find(|o| {
                layer_map_for_output(o)
                    .layer_for_surface(&root, WindowSurfaceType::TOPLEVEL)
                    .is_some()
            })
            .cloned()
    }

    /// Tell `surface` and its subsurfaces the scale and transform of `output`.
    pub fn send_scale_transform_to(&self, surface: &WlSurface, output: &Output) {
        with_surfaces_surface_tree(surface, |s, data| send_scale_transform(s, data, output));
    }

    /// [`Self::send_scale_transform_to`] the output `surface` shows on, for
    /// a caller that doesn't know it (a new subsurface, a popup).
    pub fn send_scale_transform_to_its_output(&self, surface: &WlSurface) {
        if let Some(output) = self.output_for_surface(surface) {
            self.send_scale_transform_to(surface, &output);
        }
    }

    /// Tell everything on `output` its new scale and transform.
    pub fn send_scale_transform_on(&self, output: &Output) {
        self.for_each_surface_on(output, |s, data| send_scale_transform(s, data, output));
    }

    /// The toplevel a surface belongs to, through subsurfaces and popups.
    pub fn toplevel_of(&self, surface: &WlSurface) -> Option<WlSurface> {
        let root = root_surface(surface);
        if self.toplevels.contains_key(&root) {
            return Some(root);
        }
        find_popup_root_surface(&self.popups.find_popup(&root)?).ok()
    }

    /// Whether `surface` belongs to a mapped window that no output draws,
    /// neither as a window nor through a thumbnail.
    pub fn in_hidden_window(&self, surface: &WlSurface) -> bool {
        let Some(toplevel) = self.toplevel_of(surface) else {
            return false;
        };
        self.is_mapped(&toplevel)
            && is_hidden(
                self.space
                    .outputs()
                    .any(|output| self.visible_surfaces(output).contains(&toplevel)),
                self.is_thumbnailed(&toplevel),
            )
    }

    /// Recompute keyboard focus from the layer-shell priority list and apply it
    /// if it changed. Called each frame from the backends' idle callbacks.
    pub fn update_keyboard_focus(&mut self) {
        if self.is_locked() {
            return;
        }
        let keyboard = self.seat.get_keyboard().unwrap();
        let focus = self.compute_keyboard_focus();
        let current = keyboard.current_focus();
        if current.as_ref() == focus.as_ref() {
            return;
        }
        let was_toplevel = current
            .as_ref()
            .is_some_and(|s| self.is_toplevel_surface(s));
        let serial = SERIAL_COUNTER.next_serial();
        // A popup's grab keeps the keyboard only while its window would have
        // it. Focus going anywhere else (a layer, another window) ends the
        // grab's keyboard and pointer sides and leaves the popups
        // open; its touch side stays, so a tap on another app still closes
        // them. Other grabs (a drag) are left alone.
        let popup_window = current
            .and_then(|surface| self.popups.find_popup(&surface))
            .and_then(|popup| find_popup_root_surface(&popup).ok());
        if popup_window.is_some() && popup_window != focus {
            if keyboard.with_grab(|_, grab| grab.is::<PopupKeyboardGrab<Self>>()) == Some(true) {
                keyboard.unset_grab(self);
            }
            let pointer = self.seat.get_pointer().unwrap();
            if pointer.with_grab(|_, grab| grab.is::<PopupPointerGrab<Self>>()) == Some(true) {
                pointer.unset_grab(self, serial, InputTime::now());
            }
        }
        // Otherwise a grab decides: a popup grab ignores the change while
        // its popups are open, and once they are gone takes it and ends.
        // Asking every frame matters: a grab whose popups closed would hold
        // the keyboard until the next key press, which a handheld may never
        // send.
        keyboard.set_focus(self, focus, serial);
        let is_toplevel = keyboard
            .current_focus()
            .as_ref()
            .is_some_and(|s| self.is_toplevel_surface(s));
        if was_toplevel != is_toplevel {
            self.reflow_for_osk();
        }
        // Focus moving onto or off a shell role above `Osk` changes
        // `StackMode::keyboard_over`, reordering the keyboard without a commit.
        self.schedule_render();
    }

    /// Reflow outputs whose on-screen keyboard currently reserves a zone,
    /// after keyboard focus moved onto or off a toplevel.
    pub(crate) fn reflow_for_osk(&mut self) {
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in outputs {
            if self.output_has_osk_zone(&output) {
                self.apply_layout(&output);
            }
        }
    }

    /// Whether `surface` is a toplevel or a popup belonging to one.
    pub(crate) fn is_toplevel_surface(&self, surface: &WlSurface) -> bool {
        if self.toplevels.contains_key(surface) {
            return true;
        }
        self.popups
            .find_popup(surface)
            .and_then(|popup| find_popup_root_surface(&popup).ok())
            .is_some_and(|root| self.toplevels.contains_key(&root))
    }

    /// The keyboard focus target: the top-most `Exclusive` layer (Overlay/Top),
    /// else the opened/clicked `OnDemand` layer, else the active window,
    /// unless its output shows home, else home.
    fn compute_keyboard_focus(&self) -> Option<WlSurface> {
        for kind in [Layer::Overlay, Layer::Top] {
            if let Some(surface) = self.topmost_exclusive_layer(kind) {
                return Some(surface);
            }
        }
        if let Some(surface) = self
            .layer_shell_on_demand_focus
            .clone()
            .filter(|s| self.is_mapped_on_demand_layer(s))
        {
            return Some(surface);
        }
        self.active_window
            .clone()
            .filter(|surface| surface.is_alive() && !self.under_home(surface))
            .or_else(|| self.shown_home())
    }

    /// The layer surface that shows home, on an output showing it, if it
    /// takes the keyboard `OnDemand`. Showing home is asking for it, so it
    /// needs no click.
    fn shown_home(&self) -> Option<WlSurface> {
        self.home_watchers
            .iter()
            .map(|(_, surface)| surface)
            .find(|surface| {
                self.is_mapped_on_demand_layer(surface)
                    && self.space.outputs().any(|output| {
                        self.showing_home.contains(output)
                            && layer_map_for_output(output)
                                .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                                .is_some()
                    })
            })
            .cloned()
    }

    /// The top-most mapped layer on `kind` with `Exclusive` keyboard
    /// interactivity: by shell role, then newest first.
    fn topmost_exclusive_layer(&self, kind: Layer) -> Option<WlSurface> {
        use crate::layout::{Slot, stack_slot};

        let osk_held = osk_role_held(&self.layer_shell_state);
        let plain = if kind == Layer::Overlay {
            Slot::Overlay
        } else {
            Slot::Top
        };
        self.space.outputs().find_map(|output| {
            shown_layers(&layer_map_for_output(output))
                .rev()
                .filter(|layer| {
                    layer.layer() == kind
                        && layer.cached_state().keyboard_interactivity
                            == KeyboardInteractivity::Exclusive
                })
                .min_by_key(|layer| stack_slot(layer, osk_held).unwrap_or(plain))
                .map(|layer| layer.wl_surface().clone())
        })
    }

    /// Whether `surface` is still a mapped, shown layer with `OnDemand`
    /// interactivity.
    fn is_mapped_on_demand_layer(&self, surface: &WlSurface) -> bool {
        if !surface.is_alive() {
            return false;
        }
        self.space.outputs().any(|output| {
            shown_layers(&layer_map_for_output(output)).any(|layer| {
                layer.wl_surface() == surface
                    && layer.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::OnDemand
            })
        })
    }

    /// Inhibit idle while a surface holding an inhibitor is on screen.
    pub fn update_idle_inhibit(&mut self) {
        let inhibited = self.idle_inhibitors.keys().any(|surface| {
            // Unmapped surfaces keep a stale scanout output.
            let mapped = with_renderer_surface_state(surface, |state| state.buffer().is_some())
                .unwrap_or(false);
            mapped
                && with_states(surface, |states| {
                    surface_primary_scanout_output(surface, states).is_some()
                })
        });
        self.idle_notifier_state.set_is_inhibited(inhibited);
    }
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    /// Connected through a security context (e.g. a Flatpak app).
    pub restricted: bool,
}

/// The root of `surface`'s subsurface tree.
pub fn root_surface(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    root
}

/// Whether `client` may see privileged globals (not sandboxed).
pub fn client_is_unrestricted(client: &Client) -> bool {
    client
        .get_data::<ClientState>()
        .is_some_and(|data| !data.restricted)
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

/// Whether a mapped toplevel gets xdg `Suspended`: nothing shows or records it.
fn should_suspend(visible: bool, recorded: bool, thumbnailed: bool) -> bool {
    !visible && !recorded && !thumbnailed
}

/// Tell `surface` the scale and transform of `output`: the exact scale through
/// fractional scale, the rounded-up one through `wl_surface`. Smithay sends
/// only what changed.
fn send_scale_transform(surface: &WlSurface, data: &SurfaceData, output: &Output) {
    let scale = output.current_scale();
    with_fractional_scale(data, |fractional_scale| {
        fractional_scale.set_preferred_scale(scale.fractional_scale());
    });
    send_surface_state(
        surface,
        data,
        scale.integer_scale(),
        output.current_transform(),
    );
}

/// Whether a mapped toplevel's commits can skip the output render.
fn is_hidden(visible: bool, thumbnailed: bool) -> bool {
    !visible && !thumbnailed
}

/// The output whose frames a surface follows: where it was presented, else
/// `output` when a thumbnail there shows it.
fn frame_output<O: Clone>(scanout: Option<O>, thumbnailed: bool, output: &O) -> Option<O> {
    scanout.or_else(|| thumbnailed.then(|| output.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnailed_window_is_not_suspended() {
        assert!(should_suspend(false, false, false));
        assert!(!should_suspend(false, false, true));
        assert!(!should_suspend(true, false, false));
        assert!(!should_suspend(false, true, false));
    }

    #[test]
    fn thumbnailed_commit_triggers_redraw() {
        assert!(is_hidden(false, false));
        assert!(!is_hidden(false, true));
        assert!(!is_hidden(true, false));
    }

    #[test]
    fn thumbnailed_window_gets_frame_callbacks() {
        assert_eq!(frame_output(None, true, &1), Some(1));
        assert_eq!(frame_output(None, false, &1), None);
        assert_eq!(frame_output(Some(1), false, &1), Some(1));
        // A window presented elsewhere keeps that output's pacing.
        assert_eq!(frame_output(Some(2), true, &1), Some(2));
    }
}
