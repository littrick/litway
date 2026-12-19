use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use litway_server::{AppConfig, AppRegistry, start, start_with_dmabuf};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_compositor, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

const FOURCC_ARGB8888: u32 = 0x3432_5241;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

#[derive(Default)]
struct ClientState {
    configure_serial: Option<u32>,
    created: Option<wl_buffer::WlBuffer>,
    failed: bool,
    formats: Vec<(u32, u64)>,
    table: Option<Vec<u8>>,
    main_device: Option<Vec<u8>>,
    target_device: Option<Vec<u8>>,
    indices: Option<Vec<u8>>,
    feedback_done: bool,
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

impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _proxy: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_v1::Event::Modifier {
                format,
                modifier_hi,
                modifier_lo,
            } => state.formats.push((
                format,
                (u64::from(modifier_hi) << 32) | u64::from(modifier_lo),
            )),
            zwp_linux_dmabuf_v1::Event::Format { format } => {
                state.formats.push((format, u64::MAX));
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _proxy: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_feedback_v1::Event::FormatTable { fd, size } => {
                let mut file = File::from(fd);
                let mut table = vec![0u8; size as usize];
                if file.read_exact(&mut table).is_ok() {
                    state.table = Some(table);
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } => {
                state.main_device = Some(device);
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheTargetDevice { device } => {
                state.target_device = Some(device);
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats { indices } => {
                state.indices = Some(indices);
            }
            zwp_linux_dmabuf_feedback_v1::Event::Done => state.feedback_done = true,
            _ => {}
        }
    }
}

impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _proxy: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                state.created = Some(buffer);
            }
            zwp_linux_buffer_params_v1::Event::Failed => state.failed = true,
            _ => {}
        }
    }

    wayland_client::event_created_child!(ClientState, zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, [
        0 => (wl_buffer::WlBuffer, ()),
    ]);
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

fn pattern_file(dir: &Path, width: u32, height: u32, stride: u32) -> (std::fs::File, Vec<u8>) {
    let path = dir.join("dmabuf-buffer");
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    let size = (stride as usize) * (height as usize);
    let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    file.write_all(&data).unwrap();
    file.flush().unwrap();
    let row = (width * 4) as usize;
    let expected: Vec<u8> = (0..height as usize)
        .flat_map(|y| data[y * stride as usize..y * stride as usize + row].to_vec())
        .collect();
    (file, expected)
}

