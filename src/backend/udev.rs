use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use smithay::backend::allocator::format::FormatSet;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBuffer, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Allocator, Buffer, Fourcc, Modifier};
use smithay::backend::drm::compositor::FrameFlags;
use smithay::backend::drm::exporter::gbm::{GbmFramebufferExporter, NodeFilter};
use smithay::backend::drm::output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements};
use smithay::backend::drm::{
    DrmDevice, DrmDeviceFd, DrmEvent, DrmEventMetadata, DrmEventTime, DrmNode, NodeType,
};
use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
use smithay::backend::input::InputEvent;
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::renderer::ImportDma;
use smithay::backend::renderer::element::AsRenderElements;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::RenderElementStates;
use smithay::backend::renderer::element::utils::select_dmabuf_feedback;
use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::etna::{Core2d, EtnaRenderer, find_2d_device};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::{Event as SessionEvent, Session};
use smithay::wayland::drm_syncobj::{DrmSyncobjState, supports_syncobj_eventfd};
use smithay::backend::udev::{UdevBackend, UdevEvent, all_gpus, primary_gpu};
use smithay::input::pointer::CursorImageStatus;
use smithay::desktop::layer_map_for_output;
use smithay::desktop::utils::{
    OutputPresentationFeedback, send_dmabuf_feedback_surface_tree, surface_primary_scanout_output,
};
use smithay::output::{Mode as WlMode, Output, PhysicalProperties, Scale};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{EventLoop, LoopHandle, RegistrationToken};
use smithay::reexports::drm::control::{Device as ControlDevice, ModeTypeFlags, connector, crtc};
use smithay::reexports::input::AccelProfile;
use smithay::reexports::input::{DeviceCapability, Libinput};
use smithay::reexports::rustix::fs::{Mode, OFlags};
use smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;
use smithay::reexports::wayland_server::Display;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::backend::GlobalId;
use smithay::utils::{DeviceFd, IsAlive, Monotonic, Physical, Point, Time};
use smithay::wayland::compositor::SurfaceData;
use smithay::wayland::dmabuf::{DmabufFeedback, DmabufFeedbackBuilder};
use smithay_drm_extras::drm_scanner::{DrmScanEvent, DrmScanner};
use tracing::{error, info, warn};

use crate::backend::renderer::{RendererChoice, choose_renderer, renderer_selection_log};
use crate::backend::{Backend, CompRenderer, Wakeups, output_refresh};
use crate::drawing::{PointerElement, cached_pointer_buffer};
use crate::handlers::image_copy_capture::{OutputFrame, capture_output};
use crate::handlers::input_device::{Bus, InputDeviceInfo, InputDeviceKind};
use crate::render::{Element, OutputElements, output_elements};
use crate::state::State;

// Scanout framebuffer formats to try, most preferred first. 8-bit only keeps
// things simple and is universally supported.
const SUPPORTED_FORMATS: &[Fourcc] = &[Fourcc::Argb8888, Fourcc::Xrgb8888];

/// Concrete `DrmOutput` type: GBM allocator + framebuffer exporter, presentation
/// feedback as per-frame user data, backed by a `DrmDeviceFd`.
type GbmDrmOutput = DrmOutput<
    SwapchainAllocator,
    GbmFramebufferExporter<DrmDeviceFd>,
    OutputPresentationFeedback,
    DrmDeviceFd,
>;
type GbmDrmOutputManager = DrmOutputManager<
    SwapchainAllocator,
    GbmFramebufferExporter<DrmDeviceFd>,
    OutputPresentationFeedback,
    DrmDeviceFd,
>;

/// Modifiers to allocate an etna swapchain with: the explicit ones only. The
/// etna renderer cannot bind an implicit-modifier (`Invalid`) buffer, since its
/// layout is unknown. `DrmCompositor` asks for `[Invalid]` alone when the plane
/// lists no modifiers but the renderer has explicit LINEAR; ask for LINEAR then.
fn etna_swapchain_modifiers(modifiers: &[Modifier]) -> Vec<Modifier> {
    let explicit: Vec<Modifier> = modifiers
        .iter()
        .copied()
        .filter(|modifier| *modifier != Modifier::Invalid)
        .collect();
    if explicit.is_empty() && modifiers.contains(&Modifier::Invalid) {
        vec![Modifier::Linear]
    } else {
        explicit
    }
}

/// Swapchain allocator. For GLES it is exactly `GbmAllocator`. For etna it
/// only hands out buffers with an explicit modifier: when
/// `gbm_bo_create_with_modifiers2` fails, `GbmAllocator` falls back to the
/// flags-only path whose buffers report `Invalid`, which the etna renderer
/// refuses to bind (every frame would fail: a black screen). That fallback is
/// redone here with the LINEAR flag and kept only if GBM reports LINEAR.
#[derive(Debug, Clone)]
struct SwapchainAllocator {
    gbm: GbmAllocator<DrmDeviceFd>,
    flags: GbmBufferFlags,
    explicit_only: bool,
}

impl SwapchainAllocator {
    fn new(gbm: GbmDevice<DrmDeviceFd>, flags: GbmBufferFlags, explicit_only: bool) -> Self {
        Self {
            gbm: GbmAllocator::new(gbm, flags),
            flags,
            explicit_only,
        }
    }
}

impl Allocator for SwapchainAllocator {
    type Buffer = GbmBuffer;
    type Error = std::io::Error;

    fn create_buffer(
        &mut self,
        width: u32,
        height: u32,
        fourcc: Fourcc,
        modifiers: &[Modifier],
    ) -> Result<GbmBuffer, std::io::Error> {
        if !self.explicit_only {
            return self.gbm.create_buffer(width, height, fourcc, modifiers);
        }
        let modifiers = etna_swapchain_modifiers(modifiers);
        if modifiers.is_empty() {
            return Err(std::io::Error::other(
                "etna swapchain: no explicit modifier to allocate with",
            ));
        }
        let buffer = self.gbm.create_buffer(width, height, fourcc, &modifiers)?;
        if buffer.format().modifier != Modifier::Invalid {
            return Ok(buffer);
        }
        drop(buffer);
        if !modifiers.contains(&Modifier::Linear) {
            return Err(std::io::Error::other(
                "etna swapchain: gbm returned an implicit-modifier buffer",
            ));
        }
        let bo = self.gbm.as_mut().create_buffer_object::<()>(
            width,
            height,
            fourcc,
            self.flags | GbmBufferFlags::LINEAR,
        )?;
        let buffer = GbmBuffer::from_bo(bo, false);
        if buffer.format().modifier == Modifier::Linear {
            Ok(buffer)
        } else {
            Err(std::io::Error::other(format!(
                "etna swapchain: gbm LINEAR buffer reports modifier {:?}",
                buffer.format().modifier
            )))
        }
    }
}

