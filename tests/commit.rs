use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
fn commit_publishes_packed_pixels_and_releases_buffer() {
    let dir = temp_dir("commit");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(listener, registry.clone(), AppConfig::default()).unwrap();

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

    let mut pixels = vec![0u8; 64];
    for index in 0..16 {
        let base = index * 4;
        // WL_SHM_FORMAT_XRGB8888 在小端内存中的字节顺序：B, G, R, X。
        pixels[base] = index as u8;
        pixels[base + 1] = (index * 2) as u8;
        pixels[base + 2] = (index * 3) as u8;
        pixels[base + 3] = 0;
    }
    file.write_all(&pixels).unwrap();
    file.flush().unwrap();

    let pool = shm.create_pool(file.as_fd(), 64, &queue.handle(), ());
    let buffer = pool.create_buffer(0, 4, 4, 16, wl_shm::Format::Xrgb8888, &queue.handle(), ());

    let surface = compositor.create_surface(&queue.handle(), ());
    let xdg_surface = xdg_wm_base.get_xdg_surface(&surface, &queue.handle(), ());
    let _toplevel = xdg_surface.get_toplevel(&queue.handle(), ());

    // 先完成 xdg 初始 configure/ack，再 attach buffer。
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
    assert!(
        state.configure_serial.is_some(),
        "server did not send initial configure"
    );

    surface.attach(Some(&buffer), 0, 0);
    surface.damage(0, 0, 4, 4);
    surface.commit();

    conn.flush().unwrap();
    queue.roundtrip(&mut state).unwrap();

    assert!(
        wait_until(
            || registry
                .list()
                .first()
                .and_then(|app| app.latest.load_full())
                .is_some(),
            Duration::from_secs(3)
        ),
        "server did not publish a frame"
    );

    let app = registry.list().into_iter().next().expect("app");
    let frame = app.latest.load_full().expect("frame");
    assert_eq!(frame.meta.app, app.id);
    assert_eq!(frame.meta.width, 4);
    assert_eq!(frame.meta.height, 4);
    assert_eq!(frame.meta.format, litway::protocol::PixelFormat::Xrgb8888);
    assert_eq!(frame.meta.pixel_len, 64);
    assert_eq!(&frame.pixels[..], &pixels[..]);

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

    assert!(
        wait_until(|| registry.is_empty(), Duration::from_secs(3)),
        "server did not clean up the commit client"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