#[test]
fn linear_dmabuf_is_published_as_cpu_frame() {
    let dir = temp_dir("dmabuf-linear");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(listener, registry.clone(), AppConfig::default()).unwrap();

    let stream = UnixStream::connect(&path).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn).unwrap();
    let qh = queue.handle();
    let dmabuf: zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 = globals.bind(&qh, 1..=3, ()).unwrap();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=4, ()).unwrap();
    let xdg_wm_base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ()).unwrap();

    let mut state = ClientState::default();
    queue.roundtrip(&mut state).unwrap();
    assert!(
        state
            .formats
            .iter()
            .any(|(format, modifier)| *format == FOURCC_ARGB8888
                && *modifier == DRM_FORMAT_MOD_LINEAR),
        "linear ARGB8888 must be advertised"
    );

    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = xdg_wm_base.get_xdg_surface(&surface, &qh, ());
    let _toplevel = xdg_surface.get_toplevel(&qh, ());
    surface.commit();
    conn.flush().unwrap();
    for _ in 0..20 {
        queue.roundtrip(&mut state).unwrap();
        if state.configure_serial.is_some() {
            break;
        }
    }
    assert!(state.configure_serial.is_some());

    let (width, height, stride) = (4u32, 3u32, 32u32);
    let (file, expected) = pattern_file(&dir, width, height, stride);
    let params = dmabuf.create_params(&qh, ());
    params.add(file.as_fd(), 0, 0, stride, 0, 0);
    params.create(
        width as i32,
        height as i32,
        FOURCC_ARGB8888,
        zwp_linux_buffer_params_v1::Flags::empty(),
    );
    conn.flush().unwrap();
    for _ in 0..30 {
        queue.roundtrip(&mut state).unwrap();
        if state.created.is_some() || state.failed {
            break;
        }
    }
    let buffer = state
        .created
        .take()
        .expect("server did not create wl_buffer");
    params.destroy();

    surface.attach(Some(&buffer), 0, 0);
    surface.damage(0, 0, width as i32, height as i32);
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
        "server did not publish a dmabuf frame"
    );
    let app = registry.list().into_iter().next().expect("app");
    let frame = app.latest.load_full().expect("frame");
    assert_eq!(frame.meta.width, width);
    assert_eq!(frame.meta.height, height);
    assert_eq!(frame.meta.format, litway_protocol::PixelFormat::Argb8888);
    assert_eq!(&frame.pixels[..], &expected[..]);

    drop(buffer);
    drop(_toplevel);
    drop(xdg_surface);
    drop(surface);
    drop(xdg_wm_base);
    drop(compositor);
    drop(dmabuf);
    drop(queue);
    drop(conn);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dmabuf_global_is_absent_when_disabled() {
    let dir = temp_dir("dmabuf-off");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle =
        start_with_dmabuf(listener, registry.clone(), AppConfig::default(), false).unwrap();

    let stream = UnixStream::connect(&path).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn).unwrap();
    let qh = queue.handle();
    let mut state = ClientState::default();
    queue.roundtrip(&mut state).unwrap();
    let bound: Result<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _> = globals.bind(&qh, 1..=3, ());
    assert!(bound.is_err(), "dmabuf global must be absent");

    drop(queue);
    drop(conn);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v4_feedback_provides_format_table() {
    let dir = temp_dir("dmabuf-feedback");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(listener, registry.clone(), AppConfig::default()).unwrap();

    let stream = UnixStream::connect(&path).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn).unwrap();
    let qh = queue.handle();
    let dmabuf: zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 = globals.bind(&qh, 4..=4, ()).unwrap();
    let mut state = ClientState::default();
    queue.roundtrip(&mut state).unwrap();
    assert!(
        state.formats.is_empty(),
        "v4 must use feedback instead of format/modifier events"
    );

    let feedback = dmabuf.get_default_feedback(&qh, ());
    conn.flush().unwrap();
    for _ in 0..50 {
        queue.roundtrip(&mut state).unwrap();
        if state.feedback_done {
            break;
        }
    }
    assert!(state.feedback_done, "feedback done event missing");

    let table = state.table.expect("format table");
    assert_eq!(table.len() % 16, 0);
    let pairs: Vec<(u32, u64)> = table
        .chunks_exact(16)
        .map(|chunk| {
            let format = u32::from_ne_bytes(chunk[0..4].try_into().unwrap());
            let modifier = u64::from_ne_bytes(chunk[8..16].try_into().unwrap());
            (format, modifier)
        })
        .collect();
    assert!(
        pairs
            .iter()
            .any(|(format, modifier)| *format == FOURCC_ARGB8888
                && *modifier == DRM_FORMAT_MOD_LINEAR),
        "feedback table must contain ARGB8888 + LINEAR"
    );
    assert_eq!(state.main_device.as_ref().map(Vec::len), Some(8));
    assert_eq!(state.target_device.as_ref().map(Vec::len), Some(8));
    let indices = state.indices.expect("tranche formats");
    assert_eq!(indices.len(), pairs.len() * 2);

    feedback.destroy();
    conn.flush().unwrap();
    drop(queue);
    drop(conn);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unsupported_modifier_reports_failed() {
    let dir = temp_dir("dmabuf-failed");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(listener, registry.clone(), AppConfig::default()).unwrap();

    let stream = UnixStream::connect(&path).unwrap();
    let conn = Connection::from_socket(stream).unwrap();
    let (globals, mut queue) = registry_queue_init::<ClientState>(&conn).unwrap();
    let qh = queue.handle();
    let dmabuf: zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 = globals.bind(&qh, 1..=3, ()).unwrap();
    let mut state = ClientState::default();
    queue.roundtrip(&mut state).unwrap();

    let (file, _) = pattern_file(&dir, 4, 1, 16);
    let params = dmabuf.create_params(&qh, ());
    params.add(file.as_fd(), 0, 0, 16, 0, 0x0100);
    params.create(
        4,
        1,
        FOURCC_ARGB8888,
        zwp_linux_buffer_params_v1::Flags::empty(),
    );
    conn.flush().unwrap();
    for _ in 0..30 {
        queue.roundtrip(&mut state).unwrap();
        if state.failed || state.created.is_some() {
            break;
        }
    }
    assert!(state.failed, "tiled modifier should fail");
    assert!(state.created.is_none());
    params.destroy();

    drop(dmabuf);
    drop(queue);
    drop(conn);
    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