/// Identifies which physical output a smithay `Output` belongs to, stored in the
/// output's user data.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct OutputKey {
    node: DrmNode,
    crtc: crtc::Handle,
}

/// Per-CRTC scanout state.
struct CrtcOutput {
    global: GlobalId,
    drm_output: GbmDrmOutput,
}

/// Per-DRM-device state.
struct DeviceData {
    drm_output_manager: GbmDrmOutputManager,
    drm_scanner: DrmScanner,
    surfaces: HashMap<crtc::Handle, CrtcOutput>,
    registration_token: RegistrationToken,
}

#[derive(Default)]
enum RepaintState {
    #[default]
    Idle,
    RenderQueued,
    AwaitingVblank {
        /// New damage arrived, or frame callbacks were skipped.
        render_again: bool,
    },
}

#[derive(Default)]
struct Repaint {
    state: RepaintState,
    /// The vblank frame callbacks were last sent for.
    acked_vblank: Option<Duration>,
    /// The last real vblank, to predict the next one.
    last_vblank: Option<Time<Monotonic>>,
    /// Pending paced redraw, if any.
    render_wake: Option<RegistrationToken>,
}

pub struct UdevData {
    login: LibSeatSession,
    loop_handle: LoopHandle<'static, State<UdevData>>,
    /// Shared renderer (GLES or etna), created on the first usable KMS card.
    renderer: Option<CompRenderer>,
    /// Renderer picked at the first renderer creation (`MECHANIX_RENDERER`).
    renderer_choice: Option<RendererChoice>,
    /// The etnaviv 2D node found then, kept until the etna renderer takes it.
    etna_device: Option<Core2d>,
    /// Card `renderer` was created on; its removal clears the renderer.
    renderer_node: Option<DrmNode>,
    devices: HashMap<DrmNode, DeviceData>,
    keyboards: Vec<smithay::reexports::input::Device>,
    /// Cursor shown: pointer activity shows it, touch hides it.
    cursor_visible: bool,
    /// Loaded xcursor theme used to pick the current cursor frame.
    pointer_image: crate::cursor::Cursor,
    /// Cache of imported cursor frames, keyed by the raw xcursor image.
    pointer_images: Vec<(xcursor::parser::Image, MemoryRenderBuffer)>,
    pointer_element: PointerElement,
    /// Per-output repaint state, keyed by (device, CRTC).
    repaints: HashMap<(DrmNode, crtc::Handle), Repaint>,
    /// Pending `wp_commit_timing` wakeups.
    wakeups: Wakeups<UdevData>,
    /// True while the session is paused; rendering is skipped.
    paused: bool,
    /// Render-device dmabuf feedback, for per-surface selection.
    render_dmabuf: Option<RenderDmabuf>,
    /// Per-CRTC scanout feedback, keyed by (device, CRTC).
    scanout_feedbacks: HashMap<(DrmNode, crtc::Handle), DmabufFeedback>,
    /// Per-output frame statistics; `None` unless `MECHANIX_FRAME_STATS=1` at startup.
    frame_stats: Option<HashMap<(DrmNode, crtc::Handle), crate::frame_stats::FrameStats>>,
}

impl UdevData {
    /// The stats for an output, created on first use. `None` when disabled.
    fn frame_stats_for(
        &mut self,
        key: (DrmNode, crtc::Handle),
        name: &str,
    ) -> Option<&mut crate::frame_stats::FrameStats> {
        let kind = self.renderer.as_ref()?.kind();
        let map = self.frame_stats.as_mut()?;
        let stats = map.entry(key).or_insert_with(|| {
            crate::frame_stats::FrameStats::new(name.to_owned(), kind, Instant::now())
        });
        // The renderer can change after the stats were created (a card going away).
        stats.set_kind(kind);
        Some(stats)
    }
}

struct RenderDmabuf {
    device: DrmNode,
    formats: FormatSet,
    feedback: DmabufFeedback,
}

impl Backend for UdevData {
    fn renderer(&mut self) -> &mut CompRenderer {
        self.renderer
            .as_mut()
            .expect("KMS renderer not initialized")
    }

    fn seat_name(&self) -> String {
        self.login.seat()
    }

    fn default_scale(&self, output: &Output) -> f64 {
        crate::backend::guess_default_scale(output)
    }

    fn reset_buffers(&mut self, output: &Output) {
        if let Some(id) = output.user_data().get::<OutputKey>()
            && let Some(device) = self.devices.get_mut(&id.node)
            && let Some(surface) = device.surfaces.get_mut(&id.crtc)
        {
            surface.drm_output.reset_buffers();
        }
    }

    fn change_vt(&mut self, vt: i32) {
        info!(to = vt, "Trying to switch vt");
        if let Err(err) = self.login.change_vt(vt) {
            error!(vt, "Error switching vt: {}", err);
        }
    }

    fn output_power_supported(&self, output: &Output) -> bool {
        output.user_data().get::<OutputKey>().is_some()
    }

    fn pointer_visible(&self) -> bool {
        self.cursor_visible
    }

    fn cursor_elements(
        &mut self,
        location: Point<i32, Physical>,
        scale: smithay::utils::Scale<f64>,
    ) -> Vec<Element> {
        if !self.pointer_visible() {
            return Vec::new();
        }
        let Some(renderer) = self.renderer.as_mut() else {
            return Vec::new();
        };
        self.pointer_element
            .render_elements(renderer, location, scale, 1.0)
    }

    fn scanout_dmabuf_feedback(&self, output: &Output) -> Option<DmabufFeedback> {
        let id = output.user_data().get::<OutputKey>()?;
        self.scanout_feedbacks.get(&(id.node, id.crtc)).cloned()
    }

    fn set_output_dpms(&mut self, output: &Output, on: bool) -> bool {
        let Some(id) = output.user_data().get::<OutputKey>().copied() else {
            return false;
        };
        let Some(surface) = self
            .devices
            .get_mut(&id.node)
            .and_then(|d| d.surfaces.get_mut(&id.crtc))
        else {
            return false;
        };
        if on {
            surface.drm_output.reset_buffers();
        } else {
            if let Err(err) = surface.drm_output.with_compositor(|c| c.clear()) {
                warn!("DPMS off failed on {}: {err}", output.name());
                return false;
            }
        }
        // Turning the CRTC off/on cancels any queued frame; nothing will vblank.
        let key = (id.node, id.crtc);
        if let Some(frame) = self.repaints.get_mut(&key) {
            frame.state = RepaintState::Idle;
        }
        true
    }

