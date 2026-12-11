use crate::backend::Backend;
use crate::state::{LockPhase, State};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::session_lock::{
    LockSurface, LockSurfaceConfigure, SessionLockHandler, SessionLockManagerState, SessionLocker,
};

impl<BackendData: Backend + 'static> SessionLockHandler for State<BackendData> {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        if self.lock_phase.is_held() {
            // Dropping the new locker sends `finished` to the late client.
            return;
        }
        // A lock whose client died passes to this one: the session stays
        // locked, and the dead client's surfaces go.
        forget_lock_surfaces(self);
        self.lock_phase = LockPhase::Locking(confirmation);
        self.reset_lock_frames();

        // Clear keyboard focus from all normal clients immediately so they
        // cannot receive input while we are transitioning to the locked state.
        let serial = SERIAL_COUNTER.next_serial();
        let was_toplevel = self.seat.get_keyboard().is_some_and(|keyboard| {
            let was = keyboard
                .current_focus()
                .as_ref()
                .is_some_and(|s| self.is_toplevel_surface(s));
            keyboard.set_focus(self, Option::<WlSurface>::None, serial);
            was
        });
        if was_toplevel {
            self.reflow_for_osk();
        }

        self.schedule_render();
        self.maybe_send_locked();
    }

    fn unlock(&mut self) {
        self.lock_phase = LockPhase::Unlocked;
        self.reset_lock_frames();
        // Lock surfaces may outlive the lock.
        forget_lock_surfaces(self);
        self.focus_topmost();
        // The lock frame is still on the CRTC until the next redraw.
        self.schedule_render();
    }

    fn new_surface(&mut self, surface: LockSurface, wl_output: WlOutput) {
        // Find the corresponding output and its size.
        let output = smithay::output::Output::from_resource(&wl_output)
            .or_else(|| self.space.outputs().next().cloned());

        let size = output
            .as_ref()
            .and_then(|o| self.space.output_geometry(o))
            .map(|geo| (geo.size.w as u32, geo.size.h as u32).into())
            .unwrap_or_else(|| (1920, 1080).into());

        surface.with_pending_state(|state| {
            state.size = Some(size);
        });

        // Give keyboard focus to the first lock surface created.
        if self.lock_surfaces.is_empty() {
            let serial = SERIAL_COUNTER.next_serial();
            if let Some(keyboard) = self.seat.get_keyboard() {
                keyboard.set_focus(self, Some(surface.wl_surface().clone()), serial);
            }
        }

        if let Some(output) = output {
            self.send_scale_transform_to(surface.wl_surface(), &output);
            self.lock_surface_outputs
                .insert(surface.wl_surface().id(), output);
        }
        self.lock_surfaces.push(surface);
    }

    fn ack_configure(&mut self, _surface: WlSurface, _configure: LockSurfaceConfigure) {}
}

/// Drop the lock surfaces, and what is kept for them.
fn forget_lock_surfaces<BackendData: Backend + 'static>(state: &mut State<BackendData>) {
    for lock_surface in &state.lock_surfaces {
        state.idle_inhibitors.remove(lock_surface.wl_surface());
    }
    state.lock_surfaces.clear();
    state.lock_surface_outputs.clear();
}
