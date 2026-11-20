use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use litway::server::{AppConfig, AppRegistry, start};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle};

#[derive(Default)]
struct ClientState {
    mode: Option<(i32, i32, i32)>,
    done: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for ClientState {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Mode {
                width,
                height,
                refresh,
                ..
            } => state.mode = Some((width, height, refresh)),
            wl_output::Event::Done => state.done = true,
            _ => {}
        }
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("litway-test-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn wait_until<F: Fn() -> bool>(f: F, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

#[test]
fn client_receives_output_mode_from_app_config() {
    let dir = temp_dir("output");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let config = AppConfig {
        width: 1024,
        height: 600,
        fps: 24,
    };
    let mut handle = start(listener, registry.clone(), config).unwrap();

    let stream = UnixStream::connect(&path).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn).unwrap();

    let _output: wl_output::WlOutput = globals.bind(&queue.handle(), 1..=3, ()).unwrap();

    let mut state = ClientState::default();
    for _ in 0..10 {
        queue.roundtrip(&mut state).unwrap();
        if state.done && state.mode.is_some() {
            break;
        }
    }

    assert_eq!(state.mode, Some((1024, 600, 24_000)));
    assert!(state.done, "wl_output.done was not received");

    drop(_output);
    drop(queue);
    drop(conn);

    assert!(
        wait_until(|| registry.is_empty(), Duration::from_secs(3)),
        "server did not clean up the output client"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
