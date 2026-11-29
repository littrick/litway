use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use litway_protocol::codec::{MAX_FRAME_BYTES, decode_control, read_framed, write_control};
use litway_protocol::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use litway_server::net::serve;
use litway_server::{AppConfig, AppRegistry, start};
use tokio::net::{TcpListener, TcpStream};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_compositor, wl_output, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

#[derive(Default)]
struct AppClient {
    output_mode: Option<(i32, i32, i32)>,
    configure_size: Option<(i32, i32)>,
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

impl Dispatch<wl_output::WlOutput, ()> for AppClient {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode {
            width,
            height,
            refresh,
            ..
        } = event
        {
            state.output_mode = Some((width, height, refresh));
        }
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
        state: &mut Self,
        _proxy: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            state.configure_size = Some((width, height));
        }
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("litway-cfg-{tag}-{}-{nanos}", std::process::id()));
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configure_reaches_output_and_toplevel() {
    let dir = temp_dir("apply");
    let socket_path = dir.join("litway-0");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(
        listener,
        registry.clone(),
        AppConfig {
            width: 640,
            height: 480,
            fps: 30,
        },
    )
    .unwrap();
    let cmd_tx = handle.command_sender();

    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let net = tokio::spawn(serve(tcp, registry.clone(), None, cmd_tx, None));

    let wayland_stream = UnixStream::connect(&socket_path).unwrap();
    let conn = Connection::from_socket(wayland_stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<AppClient>(&conn).unwrap();
    let compositor: wl_compositor::WlCompositor = globals.bind(&queue.handle(), 1..=4, ()).unwrap();
    let _output: wl_output::WlOutput = globals.bind(&queue.handle(), 1..=3, ()).unwrap();
    let xdg_wm_base: xdg_wm_base::XdgWmBase = globals.bind(&queue.handle(), 1..=1, ()).unwrap();

    let surface = compositor.create_surface(&queue.handle(), ());
    let xdg_surface = xdg_wm_base.get_xdg_surface(&surface, &queue.handle(), ());
    let _toplevel = xdg_surface.get_toplevel(&queue.handle(), ());
    surface.commit();

    let mut app = AppClient::default();
    for _ in 0..10 {
        queue.roundtrip(&mut app).unwrap();
        if app.configure_size == Some((640, 480)) {
            break;
        }
    }
    assert_eq!(app.configure_size, Some((640, 480)));
    assert_eq!(app.output_mode, Some((640, 480, 30_000)));

    // TCP Configure：应触发 output/toplevel 重新下发。
    let mut tcp_client = TcpStream::connect(addr).await.unwrap();
    write_control(
        &mut tcp_client,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: None,
            encode: None,
            width: None,
            height: None,
            fps: None,
        },
    )
    .await
    .unwrap();
    let welcome = read_framed(&mut tcp_client, MAX_FRAME_BYTES).await.unwrap();
    assert!(matches!(
        decode_control::<ServerMsg>(&welcome.body).unwrap(),
        ServerMsg::Welcome { .. }
    ));
    write_control(
        &mut tcp_client,
        &ClientMsg::Configure {
            app: 1,
            width: 1024,
            height: 600,
            fps: 10,
        },
    )
    .await
    .unwrap();

    let mut saw = false;
    for _ in 0..50 {
        queue.roundtrip(&mut app).unwrap();
        if app.configure_size == Some((1024, 600)) && app.output_mode == Some((1024, 600, 10_000)) {
            saw = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw,
        "dynamic configure did not reach output/toplevel: {:?} {:?}",
        app.configure_size, app.output_mode
    );

    drop(tcp_client);
    net.abort();
    drop(_toplevel);
    drop(xdg_surface);
    drop(surface);
    drop(_output);
    drop(xdg_wm_base);
    drop(compositor);
    drop(queue);
    drop(conn);

    assert!(wait_until(|| registry.is_empty(), Duration::from_secs(3)));
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