    fn prepare_resume(&mut self) {
        for (node, device) in &mut self.devices {
            if let Err(err) = device.drm_output_manager.lock().activate(false) {
                warn!("Failed to activate DRM device {node} after resume: {err}");
            }
        }
        for frame in self.repaints.values_mut() {
            frame.state = RepaintState::Idle;
        }
    }

    fn schedule_render(&mut self, output: &Output) {
        let Some(id) = output.user_data().get::<OutputKey>().copied() else {
            return;
        };
        let key = (id.node, id.crtc);
        let frame = self.repaints.entry(key).or_default();
        // A real render supersedes any pending paced redraw.
        let paced_redraw = if matches!(frame.state, RepaintState::Idle) {
            frame.render_wake.take()
        } else {
            None
        };
        if let Some(token) = paced_redraw {
            self.loop_handle.remove(token);
        }
        match &mut frame.state {
            state @ RepaintState::Idle => {
                *state = RepaintState::RenderQueued;
                let (node, crtc) = key;
                self.loop_handle.insert_idle(move |state| {
                    if let Some(frame) = state.backend_data.repaints.get_mut(&key) {
                        frame.state = RepaintState::Idle;
                    }
                    state.render_surface(node, crtc);
                });
            }
            RepaintState::AwaitingVblank { render_again } => {
                *render_again = true;
            }
            RepaintState::RenderQueued => {}
        }
    }

    fn arm_commit_timer(&mut self, delay: Duration) {
        self.wakeups.arm_commit(delay);
    }

    fn schedule_render_after(&mut self, output: &Output, delay: Duration) {
        let Some(id) = output.user_data().get::<OutputKey>().copied() else {
            return;
        };
        let key = (id.node, id.crtc);
        let frame = self.repaints.entry(key).or_default();
        if let Some(token) = frame.render_wake.take() {
            self.loop_handle.remove(token);
        }
        let token =
            self.loop_handle
                .insert_source(Timer::from_duration(delay), move |_, _, state| {
                    if let Some(frame) = state.backend_data.repaints.get_mut(&key) {
                        frame.render_wake = None;
                    }
                    if let Some(output) = state.output_for_crtc(id.node, id.crtc) {
                        state.backend_data.schedule_render(&output);
                    }
                    TimeoutAction::Drop
                });
        if let Ok(token) = token {
            frame.render_wake = Some(token);
        }
    }
}

impl UdevData {
    fn cancel_queued_frames(&mut self) {
        for device in self.devices.values_mut() {
            for surface in device.surfaces.values_mut() {
                if let Err(err) = surface.drm_output.with_compositor(|c| c.clear()) {
                    warn!("Cancelling queued frame failed: {err}");
                }
            }
        }
    }
}

/// `KEY_A` (`linux/input.h`): a device with it has typing keys, unlike
/// power, volume and lid "keyboards".
const KEY_A: u32 = 30;

/// The device as an external input device for `mx_input_device_manager_v1`,
/// if it is one: a keyboard with typing keys on USB or Bluetooth.
fn classify_input_device(device: &smithay::reexports::input::Device) -> Option<InputDeviceInfo> {
    if !device.has_capability(DeviceCapability::Keyboard)
        || device.keyboard_has_key(KEY_A) != Ok(true)
    {
        return None;
    }
    // libinput only reports the bus from 1.26 on; sysfs always does.
    let bus = read_bustype(device.sysname()).map_or(Bus::Unknown, Bus::from_kernel);
    if !bus.is_external() {
        return None;
    }
    // One physical device has several nodes (typing, media, system keys),
    // often more than one declaring typing keys: key them by the device.
    let key = physical_device(device.sysname())
        .map_or_else(|| device.sysname().to_owned(), |p| p.display().to_string());
    Some(InputDeviceInfo {
        key,
        kind: InputDeviceKind::Keyboard,
        name: device.name().into_owned(),
        usb_id: Some((device.id_vendor(), device.id_product())),
        bus,
    })
}

/// The sysfs path of the physical device the input device `sysname`
/// (`event5`) belongs to: the USB device for USB, whatever its interface;
/// otherwise the parent of the HID device (a Bluetooth connection).
fn physical_device(sysname: &str) -> Option<PathBuf> {
    let input =
        std::fs::canonicalize(Path::new("/sys/class/input").join(sysname).join("device")).ok()?;
    Some(physical_ancestor(&input, |p| p.join("idVendor").is_file())?.to_path_buf())
}

/// The first ancestor of `input` (`…/input/input7`) that `is_usb_device`,
/// else the parent of its HID device: `input`'s grandparent's parent.
fn physical_ancestor(input: &Path, is_usb_device: impl Fn(&Path) -> bool) -> Option<&Path> {
    input
        .ancestors()
        .find(|p| is_usb_device(p))
        .or_else(|| input.parent()?.parent()?.parent())
}

/// The kernel bus number of the input device `sysname` (`event5`).
fn read_bustype(sysname: &str) -> Option<u16> {
    let path = Path::new("/sys/class/input")
        .join(sysname)
        .join("device/id/bustype");
    parse_bustype(&std::fs::read_to_string(path).ok()?)
}

/// sysfs writes the bus as four hex digits and a newline: `0003`.
fn parse_bustype(s: &str) -> Option<u16> {
    u16::from_str_radix(s.trim(), 16).ok()
}

/// Put `WAYLAND_DISPLAY` in the systemd and D-Bus activation environments.
fn export_wayland_display() {
    let status = Command::new("dbus-update-activation-environment")
        .args(["--systemd", "WAYLAND_DISPLAY"])
        .status()
        .or_else(|_| {
            Command::new("systemctl")
                .args(["--user", "import-environment", "WAYLAND_DISPLAY"])
                .status()
        });
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => warn!("exporting WAYLAND_DISPLAY failed: {status}"),
        Err(err) => warn!("exporting WAYLAND_DISPLAY failed: {err}"),
    }
}

/// The first vblank after `now`, in whole refreshes from the last one.
fn next_vblank(last: Duration, refresh: Duration, now: Duration) -> Duration {
    let periods = now.saturating_sub(last).as_nanos() / refresh.as_nanos().max(1) + 1;
    last + refresh * periods as u32
}

