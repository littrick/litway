use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use litway::server::{AppConfig, AppRegistry, start};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

struct ClientState {
    configure_serial: Option<u32>,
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

impl Dispatch<wl_compositor::WlCompositor, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_compositor::WlCompositor,
        _event: wl_compositor::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_surface::WlSurface,
        _event: wl_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm::WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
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

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for ClientState {
    fn event(
        _state: &mut Self,
        proxy: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            proxy.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for ClientState {
    fn event(
        state: &mut Self,
        proxy: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            state.configure_serial = Some(serial);
            proxy.ack_configure(serial);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &xdg_toplevel::XdgToplevel,
        _event: xdg_toplevel::Event,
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

fn pattern_a() -> Vec<u8> {
    let mut pixels = vec![0u8; 64];
    for index in 0..16 {
        let base = index * 4;
        pixels[base] = index as u8;
        pixels[base + 1] = (index * 2) as u8;
        pixels[base + 2] = (index * 3) as u8;
    }
    pixels
}

fn pattern_b() -> Vec<u8> {
    let mut pixels = vec![0u8; 64];
    for index in 0..16 {
        let base = index * 4;
        pixels[base] = 0xff;
        pixels[base + 1] = index as u8;
        pixels[base + 2] = (255 - index) as u8;
    }
    pixels
}

#[test]
fn fps_limit_keeps_only_latest_pending_frame() {
    let dir = temp_dir("rate");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let config = AppConfig {
        width: 4,
        height: 4,
        fps: 1,
    };
    let mut handle = start(listener, registry.clone(), config).unwrap();

    let stream = UnixStream::connect(&path).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn).unwrap();

    let compositor: wl_compositor::WlCompositor = globals.bind(&queue.handle(), 1..=4, ()).unwrap();
    let shm: wl_shm::WlShm = globals.bind(&queue.handle(), 1..=1, ()).unwrap();
    let xdg_wm_base: xdg_wm_base::XdgWmBase = globals.bind(&queue.handle(), 1..=1, ()).unwrap();

    let file_path = dir.join("pixels");
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&file_path)
        .unwrap();
    file.set_len(64).unwrap();
    file.write_all(&pattern_a()).unwrap();
    file.flush().unwrap();

    let pool = shm.create_pool(file.as_fd(), 64, &queue.handle(), ());
    let buffer = pool.create_buffer(0, 4, 4, 16, wl_shm::Format::Xrgb8888, &queue.handle(), ());

    let surface = compositor.create_surface(&queue.handle(), ());
    let xdg_surface = xdg_wm_base.get_xdg_surface(&surface, &queue.handle(), ());
    let _toplevel = xdg_surface.get_toplevel(&queue.handle(), ());

    let mut state = ClientState {
        configure_serial: None,
    };
    surface.commit();
    conn.flush().unwrap();
    for _ in 0..10 {
        queue.roundtrip(&mut state).unwrap();
        if state.configure_serial.is_some() {
            break;
        }
    }

    // 第一帧：立即发布。
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    conn.flush().unwrap();
    queue.roundtrip(&mut state).unwrap();

    let first = registry
        .list()
        .first()
        .and_then(|app| app.latest.load_full())
        .expect("first frame");
    assert_eq!(first.meta.serial, 1);
    assert_eq!(&first.pixels[..], &pattern_a()[..]);

    // 第二帧：仍在 1 fps 间隔内，只进入 pending，不发布。
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&pattern_b()).unwrap();
    file.flush().unwrap();
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    conn.flush().unwrap();
    queue.roundtrip(&mut state).unwrap();

    let still_first = registry
        .list()
        .first()
        .and_then(|app| app.latest.load_full())
        .expect("latest frame");
    assert_eq!(still_first.meta.serial, 1);
    assert_eq!(&still_first.pixels[..], &pattern_a()[..]);

    // 超过 1 秒后，定时器发布 pending 的最新帧。
    std::thread::sleep(Duration::from_millis(1200));
    let second = registry
        .list()
        .first()
        .and_then(|app| app.latest.load_full())
        .expect("latest frame after tick");
    assert_eq!(second.meta.serial, 2);
    assert_eq!(&second.pixels[..], &pattern_b()[..]);

    drop(_toplevel);
    drop(xdg_surface);
    drop(surface);
    drop(buffer);
    drop(pool);
    drop(shm);
    drop(xdg_wm_base);
    drop(compositor);
    drop(queue);
    drop(conn);

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
