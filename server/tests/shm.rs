use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use litway_server::{AppConfig, AppRegistry, start};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, QueueHandle};

struct ClientState {
    formats: Vec<wl_shm::Format>,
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

impl Dispatch<wl_shm::WlShm, ()> for ClientState {
    fn event(
        state: &mut Self,
        _proxy: &wl_shm::WlShm,
        event: wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format { format } = event
            && let wayland_client::WEnum::Value(format) = format
        {
            state.formats.push(format);
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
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
fn client_creates_shm_pool_buffer_and_resizes() {
    let dir = temp_dir("shm");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(listener, registry.clone(), AppConfig::default()).unwrap();

    let stream = UnixStream::connect(&path).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn).unwrap();

    let shm: wl_shm::WlShm = globals.bind(&queue.handle(), 1..=1, ()).unwrap();
    let mut state = ClientState {
        formats: Vec::new(),
    };
    queue.roundtrip(&mut state).unwrap();
    for format in [
        wl_shm::Format::Xrgb8888,
        wl_shm::Format::Argb8888,
        wl_shm::Format::Xbgr8888,
        wl_shm::Format::Abgr8888,
    ] {
        assert!(
            state.formats.contains(&format),
            "missing shm format {format:?}"
        );
    }

    let file_path = dir.join("shm-pool");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&file_path)
        .unwrap();
    file.set_len(4096).unwrap();

    let pool = shm.create_pool(file.as_fd(), 4096, &queue.handle(), ());
    let buffer = pool.create_buffer(0, 4, 4, 16, wl_shm::Format::Argb8888, &queue.handle(), ());

    conn.flush().unwrap();
    queue.roundtrip(&mut state).unwrap();

    file.set_len(8192).unwrap();
    pool.resize(8192);
    conn.flush().unwrap();
    queue.roundtrip(&mut state).unwrap();

    drop(buffer);
    drop(pool);
    drop(shm);
    drop(queue);
    drop(conn);

    assert!(
        wait_until(|| registry.is_empty(), Duration::from_secs(3)),
        "server did not clean up the shm client"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