/// KMS-capable = has modeset resources; render-only cards (etnaviv) don't.
fn is_kms_card(fd: &DrmDeviceFd) -> bool {
    fd.resource_handles().is_ok_and(|res| {
        !res.crtcs().is_empty() && !res.connectors().is_empty() && !res.encoders().is_empty()
    })
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut event_loop: EventLoop<'static, State<UdevData>> = EventLoop::try_new()?;
    crate::shutdown::stop_on_signals(&event_loop);
    let display: Display<State<UdevData>> = Display::new()?;

    // libseat's logind backend sets the session's type to this as it takes
    // control, so logind knows the session as a Wayland one however it was
    // started (greetd starts its greeter as `tty`). Its clients inherit it.
    // SAFETY: nothing else runs yet: no thread has been spawned to read the
    // environment concurrently.
    unsafe { std::env::set_var("XDG_SESSION_TYPE", "wayland") };
    let (session, notifier) = LibSeatSession::new()?;
    let udev_backend = UdevBackend::new(session.seat())?;

    let loop_handle = event_loop.handle();
    let udev_data = UdevData {
        login: session,
        loop_handle: loop_handle.clone(),
        renderer: None,
        renderer_choice: None,
        etna_device: None,
        renderer_node: None,
        devices: HashMap::new(),
        keyboards: Vec::new(),
        cursor_visible: false,
        pointer_image: crate::cursor::Cursor::load(),
        pointer_images: Vec::new(),
        pointer_element: PointerElement::default(),
        repaints: HashMap::new(),
        frame_stats: crate::frame_stats::enabled_from_env().then(HashMap::new),
        wakeups: Wakeups::new(loop_handle.clone()),
        paused: false,
        render_dmabuf: None,
        scanout_feedbacks: HashMap::new(),
    };

    let mut state = State::new(&mut event_loop, display, udev_data);

    // Children need the real socket name.
    // SAFETY: nothing else runs yet: no renderer, clients or other threads.
    unsafe { std::env::set_var("WAYLAND_DISPLAY", &state.socket_name) };

    // Initialize libinput backend
    let mut libinput_context = Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(
        state.backend_data.login.clone().into(),
    );
    libinput_context
        .udev_assign_seat(state.seat.name())
        .unwrap();
    let libinput_backend = LibinputInputBackend::new(libinput_context.clone());

    // Bind all our objects that get driven by the event loop
    event_loop
        .handle()
        .insert_source(libinput_backend, move |mut event, _, data| {
            if let InputEvent::DeviceAdded { device } = &mut event {
                if device.has_capability(DeviceCapability::Keyboard) {
                    if let Some(led_state) = data
                        .seat
                        .get_keyboard()
                        .map(|keyboard| keyboard.led_state())
                    {
                        device.led_update(led_state.into());
                    }
                    data.backend_data.keyboards.push(device.clone());
                }
                if let Some(info) = classify_input_device(device) {
                    data.input_device_node_added(device.sysname(), info);
                }
                if device.has_capability(DeviceCapability::Pointer) {
                    // Mice report raw 1:1 deltas by default; a high-DPI gaming
                    // mouse then outruns the screen in milliseconds. Adaptive
                    // acceleration (resolution-aware) keeps any pointer usable.
                    if device.config_accel_is_available() {
                        let _ = device.config_accel_set_profile(AccelProfile::Adaptive);
                        let _ = device.config_accel_set_speed(0.0);
                    }
                }
            } else if let InputEvent::DeviceRemoved { ref device } = event {
                data.input_device_node_removed(device.sysname());
                if device.has_capability(DeviceCapability::Keyboard) {
                    data.backend_data.keyboards.retain(|item| item != device);
                }
            }

            let cursor_visible = match event {
                InputEvent::PointerMotion { .. }
                | InputEvent::PointerMotionAbsolute { .. }
                | InputEvent::PointerButton { .. }
                | InputEvent::PointerAxis { .. } => Some(true),
                InputEvent::TouchDown { .. } => Some(false),
                _ => None,
            };
            if let Some(visible) = cursor_visible
                && visible != data.backend_data.cursor_visible
            {
                data.backend_data.cursor_visible = visible;
                // Re-target before delivering the event that unhid the cursor.
                if visible {
                    data.refresh_pointer_focus();
                }
                data.schedule_render();
            }

            data.process_input_event(event)
        })
        .unwrap();

    // Enumerate cards with smithay's discovery, preferring its primary GPU
    // (boot_vga, else a render node). The first KMS-capable card becomes primary.
    let seat = state.backend_data.login.seat();
    let mut candidates = all_gpus(&seat)?;
    if let Some(primary) = primary_gpu(&seat).ok().flatten() {
        candidates.sort_by_key(|path| path != &primary);
    }
    for path in candidates {
        let Ok(node) = DrmNode::from_path(&path) else {
            continue;
        };
        if let Err(err) = state.device_added(node, &path) {
            error!("Failed to add DRM device {}: {err}", path.display());
        }
    }
    if state.backend_data.renderer.is_none() {
        return Err("no KMS-capable DRM device found".into());
    }

    // Suspend libinput with the session, which owns the device fds.
    event_loop
        .handle()
        .insert_source(notifier, move |event, &mut (), state| match event {
            SessionEvent::PauseSession => {
                info!("session paused");
                libinput_context.suspend();
                state.backend_data.paused = true;
                state.backend_data.cancel_queued_frames();
                for device in state.backend_data.devices.values_mut() {
                    device.drm_output_manager.pause();
                }
                for frame in state.backend_data.repaints.values_mut() {
                    frame.state = RepaintState::default();
                }
            }
            SessionEvent::ActivateSession => {
                info!("session resumed");
                state.backend_data.paused = false;
                state.resume_drm_session();
                if let Err(err) = libinput_context.resume() {
                    warn!(?err, "Failed to resume libinput: input stays dead");
                }
            }
        })?;

    event_loop
        .handle()
        .insert_source(udev_backend, move |event, _, state| match event {
            UdevEvent::Added { device_id, path } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id)
                    && let Err(err) = state.device_added(node, &path)
                {
                    error!("Failed to add device {device_id}: {err}");
                }
            }
            UdevEvent::Changed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    state.device_changed(node);
                }
            }
            UdevEvent::Removed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    state.device_removed(node);
                }
            }
        })?;

    println!(
        "Compositor listening on Wayland socket: {:?}",
        state.socket_name
    );

    // As a systemd service, hand user services the socket before READY.
    if std::env::var_os("NOTIFY_SOCKET").is_some() {
        export_wayland_display();
    }
    // Readiness for systemd's Type=notify.
    if let Err(err) = sd_notify::notify(&[sd_notify::NotifyState::Ready]) {
        warn!("failed to signal readiness to systemd: {err}");
    }

    event_loop.run(None, &mut state, move |state| {
        state.refresh_space();
        state.foreign_toplevel_refresh();
        state.update_suspended();
        let _ = state.display_handle.flush_clients();
    })?;
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Stopping]);

    Ok(())
}

