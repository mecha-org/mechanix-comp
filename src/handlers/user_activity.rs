//! `mx_user_activity_v1`: input the compositor doesn't receive, such as a
//! gamepad's, reported by the shell that does.

use smithay::input::Seat;
use smithay::reexports::wayland_server::{Client, DataInit, DisplayHandle, GlobalDispatch, New};
use smithay::wayland::{Dispatch2, GlobalDispatch2};

use crate::backend::Backend;
use crate::protocols::user_activity::mx_user_activity_v1::{self, MxUserActivityV1};
use crate::state::State;

const VERSION: u32 = 1;

/// Advertise `mx_user_activity_v1`, to unrestricted clients only.
pub fn init_user_activity<D>(dh: &DisplayHandle)
where
    D: GlobalDispatch<MxUserActivityV1, UserActivityUdata> + 'static,
{
    dh.create_global::<D, MxUserActivityV1, _>(VERSION, UserActivityUdata);
}

/// Marker so the `mx_user_activity_v1` global and objects dispatch here.
pub struct UserActivityUdata;

impl<BackendData: Backend + 'static> GlobalDispatch2<MxUserActivityV1, State<BackendData>>
    for UserActivityUdata
{
    fn can_view(&self, client: &Client) -> bool {
        crate::state::client_is_unrestricted(client)
    }

    fn bind(
        &self,
        _state: &mut State<BackendData>,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<MxUserActivityV1>,
        data_init: &mut DataInit<'_, State<BackendData>>,
    ) {
        data_init.init(resource, UserActivityUdata);
    }
}

impl<BackendData: Backend + 'static> Dispatch2<MxUserActivityV1, State<BackendData>>
    for UserActivityUdata
{
    fn request(
        &self,
        state: &mut State<BackendData>,
        _client: &Client,
        _resource: &MxUserActivityV1,
        request: mx_user_activity_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State<BackendData>>,
    ) {
        use mx_user_activity_v1::Request;
        match request {
            // As a key or a touch: in the dark it isn't activity.
            Request::Report { seat } => {
                if Seat::<State<BackendData>>::from_resource(&seat).is_some_and(|s| s == state.seat)
                {
                    state.note_input();
                }
            }
            Request::Destroy => {}
        }
    }
}
