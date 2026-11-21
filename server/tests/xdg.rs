use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use litway_server::compositor::CompositorCmd;
use litway_server::{AppConfig, AppRegistry, start};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_compositor, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};

struct ClientState {
    configure_serial: Option<u32>,
    popup_size: Option<(i32, i32)>,
    closed: bool,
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
        state: &mut Self,
        _proxy: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            state.closed = true;
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for ClientState {
    fn event(
        state: &mut Self,
        _proxy: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::Configure { width, height, .. } = event {
            state.popup_size = Some((width, height));
        }
    }
}

impl Dispatch<xdg_positioner::XdgPositioner, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _proxy: &xdg_positioner::XdgPositioner,
        _event: xdg_positioner::Event,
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
fn client_creates_xdg_surface_and_receives_configure() {
    let dir = temp_dir("xdg");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(listener, registry.clone(), AppConfig::default()).unwrap();

    let stream = UnixStream::connect(&path).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn).unwrap();

    let compositor: wl_compositor::WlCompositor = globals.bind(&queue.handle(), 1..=4, ()).unwrap();
    let xdg_wm_base: xdg_wm_base::XdgWmBase = globals.bind(&queue.handle(), 1..=1, ()).unwrap();

    let surface = compositor.create_surface(&queue.handle(), ());
    let xdg_surface = xdg_wm_base.get_xdg_surface(&surface, &queue.handle(), ());
    let toplevel = xdg_surface.get_toplevel(&queue.handle(), ());
    toplevel.set_title("demo".into());
    toplevel.set_app_id("demo-app".into());

    surface.commit();
    conn.flush().unwrap();

    let mut state = ClientState {
        configure_serial: None,
        popup_size: None,
        closed: false,
    };
    for _ in 0..10 {
        queue.roundtrip(&mut state).unwrap();
        if state.configure_serial.is_some() {
            break;
        }
    }

    assert!(
        state.configure_serial.is_some(),
        "server did not send xdg_surface.configure"
    );
    assert!(
        wait_until(|| registry.len() == 1, Duration::from_secs(3)),
        "server did not register the xdg client"
    );

    assert!(
        wait_until(
            || {
                registry
                    .list()
                    .first()
                    .map(|app| {
                        let meta = app.meta.lock().unwrap();
                        meta.title.as_deref() == Some("demo")
                            && meta.app_id.as_deref() == Some("demo-app")
                    })
                    .unwrap_or(false)
            },
            Duration::from_secs(3)
        ),
        "server did not record xdg_toplevel title/app_id"
    );

    let app = registry.list().into_iter().next().unwrap();
    let window = app.windows().into_iter().next().unwrap().id;
    handle
        .command_sender()
        .send(CompositorCmd::CloseWindow { window })
        .unwrap();
    for _ in 0..10 {
        queue.roundtrip(&mut state).unwrap();
        if state.closed {
            break;
        }
    }
    assert!(state.closed, "server did not send xdg_toplevel.close");

    toplevel.destroy();
    surface.destroy();
    conn.flush().unwrap();
    for _ in 0..10 {
        queue.roundtrip(&mut state).unwrap();
    }
    assert!(
        wait_until(|| app.windows().is_empty(), Duration::from_secs(3)),
        "Destroy did not remove WindowState"
    );

    drop(toplevel);
    drop(xdg_surface);
    drop(surface);
    drop(xdg_wm_base);
    drop(compositor);
    drop(queue);
    drop(conn);

    assert!(
        wait_until(|| registry.is_empty(), Duration::from_secs(3)),
        "server did not clean up the xdg client"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_creates_popup_and_receives_configure() {
    let dir = temp_dir("popup");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(listener, registry.clone(), AppConfig::default()).unwrap();

    let stream = UnixStream::connect(&path).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn).unwrap();

    let compositor: wl_compositor::WlCompositor = globals.bind(&queue.handle(), 1..=4, ()).unwrap();
    let xdg_wm_base: xdg_wm_base::XdgWmBase = globals.bind(&queue.handle(), 1..=1, ()).unwrap();

    let parent_surface = compositor.create_surface(&queue.handle(), ());
    let parent_xdg = xdg_wm_base.get_xdg_surface(&parent_surface, &queue.handle(), ());
    let _parent_toplevel = parent_xdg.get_toplevel(&queue.handle(), ());
    parent_surface.commit();

    let mut state = ClientState {
        configure_serial: None,
        popup_size: None,
        closed: false,
    };
    queue.roundtrip(&mut state).unwrap();

    let positioner = xdg_wm_base.create_positioner(&queue.handle(), ());
    positioner.set_size(100, 50);
    positioner.set_anchor_rect(0, 0, 1, 1);

    let popup_surface = compositor.create_surface(&queue.handle(), ());
    let popup_xdg = xdg_wm_base.get_xdg_surface(&popup_surface, &queue.handle(), ());
    let _popup = popup_xdg.get_popup(Some(&parent_xdg), &positioner, &queue.handle(), ());
    popup_surface.commit();
    conn.flush().unwrap();

    for _ in 0..10 {
        queue.roundtrip(&mut state).unwrap();
        if state.popup_size.is_some() {
            break;
        }
    }

    assert_eq!(
        state.popup_size,
        Some((100, 50)),
        "server did not send xdg_popup.configure with positioner size"
    );

    drop(_popup);
    drop(popup_xdg);
    drop(popup_surface);
    drop(positioner);
    drop(_parent_toplevel);
    drop(parent_xdg);
    drop(parent_surface);
    drop(xdg_wm_base);
    drop(compositor);
    drop(queue);
    drop(conn);

    assert!(
        wait_until(|| registry.is_empty(), Duration::from_secs(3)),
        "server did not clean up the popup client"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