/// Create the GLES renderer on `node`'s GBM device; `None` (after a warning)
/// when EGL fails or is software.
fn create_gles_renderer(node: DrmNode, gbm: &GbmDevice<DrmDeviceFd>) -> Option<CompRenderer> {
    let egl_display = match unsafe { EGLDisplay::new(gbm.clone()) } {
        Ok(display) => display,
        Err(err) => {
            warn!("Ignoring {node}: EGL init failed: {err}");
            return None;
        }
    };
    let egl_device = EGLDevice::device_for_display(&egl_display).ok();
    // Emulators without host GL (e.g. QEMU virtio-gpu on macOS) only have llvmpipe; let them opt in.
    if egl_device
        .as_ref()
        .is_some_and(|device| device.is_software())
        && std::env::var_os("MECHANIX_ALLOW_SOFTWARE_EGL").is_none()
    {
        warn!("Ignoring {node}: software EGL renderer");
        return None;
    }
    let egl_context = match EGLContext::new(&egl_display) {
        Ok(context) => context,
        Err(err) => {
            warn!("Ignoring {node}: EGL context failed: {err}");
            return None;
        }
    };
    match unsafe { GlesRenderer::new(egl_context) } {
        Ok(renderer) => Some(CompRenderer::Gles(renderer)),
        Err(err) => {
            warn!("Ignoring {node}: renderer init failed: {err}");
            None
        }
    }
}

impl UdevData {
    /// Probe for an etnaviv 2D core and pick the renderer, once.
    fn renderer_choice(&mut self) -> RendererChoice {
        if let Some(choice) = self.renderer_choice {
            return choice;
        }
        let env = std::env::var_os("MECHANIX_RENDERER").map(|v| v.to_string_lossy().into_owned());
        let env = env.as_deref();
        let found = find_2d_device().unwrap_or_else(|err| {
            warn!("etnaviv 2D core probe failed: {err}");
            None
        });
        let model = found.as_ref().map(|c| c.model);
        let (choice, warning) = choose_renderer(env, model);
        if let Some(warning) = warning {
            warn!("{warning}");
        }
        info!("{}", renderer_selection_log(env, model));
        if choice == RendererChoice::Etna {
            self.etna_device = found;
        }
        self.renderer_choice = Some(choice);
        choice
    }

    /// The etna renderer, if it was chosen and initialises; `None` means GLES.
    fn create_etna_renderer(&mut self) -> Option<CompRenderer> {
        if self.renderer_choice() != RendererChoice::Etna {
            return None;
        }
        // Taken by an earlier etna renderer whose card went away: find it again.
        let device = match self.etna_device.take() {
            Some(device) => Some(device),
            None => find_2d_device().unwrap_or_else(|err| {
                warn!("etnaviv 2D core probe failed: {err}");
                None
            }),
        };
        let Some(Core2d { fd, path, .. }) = device else {
            warn!("etnaviv 2D core gone: using gles");
            self.renderer_choice = Some(RendererChoice::Gles);
            return None;
        };
        match EtnaRenderer::new(fd) {
            Ok(renderer) => {
                info!("etna renderer up on {}", path.display());
                Some(CompRenderer::Etna(renderer))
            }
            Err(err) => {
                warn!(
                    "etna renderer init failed on {}: {err}: using gles",
                    path.display()
                );
                self.renderer_choice = Some(RendererChoice::Gles);
                None
            }
        }
    }
}

impl State<UdevData> {
    fn device_added(
        &mut self,
        node: DrmNode,
        path: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if node.ty() != NodeType::Primary {
            return Ok(());
        }
        if self.backend_data.devices.contains_key(&node) {
            return Ok(());
        }

        let fd = self.backend_data.login.open(
            path,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
        )?;
        let fd = DrmDeviceFd::new(DeviceFd::from(fd));
        if !is_kms_card(&fd) {
            info!("Ignoring {node}: not a KMS device");
            return Ok(());
        }

        let (drm, drm_notifier) = DrmDevice::new(fd.clone(), true)?;
        let gbm = GbmDevice::new(fd)?;

        // Build the shared renderer on the first usable card: etna if chosen
        // and it initialises, else GLES. If EGL fails or is software, skip this
        // card so a later KMS card can take over.
        let render_formats = if let Some(renderer) = self.backend_data.renderer.as_mut() {
            renderer.render_formats()
        } else {
            let renderer = match self.backend_data.create_etna_renderer() {
                Some(renderer) => renderer,
                None => match create_gles_renderer(node, &gbm) {
                    Some(renderer) => {
                        info!("gles renderer up");
                        renderer
                    }
                    None => return Ok(()),
                },
            };
            let render_formats = renderer.render_formats();

            if self.dmabuf_global.is_none() {
                // Import on the renderer's render node (kmsro: not the display card).
                let import_node = renderer
                    .render_node()
                    .or_else(|| node.node_with_type(NodeType::Render).and_then(|r| r.ok()))
                    .unwrap_or(node);
                let dmabuf_formats = renderer.dmabuf_formats();
                let default_feedback =
                    DmabufFeedbackBuilder::new(import_node.dev_id(), dmabuf_formats.clone())
                        .build()
                        .unwrap();
                let global = self
                    .dmabuf_state
                    .create_global_with_default_feedback::<State<UdevData>>(
                        &self.display_handle,
                        &default_feedback,
                    );
                self.dmabuf_global = Some(global);
                self.backend_data.render_dmabuf = Some(RenderDmabuf {
                    device: import_node,
                    formats: dmabuf_formats,
                    feedback: default_feedback,
                });
                // Same card as KMS: reuse the session fd; render nodes are opened directly.
                let import_fd = if import_node == node {
                    Some(drm.device_fd().clone())
                } else {
                    import_node.dev_path().and_then(|path| {
                        smithay::reexports::rustix::fs::open(
                            &path,
                            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK,
                            Mode::empty(),
                        )
                        .ok()
                        .map(|fd| DrmDeviceFd::new(DeviceFd::from(fd)))
                    })
                };
                match import_fd.filter(supports_syncobj_eventfd) {
                    Some(fd) => {
                        self.drm_syncobj_state =
                            Some(DrmSyncobjState::new::<Self>(&self.display_handle, fd));
                    }
                    None => warn!("not advertising linux-drm-syncobj on {import_node}"),
                }
            }
            info!("Using {node} as the display device");
            self.backend_data.renderer = Some(renderer);
            self.backend_data.renderer_node = Some(node);
            render_formats
        };

        // Route vblank events for this device to frame_finish.
        let registration_token = self.backend_data.loop_handle.insert_source(
            drm_notifier,
            move |event, meta, state: &mut State<UdevData>| match event {
                DrmEvent::VBlank(crtc) => state.frame_finish(node, crtc, meta),
                DrmEvent::Error(err) => error!("DRM error: {err}"),
            },
        )?;

        let explicit_only = matches!(self.backend_data.renderer, Some(CompRenderer::Etna(_)));
        let allocator = SwapchainAllocator::new(
            gbm.clone(),
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
            explicit_only,
        );
        let exporter = GbmFramebufferExporter::new(gbm.clone(), NodeFilter::All);

        let drm_output_manager = GbmDrmOutputManager::new(
            drm,
            allocator,
            exporter,
            Some(gbm),
            SUPPORTED_FORMATS.iter().copied(),
            render_formats.iter().copied(),
        );

        self.backend_data.devices.insert(
            node,
            DeviceData {
                drm_output_manager,
                drm_scanner: DrmScanner::new(),
                surfaces: HashMap::new(),
                registration_token,
            },
        );

        self.device_changed(node);
        Ok(())
    }

