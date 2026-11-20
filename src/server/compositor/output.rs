//! `wl_output` 的最小实现。
//!
//! 每个 Wayland client 绑定 output 时，按该 app 的配置发送 geometry/mode/scale/done。

use wayland_server::protocol::wl_output;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New};

use crate::server::registry::AppConfig;

use super::state::{AppClientData, CompositorState};

pub(super) fn create_globals(handle: &DisplayHandle) {
    handle.create_global::<CompositorState, wl_output::WlOutput, ()>(3, ());
}

/// 按配置发送 geometry/mode/scale/done；初次绑定与动态配置复用。
pub(super) fn send_output_config(output: &wl_output::WlOutput, config: AppConfig) {
    output.geometry(
        0,
        0,
        300,
        200,
        wl_output::Subpixel::Unknown,
        "litway".to_string(),
        "litway".to_string(),
        wl_output::Transform::Normal,
    );
    output.mode(
        wl_output::Mode::Current | wl_output::Mode::Preferred,
        config.width as i32,
        config.height as i32,
        config.fps as i32 * 1000,
    );
    output.scale(1);
    output.done();
}

impl GlobalDispatch<wl_output::WlOutput, ()> for CompositorState {
    fn bind(
        state: &mut Self,
        _handle: &DisplayHandle,
        client: &Client,
        resource: New<wl_output::WlOutput>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let app = client.get_data::<AppClientData>();
        let config = app
            .and_then(|data| data.registry.get(data.app_id))
            .map(|app| *app.config.lock().expect("app config poisoned"))
            .unwrap_or_default();

        let output = data_init.init(resource, ());
        send_output_config(&output, config);

        if let Some(data) = app {
            state
                .apps
                .lock()
                .expect("app handles poisoned")
                .entry(data.app_id)
                .or_default()
                .output = Some(output);
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_output::WlOutput,
        _request: wl_output::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}
