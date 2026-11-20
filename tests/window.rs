use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use litway::server::{AppConfig, AppRegistry, start};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

struct ClientState {
    configure_serial: Option<u32>,
    done_count: u32,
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

impl Dispatch<wl_callback::WlCallback, ()> for ClientState {
    fn event(
        state: &mut Self,
        _proxy: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.done_count += 1;
        }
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

fn pattern(seed: u8) -> Vec<u8> {
    let mut pixels = vec![0u8; 64];
    for index in 0..16 {
        let base = index * 4;
        pixels[base] = seed.wrapping_add(index as u8);
        pixels[base + 1] = seed.wrapping_mul(3).wrapping_add(index as u8);
        pixels[base + 2] = seed.wrapping_mul(5).wrapping_add(index as u8);
    }
    pixels
}

#[test]
fn synthetic_window_publishes_frames_and_delivers_frame_callbacks() {
    let dir = temp_dir("window");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let config = AppConfig {
        width: 4,
        height: 4,
        fps: 60,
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
    let first_pixels = pattern(1);
    file.write_all(&first_pixels).unwrap();
    file.flush().unwrap();

    let pool = shm.create_pool(file.as_fd(), 64, &queue.handle(), ());
    let buffer = pool.create_buffer(0, 4, 4, 16, wl_shm::Format::Xrgb8888, &queue.handle(), ());

    let surface = compositor.create_surface(&queue.handle(), ());
    let xdg_surface = xdg_wm_base.get_xdg_surface(&surface, &queue.handle(), ());
    let _toplevel = xdg_surface.get_toplevel(&queue.handle(), ());

    let mut state = ClientState {
        configure_serial: None,
        done_count: 0,
    };
    surface.commit();
    conn.flush().unwrap();
    for _ in 0..10 {
        queue.roundtrip(&mut state).unwrap();
        if state.configure_serial.is_some() {
            break;
        }
    }

    surface.attach(Some(&buffer), 0, 0);
    let _callback1 = surface.frame(&queue.handle(), ());
    surface.commit();
    conn.flush().unwrap();

    assert!(
        wait_until(
            || registry
                .list()
                .first()
                .and_then(|app| app.latest.load_full())
                .is_some(),
            Duration::from_secs(3)
        ),
        "server did not publish the first frame"
    );
    let first = registry
        .list()
        .first()
        .and_then(|app| app.latest.load_full())
        .expect("first frame");
    assert_eq!(&first.pixels[..], &first_pixels[..]);

    for _ in 0..50 {
        queue.roundtrip(&mut state).unwrap();
        if state.done_count > 0 {
            break;
        }
    }
    assert!(state.done_count > 0, "frame callback was not delivered");

    let second_pixels = pattern(7);
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&second_pixels).unwrap();
    file.flush().unwrap();

    surface.attach(Some(&buffer), 0, 0);
    let _callback2 = surface.frame(&queue.handle(), ());
    surface.commit();
    conn.flush().unwrap();

    assert!(
        wait_until(
            || registry
                .list()
                .first()
                .and_then(|app| app.latest.load_full())
                .map(|frame| frame.pixels[..] == second_pixels[..])
                .unwrap_or(false),
            Duration::from_secs(3)
        ),
        "server did not publish the second frame"
    );

    let second = registry
        .list()
        .first()
        .and_then(|app| app.latest.load_full())
        .expect("second frame");
    assert!(second.meta.serial > first.meta.serial);

    drop(_callback2);
    drop(_callback1);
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