    fn device_changed(&mut self, node: DrmNode) {
        let Some(device) = self.backend_data.devices.get_mut(&node) else {
            return;
        };

        let scan_result = match device
            .drm_scanner
            .scan_connectors(device.drm_output_manager.device())
        {
            Ok(result) => result,
            Err(err) => {
                warn!("Failed to scan connectors on {node}: {err}");
                return;
            }
        };

        for event in scan_result {
            match event {
                DrmScanEvent::Connected {
                    connector,
                    crtc: Some(crtc),
                } => self.connector_connected(node, connector, crtc),
                DrmScanEvent::Disconnected {
                    crtc: Some(crtc), ..
                } => self.connector_disconnected(node, crtc),
                _ => {}
            }
        }
    }

    fn connector_connected(
        &mut self,
        node: DrmNode,
        connector: connector::Info,
        crtc: crtc::Handle,
    ) {
        let mode_id = connector
            .modes()
            .iter()
            .position(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
            .unwrap_or(0);
        let Some(&drm_mode) = connector.modes().get(mode_id) else {
            warn!("Connector has no modes");
            return;
        };
        let wl_mode = WlMode::from(drm_mode);

        let output_name = format!(
            "{}-{}",
            connector.interface().as_str(),
            connector.interface_id()
        );
        let (phys_w, phys_h) = connector.size().unwrap_or((0, 0));
        let output = Output::new(
            output_name,
            PhysicalProperties {
                size: (phys_w as i32, phys_h as i32).into(),
                subpixel: connector.subpixel().into(),
                make: "Unknown".into(),
                model: "Unknown".into(),
                serial_number: "Unknown".into(),
            },
        );
        output.set_preferred(wl_mode);
        let scale = self.output_scale(&output);
        // Extend: place each output to the right of the existing ones.
        let x = self
            .space
            .outputs()
            .map(|output| self.space.output_geometry(output).unwrap().size.w)
            .sum::<i32>();
        let position = (x, 0).into();
        output.change_current_state(
            Some(wl_mode),
            Some(self.output_transform()),
            Some(Scale::Fractional(scale)),
            Some(position),
        );
        output
            .user_data()
            .insert_if_missing(|| OutputKey { node, crtc });

        let Some(device) = self.backend_data.devices.get_mut(&node) else {
            return;
        };
        let Some(renderer) = self.backend_data.renderer.as_mut() else {
            return;
        };
        let global = output.create_global::<State<UdevData>>(&self.display_handle);
        self.space.map_output(&output, position);

        let drm_output = match device
            .drm_output_manager
            .lock()
            .initialize_output::<CompRenderer, Element>(
                crtc,
                drm_mode,
                &[connector.handle()],
                &output,
                None,
                renderer,
                &DrmOutputRenderElements::default(),
            ) {
            Ok(drm_output) => drm_output,
            Err(err) => {
                warn!("Failed to initialize DRM output: {err}");
                self.display_handle.remove_global::<State<UdevData>>(global);
                self.space.unmap_output(&output);
                return;
            }
        };

        if let Some(render) = &self.backend_data.render_dmabuf
            && let Ok(planes) = device.drm_output_manager.device().planes(&crtc)
        {
            let plane_formats: FormatSet = planes
                .primary
                .iter()
                .chain(planes.overlay.iter())
                .flat_map(|plane| plane.formats.iter())
                .copied()
                .collect();
            let scanout_formats: FormatSet = plane_formats
                .intersection(&render.formats)
                .copied()
                .collect();
            if let Ok(feedback) =
                DmabufFeedbackBuilder::new(render.device.dev_id(), render.formats.clone())
                    .add_preference_tranche(
                        device.drm_output_manager.device().device_id(),
                        TrancheFlags::Scanout,
                        scanout_formats,
                        4u32..=6,
                    )
                    .build()
            {
                self.backend_data
                    .scanout_feedbacks
                    .insert((node, crtc), feedback);
            }
        }

        device
            .surfaces
            .insert(crtc, CrtcOutput { global, drm_output });

        // Kick off the first render.
        self.backend_data.schedule_render(&output);
    }

    fn connector_disconnected(&mut self, node: DrmNode, crtc: crtc::Handle) {
        if let Some(frame) = self.backend_data.repaints.remove(&(node, crtc))
            && let Some(token) = frame.render_wake
        {
            self.backend_data.loop_handle.remove(token);
        }
        self.backend_data.scanout_feedbacks.remove(&(node, crtc));
        let Some(device) = self.backend_data.devices.get_mut(&node) else {
            return;
        };
        let Some(surface) = device.surfaces.remove(&crtc) else {
            return;
        };
        self.display_handle
            .remove_global::<State<UdevData>>(surface.global);
        if let Some(output) = self.output_for_crtc(node, crtc) {
            self.stop_captures_for_output(&output);
            self.release_fifo_barriers(&output);
            self.output_power.output_removed(&output);
            self.showing_home.remove(&output);
            // Its layer surfaces won't be shown again; their clients make new ones.
            for layer in layer_map_for_output(&output).layers() {
                layer.layer_surface().send_close();
            }
            self.space.unmap_output(&output);
            self.maybe_send_locked();
        }
    }

    fn device_removed(&mut self, node: DrmNode) {
        let crtcs: Vec<crtc::Handle> = match self.backend_data.devices.get(&node) {
            Some(device) => device.surfaces.keys().copied().collect(),
            None => return,
        };
        for crtc in crtcs {
            self.connector_disconnected(node, crtc);
        }
        if let Some(device) = self.backend_data.devices.remove(&node) {
            self.backend_data
                .loop_handle
                .remove(device.registration_token);
        }
        // The renderer's EGL device is gone; drop it so a later KMS card recreates it.
        if self.backend_data.renderer_node == Some(node) {
            info!("Renderer card {node} removed");
            self.backend_data.renderer = None;
            self.backend_data.renderer_node = None;
            self.backend_data.render_dmabuf = None;
            if let Some(global) = self.dmabuf_global.take() {
                self.dmabuf_state
                    .destroy_global::<State<UdevData>>(&self.display_handle, global);
            }
            if let Some(syncobj) = self.drm_syncobj_state.take() {
                self.display_handle
                    .remove_global::<State<UdevData>>(syncobj.into_global());
            }
        }
    }

    /// Render one CRTC: queue a pageflip on damage, deliver frame callbacks otherwise.
    fn render_surface(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let Some(output) = self.output_for_crtc(node, crtc) else {
            return;
        };

        if self.output_power.is_off(&output) {
            return;
        }
        if self.backend_data.paused {
            return;
        }

        let Some(refresh) = output_refresh(&output) else {
            return;
        };

        let visible = self.visible_surfaces(&output);
        let stack_mode = self.stack_mode(&output);
        let locked = self.is_locked();
        let now: Duration = self.clock.now().into();
        let presented = self
            .backend_data
            .repaints
            .get(&(node, crtc))
            .and_then(|frame| frame.last_vblank)
            .map_or(now, |last| next_vblank(last.into(), refresh, now));
        let cursor_hotspot = self.cursor_hotspot();
        let pointer_visible = self.backend_data.pointer_visible();

        let mut queued = false;
        let mut render_failed = false;
        let mut cursor_animated = false;
        let mut scanout_states: Option<RenderElementStates> = None;
        let stats_start = self.backend_data.frame_stats.is_some().then(Instant::now);
        {
            let Some(renderer) = self.backend_data.renderer.as_mut() else {
                return;
            };
            let Some(device) = self.backend_data.devices.get_mut(&node) else {
                return;
            };
            let Some(surface) = device.surfaces.get_mut(&crtc) else {
                return;
            };

            let (elements, clear_color) = {
                // Build the pointer cursor element (anvil-style), rendering it
                // above everything else when the pointer is over this output.
                let output_geometry = self.space.output_geometry(&output).unwrap();
                let scale = smithay::utils::Scale::from(output.current_scale().fractional_scale());
                let pointer_location = self.pointer.current_location();

                let mut custom_elements: Vec<Element> = Vec::new();
                if pointer_visible && output_geometry.to_f64().contains(pointer_location) {
                    let cursor_pos = pointer_location - output_geometry.loc.to_f64();

                    let cursor_scale =
                        output.current_scale().fractional_scale().round().max(1.0) as u32;
                    let frame = self
                        .backend_data
                        .pointer_image
                        .get_image(cursor_scale, self.clock.now().into());
                    let pointer_image = cached_pointer_buffer(
                        &mut self.backend_data.pointer_images,
                        frame,
                        cursor_scale as i32,
                    );
                    self.backend_data.pointer_element.set_buffer(pointer_image);
                    if matches!(&self.cursor_status, CursorImageStatus::Surface(s) if !s.is_alive())
                    {
                        self.cursor_status = CursorImageStatus::default_named();
                    }
                    self.backend_data
                        .pointer_element
                        .set_status(self.cursor_status.clone());
                    cursor_animated = matches!(self.cursor_status, CursorImageStatus::Named(_))
                        && self.backend_data.pointer_image.is_animated(cursor_scale);

                    custom_elements.extend(
                        self.backend_data.pointer_element.render_elements(
                            renderer,
                            (cursor_pos - cursor_hotspot.to_f64())
                                .to_physical(scale)
                                .to_i32_round(),
                            scale,
                            1.0,
                        ),
                    );

                    // Draw the dnd icon if applicable.
                    if let Some(icon) = self.dnd_icon.as_ref() {
                        let dnd_icon_pos = (cursor_pos + icon.offset.to_f64())
                            .to_physical(scale)
                            .to_i32_round();
                        if icon.surface.alive() {
                            custom_elements.extend(
                                render_elements_from_surface_tree::<
                                    CompRenderer,
                                    WaylandSurfaceRenderElement<CompRenderer>,
                                >(
                                    renderer,
                                    &icon.surface,
                                    dnd_icon_pos,
                                    scale,
                                    1.0,
                                    Kind::Unspecified,
                                )
                                .into_iter()
                                .map(OutputElements::Surface),
                            );
                        }
                    }
                }

                output_elements(
                    renderer,
                    &self.space,
                    &output,
                    locked,
                    &self.lock_surfaces,
                    &self.toplevels,
                    &visible,
                    stack_mode,
                    &self.thumbnail_view,
                    custom_elements,
                )
            };

            let result = match surface.drm_output.render_frame(
                renderer,
                &elements,
                clear_color,
                FrameFlags::DEFAULT,
            ) {
                Ok(result) => {
                    capture_output(
                        &mut self.capture_sessions,
                        renderer,
                        &self.loop_handle,
                        OutputFrame {
                            output: &output,
                            elements: &elements,
                            clear_color,
                            composited: Some(&result),
                            presented,
                        },
                    );
                    (!result.is_empty).then_some(result.states)
                }
                Err(err) => {
                    warn!("Rendering failed: {err}");
                    render_failed = true;
                    None
                }
            };

            if let Some(states) = result {
                scanout_states = Some(states);
            }
        }
        self.refresh_cursor_captures();

        if let Some(states) = scanout_states.take() {
            self.update_surface_scanout(&output, &states);
            self.send_dmabuf_feedback(&output, &states);
            let feedback = self.take_presentation_feedback(&output, &states);
            let queue_result = self
                .backend_data
                .devices
                .get_mut(&node)
                .and_then(|device| device.surfaces.get_mut(&crtc))
                .map(|surface| surface.drm_output.queue_frame(feedback));
            match queue_result {
                Some(Ok(())) => queued = true,
                Some(Err(err)) => {
                    warn!("Failed to queue frame: {err}");
                    render_failed = true;
                }
                None => return,
            }
        }

        if let Some(start) = stats_start {
            let cpu = start.elapsed();
            let damaged = queued;
            if let Some(stats) = self
                .backend_data
                .frame_stats_for((node, crtc), &output.name())
            {
                stats.record_render(cpu, damaged);
            }
        }

        // Send frame callbacks once per vblank so a client cannot redraw faster than the output.
        let already_acked = self
            .backend_data
            .repaints
            .get(&(node, crtc))
            .and_then(|frame| frame.acked_vblank)
            .filter(|&acked| acked >= presented);

        if queued {
            self.lock_frame_queued(&output);
            if already_acked.is_none() {
                // Ack now, stamped with the vblank this frame should hit.
                self.ack_frame(node, crtc, &output, presented);
            }
            // The frame is on the CRTC; damage arriving before its vblank re-renders.
            if let Some(frame) = self.backend_data.repaints.get_mut(&(node, crtc)) {
                frame.state = RepaintState::AwaitingVblank {
                    render_again: already_acked.is_some(),
                };
            }
        } else if render_failed {
            // Retry a failed render at the next refresh.
            self.backend_data.schedule_render_after(&output, refresh);
        } else if let Some(acked) = already_acked {
            // Nothing to present, and this vblank was acked: retry once it passes.
            let now: Duration = self.clock.now().into();
            self.backend_data
                .schedule_render_after(&output, acked.saturating_sub(now));
        } else {
            // Nothing to present.
            self.ack_frame(node, crtc, &output, presented);
            self.release_fifo_barriers(&output);
        }

        if cursor_animated && !self.is_locked() {
            self.backend_data.schedule_render_after(&output, refresh);
        }
    }

    /// Send frame callbacks timestamped with `vblank`, and remember it for pacing.
    fn ack_frame(&mut self, node: DrmNode, crtc: crtc::Handle, output: &Output, vblank: Duration) {
        if let Some(frame) = self.backend_data.repaints.get_mut(&(node, crtc)) {
            frame.acked_vblank = Some(vblank);
        }
        self.send_frame_callbacks(output, vblank);
    }

    /// Vblank: retire the frame, notify clients, re-render if damage landed meanwhile.
    fn frame_finish(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        meta: &mut Option<DrmEventMetadata>,
    ) {
        let submitted = {
            let Some(device) = self.backend_data.devices.get_mut(&node) else {
                return;
            };
            let Some(surface) = device.surfaces.get_mut(&crtc) else {
                return;
            };
            match surface.drm_output.frame_submitted() {
                Ok(Some(feedback)) => Some(feedback),
                Ok(None) => None,
                Err(err) => {
                    warn!("frame_submitted failed: {err}");
                    None
                }
            }
        };
        let Some(submitted) = submitted else {
            // No frame was retired; let the next damage re-render.
            if let Some(frame) = self.backend_data.repaints.get_mut(&(node, crtc)) {
                frame.state = RepaintState::Idle;
            }
            return;
        };

        let now = self.clock.now();
        let vblank = meta.as_ref().and_then(|meta| match meta.time {
            DrmEventTime::Monotonic(time) if !time.is_zero() => Some(Time::from(time)),
            _ => None,
        });
        let seq = meta.as_ref().map(|meta| meta.sequence as u64).unwrap_or(0);

        let render_again = self
            .backend_data
            .repaints
            .get_mut(&(node, crtc))
            .is_some_and(|frame| {
                frame.last_vblank = Some(vblank.unwrap_or(now));
                let again = matches!(
                    frame.state,
                    RepaintState::AwaitingVblank { render_again: true }
                );
                frame.state = RepaintState::Idle;
                again
            });

        if let Some(output) = self.output_for_crtc(node, crtc) {
            if self.backend_data.frame_stats.is_some() {
                let at = Instant::now();
                if let Some(stats) = self
                    .backend_data
                    .frame_stats_for((node, crtc), &output.name())
                {
                    stats.record_present(at);
                    if let Some(line) = stats.take_report(at) {
                        info!("{line}");
                    }
                }
            }
            self.lock_frame_presented(&output);
            self.send_presentation_feedback(&output, submitted, vblank, now, seq);
            // Render before releasing FIFO waiters so a resumed commit only marks damage.
            if render_again {
                self.render_surface(node, crtc);
            }
            self.release_fifo_barriers(&output);
        }
    }

    /// Send per-surface dmabuf feedback so clients allocate scanout-friendly buffers.
    fn send_dmabuf_feedback(&self, output: &Output, states: &RenderElementStates) {
        let Some(render) = &self.backend_data.render_dmabuf else {
            return;
        };
        let Some(scanout) = output
            .user_data()
            .get::<OutputKey>()
            .and_then(|id| self.backend_data.scanout_feedbacks.get(&(id.node, id.crtc)))
        else {
            return;
        };
        let select = |surface: &WlSurface, _: &SurfaceData| {
            select_dmabuf_feedback(surface, states, &render.feedback, scanout)
        };
        for window in self.space.elements_for_output(output) {
            window.send_dmabuf_feedback(output, surface_primary_scanout_output, select);
        }
        for layer in layer_map_for_output(output).layers() {
            layer.send_dmabuf_feedback(output, surface_primary_scanout_output, select);
        }
        for lock_surface in self.lock_surfaces.iter().filter(|s| s.alive()) {
            if self
                .lock_surface_outputs
                .get(&lock_surface.wl_surface().id())
                == Some(output)
            {
                send_dmabuf_feedback_surface_tree(
                    lock_surface.wl_surface(),
                    output,
                    |_, _| Some(output.clone()),
                    select,
                );
            }
        }
    }

    fn output_for_crtc(&self, node: DrmNode, crtc: crtc::Handle) -> Option<Output> {
        let key = OutputKey { node, crtc };
        self.space
            .outputs()
            .find(|output| output.user_data().get() == Some(&key))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::{etna_swapchain_modifiers, parse_bustype, physical_ancestor};
    use std::path::Path;

    #[test]
    fn nodes_on_two_usb_interfaces_share_the_usb_device() {
        let usb = "/sys/devices/pci0000:00/0000:00:14.0/usb3/3-11";
        let is_usb = |p: &Path| p == Path::new(usb);
        for input in [
            "3-11:1.0/0003:1044:7A3F.0006/input/input25",
            "3-11:1.2/0003:1044:7A3F.0008/input/input29",
        ] {
            let input = Path::new(usb).join(input);
            assert_eq!(physical_ancestor(&input, is_usb), Some(Path::new(usb)));
        }
    }

    #[test]
    fn a_bluetooth_node_belongs_to_its_connection() {
        let input =
            Path::new("/sys/devices/x/bluetooth/hci0/hci0:256/0005:046D:B342.0009/input/input40");
        assert_eq!(
            physical_ancestor(input, |_| false),
            Some(Path::new("/sys/devices/x/bluetooth/hci0/hci0:256"))
        );
    }
    use smithay::backend::allocator::Modifier;

    #[test]
    fn bustype_is_sysfs_hex() {
        assert_eq!(parse_bustype("0003\n"), Some(0x03));
        assert_eq!(parse_bustype("0011"), Some(0x11));
        assert_eq!(parse_bustype(""), None);
        assert_eq!(parse_bustype("usb"), None);
    }

    #[test]
    fn etna_swapchain_drops_implicit_modifier() {
        assert_eq!(
            etna_swapchain_modifiers(&[Modifier::Invalid, Modifier::Linear]),
            vec![Modifier::Linear]
        );
    }

    #[test]
    fn etna_swapchain_maps_implicit_only_to_linear() {
        assert_eq!(
            etna_swapchain_modifiers(&[Modifier::Invalid]),
            vec![Modifier::Linear]
        );
    }

    #[test]
    fn etna_swapchain_keeps_explicit_modifiers() {
        assert_eq!(
            etna_swapchain_modifiers(&[Modifier::Linear]),
            vec![Modifier::Linear]
        );
        assert!(etna_swapchain_modifiers(&[]).is_empty());
    }
}
