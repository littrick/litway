use std::io::{BufReader, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use litway::client::net::{connect, read_loop};
use litway::client::png::write_screenshot;
use litway::client::store::ClientState;
use litway::client::wayland_dump::WaylandDump;
use litway::server::net::serve;
use litway::server::{AppConfig, AppRegistry, start};
use tokio::net::TcpListener;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

struct AppClient {
    configure_serial: Option<u32>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for AppClient {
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

impl Dispatch<wl_compositor::WlCompositor, ()> for AppClient {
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

impl Dispatch<wl_surface::WlSurface, ()> for AppClient {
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

impl Dispatch<wl_shm::WlShm, ()> for AppClient {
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

impl Dispatch<wl_shm_pool::WlShmPool, ()> for AppClient {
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

impl Dispatch<wl_buffer::WlBuffer, ()> for AppClient {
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

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for AppClient {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for AppClient {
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

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for AppClient {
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
    let dir = std::env::temp_dir().join(format!("litway-e2e-{tag}-{}-{nanos}", std::process::id()));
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

fn pixels() -> Vec<u8> {
    let mut pixels = vec![0u8; 64];
    for index in 0..16 {
        let base = index * 4;
        // XRGB8888 小端：B, G, R, X。
        pixels[base] = (index * 3) as u8;
        pixels[base + 1] = (index * 5) as u8;
        pixels[base + 2] = (index * 7) as u8;
    }
    pixels
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_frame_reaches_client_and_png() {
    let dir = temp_dir("core");
    let socket_path = dir.join("litway-0");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(
        listener,
        registry.clone(),
        AppConfig {
            width: 4,
            height: 4,
            fps: 60,
        },
    )
    .unwrap();

    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let cmd_tx = handle.command_sender();
    let net = tokio::spawn(serve(tcp, registry.clone(), None, cmd_tx));

    let stream = connect(&addr.to_string(), None, false).await.unwrap();
    let client_state = Arc::new(ClientState::new());
    let dump = Arc::new(WaylandDump::new());
    let reader = tokio::spawn(read_loop(stream, client_state.clone(), dump));

    // Wayland 合成 app：xdg_toplevel + shm buffer。
    let wayland_stream = UnixStream::connect(&socket_path).unwrap();
    let conn = Connection::from_socket(wayland_stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<AppClient>(&conn).unwrap();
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
    let pixels = pixels();
    file.write_all(&pixels).unwrap();
    file.flush().unwrap();

    let pool = shm.create_pool(file.as_fd(), 64, &queue.handle(), ());
    let buffer = pool.create_buffer(0, 4, 4, 16, wl_shm::Format::Xrgb8888, &queue.handle(), ());

    let surface = compositor.create_surface(&queue.handle(), ());
    let xdg_surface = xdg_wm_base.get_xdg_surface(&surface, &queue.handle(), ());
    let _toplevel = xdg_surface.get_toplevel(&queue.handle(), ());

    let mut app_state = AppClient {
        configure_serial: None,
    };
    surface.commit();
    conn.flush().unwrap();
    for _ in 0..10 {
        queue.roundtrip(&mut app_state).unwrap();
        if app_state.configure_serial.is_some() {
            break;
        }
    }
    assert!(app_state.configure_serial.is_some());

    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    conn.flush().unwrap();

    let frame = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(slot) = client_state
                .get(1)
                .filter(|slot| slot.latest.load_full().is_some())
            {
                return slot.latest.load_full().expect("frame");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("frame did not reach client");

    assert_eq!(&frame.pixels[..], &pixels[..]);

    let png_path = dir.join("shot.png");
    write_screenshot(&png_path, &frame).unwrap();
    let decoder = png::Decoder::new(BufReader::new(std::fs::File::open(&png_path).unwrap()));
    let mut png_reader = decoder.read_info().unwrap();
    let size = png_reader.output_buffer_size().expect("png size");
    let mut png_bytes = vec![0u8; size];
    let info = png_reader.next_frame(&mut png_bytes).unwrap();
    assert_eq!((info.width, info.height), (4, 4));
    assert_eq!(info.color_type, png::ColorType::Rgb);
    assert_eq!(info.buffer_size(), 4 * 4 * 3);

    reader.abort();
    net.abort();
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
        "server did not clean up the app"
    );
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
