pub mod accelerators;
pub mod compositor;
pub mod data_control;
pub mod data_device;
pub mod dmabuf;
pub mod drm_syncobj;
pub mod foreign_toplevel;
pub mod fractional_scale;
pub mod idle;
pub mod image_copy_capture;
pub mod layer_shell;
pub mod output;
pub mod output_power;
pub mod seat;
pub mod security_context;
pub mod session_lock;
pub mod shell_surface;
pub mod shm;
pub mod thumbnail_view;
pub mod user_activity;
pub mod virtual_keyboard;
pub mod xdg_activation;
pub mod xdg_dialog;
pub mod xdg_foreign;
pub mod xdg_shell;
pub mod xdg_toplevel_icon;

use crate::backend::Backend;
use crate::state::State;
use smithay::desktop::PopupKind;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;

smithay::delegate_dispatch2!(@<BackendData: Backend + 'static> State<BackendData>);

impl<BackendData: Backend + 'static> State<BackendData> {
    /// One commit-time entry point from `CompositorHandler::commit`: routes the
    /// committed surface to its protocol's configure handling, keeping the
    /// commit handler protocol-agnostic.
    pub fn ensure_initial_configure(&mut self, surface: &WlSurface) {
        if layer_shell::handle_commit(self, surface) {
            return;
        }
        if xdg_shell::handle_commit(self, surface) {
            return;
        }
        if let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface)
            && !popup.is_initial_configure_sent()
        {
            self.send_scale_transform_to_its_output(surface);
            popup.send_configure().expect("initial configure failed");
        }
    }
}
