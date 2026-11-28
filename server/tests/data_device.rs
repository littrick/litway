//! `wl_data_device_manager` 剪贴板链路：两个 client 之间复制/粘贴。

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use litway_server::{AppConfig, AppRegistry, start};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::unistd::pipe;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_registry, wl_seat,
};
use wayland_client::{Connection, Dispatch, QueueHandle};

/// 复制方：收到 server 的 send 事件后把内容写进 fd。
#[derive(Default)]
struct CopyState {
    sent: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for CopyState {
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

impl Dispatch<wl_seat::WlSeat, ()> for CopyState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_seat::WlSeat,
        _event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for CopyState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_data_device_manager::WlDataDeviceManager,
        _event: wl_data_device_manager::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for CopyState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_data_device::WlDataDevice,
        _event: wl_data_device::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }

    fn event_created_child(
        opcode: u16,
        qhandle: &QueueHandle<Self>,
    ) -> std::sync::Arc<dyn wayland_client::backend::ObjectData> {
        match opcode {
            // wl_data_device.data_offer
            0 => qhandle.make_data::<wl_data_offer::WlDataOffer, ()>(()),
            _ => panic!("unexpected wl_data_device child opcode {opcode}"),
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for CopyState {
    fn event(
        state: &mut Self,
        _proxy: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let wl_data_source::Event::Send { fd, .. } = event {
            let mut file = std::fs::File::from(fd);
            let _ = file.write_all(b"litway clipboard");
            state.sent = true;
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for CopyState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_data_offer::WlDataOffer,
        _event: wl_data_offer::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

/// 粘贴方：收到 selection 后向 server 请求数据。
#[derive(Default)]
struct PasteState {
    offer: Option<wl_data_offer::WlDataOffer>,
    offered_mimes: Vec<String>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for PasteState {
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

impl Dispatch<wl_seat::WlSeat, ()> for PasteState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_seat::WlSeat,
        _event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for PasteState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_data_device_manager::WlDataDeviceManager,
        _event: wl_data_device_manager::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for PasteState {
    fn event(
        state: &mut Self,
        _proxy: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => state.offer = Some(id),
            wl_data_device::Event::Selection { id } => {
                if let Some(offer) = id {
                    state.offer = Some(offer);
                }
            }
            _ => {}
        }
    }

    fn event_created_child(
        opcode: u16,
        qhandle: &QueueHandle<Self>,
    ) -> std::sync::Arc<dyn wayland_client::backend::ObjectData> {
        match opcode {
            0 => qhandle.make_data::<wl_data_offer::WlDataOffer, ()>(()),
            _ => panic!("unexpected wl_data_device child opcode {opcode}"),
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for PasteState {
    fn event(
        state: &mut Self,
        _proxy: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            state.offered_mimes.push(mime_type);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for PasteState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_data_source::WlDataSource,
        _event: wl_data_source::Event,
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
fn clipboard_roundtrip_between_clients() {
    let dir = temp_dir("data-device");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(listener, registry.clone(), AppConfig::default()).unwrap();

    // 复制方：创建 data source、声明文本 mime 并 set_selection。
    let copy_stream = UnixStream::connect(&path).unwrap();
    let copy_conn = Connection::from_socket(copy_stream).unwrap();
    let (copy_globals, mut copy_queue) = registry_queue_init::<CopyState>(&copy_conn).unwrap();
    let copy_qh = copy_queue.handle();
    let copy_manager: wl_data_device_manager::WlDataDeviceManager =
        copy_globals.bind(&copy_qh, 1..=1, ()).unwrap();
    let copy_seat: wl_seat::WlSeat = copy_globals.bind(&copy_qh, 1..=5, ()).unwrap();
    let source = copy_manager.create_data_source(&copy_qh, ());
    source.offer("text/plain;charset=utf-8".to_string());
    source.offer("text/plain".to_string());
    let copy_device = copy_manager.get_data_device(&copy_seat, &copy_qh, ());
    copy_device.set_selection(Some(&source), 1);
    copy_conn.flush().unwrap();

    // 处理 server 发来的 wl_data_source.send，把内容写进 pipe。
    let mut copy_state = CopyState::default();
    for _ in 0..20 {
        copy_queue.roundtrip(&mut copy_state).unwrap();
        if copy_state.sent {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(copy_state.sent, "server 没有请求剪贴板内容");

    assert!(
        wait_until(
            || registry.clipboard_content().is_some(),
            Duration::from_secs(3)
        ),
        "server 没有缓存剪贴板内容"
    );
    let content = registry.clipboard_content().unwrap();
    assert_eq!(content.data, b"litway clipboard");
    assert_eq!(content.mime, "text/plain;charset=utf-8");

    // 粘贴方：绑定 data device 后应立刻收到 selection，再 receive 内容。
    let paste_stream = UnixStream::connect(&path).unwrap();
    let paste_conn = Connection::from_socket(paste_stream).unwrap();
    let (paste_globals, mut paste_queue) = registry_queue_init::<PasteState>(&paste_conn).unwrap();
    let paste_qh = paste_queue.handle();
    let paste_manager: wl_data_device_manager::WlDataDeviceManager =
        paste_globals.bind(&paste_qh, 1..=1, ()).unwrap();
    let paste_seat: wl_seat::WlSeat = paste_globals.bind(&paste_qh, 1..=5, ()).unwrap();
    let paste_device = paste_manager.get_data_device(&paste_seat, &paste_qh, ());

    let mut paste_state = PasteState::default();
    for _ in 0..20 {
        paste_queue.roundtrip(&mut paste_state).unwrap();
        if paste_state.offer.is_some() {
            break;
        }
    }
    let offer = paste_state.offer.clone().expect("没有收到 selection/offer");
    assert!(
        paste_state
            .offered_mimes
            .iter()
            .any(|mime| mime == "text/plain;charset=utf-8"),
        "offer 未声明文本 mime: {:?}",
        paste_state.offered_mimes
    );

    let (read_fd, write_fd) = pipe().unwrap();
    offer.receive(
        "text/plain;charset=utf-8".to_string(),
        write_fd.as_fd(),
    );
    paste_conn.flush().unwrap();
    drop(write_fd);

    let mut file = std::fs::File::from(read_fd);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut data = Vec::new();
    let mut buf = [0u8; 256];
    while Instant::now() < deadline {
        let mut fds = [PollFd::new(file.as_fd(), PollFlags::POLLIN)];
        let timeout = PollTimeout::try_from(Duration::from_millis(100)).unwrap();
        if poll(&mut fds, timeout).unwrap_or(0) == 0 {
            continue;
        }
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(count) => data.extend_from_slice(&buf[..count]),
            Err(_) => break,
        }
    }
    assert_eq!(data, b"litway clipboard");

    // 清空 selection 后缓存同步清空。
    copy_device.set_selection(None, 2);
    copy_conn.flush().unwrap();
    assert!(
        wait_until(
            || registry.clipboard_content().is_none(),
            Duration::from_secs(3)
        ),
        "清空 selection 后缓存未清空"
    );

    drop(offer);
    drop(paste_device);
    drop(paste_seat);
    drop(paste_manager);
    drop(paste_queue);
    drop(paste_conn);
    drop(source);
    drop(copy_device);
    drop(copy_seat);
    drop(copy_manager);
    drop(copy_queue);
    drop(copy_conn);

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
