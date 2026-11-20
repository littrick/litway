use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use litway::client::net::{connect, read_loop};
use litway::client::store::ClientState;
use litway::client::wayland_dump::WaylandDump;
use litway::protocol::codec::{
    MAX_FRAME_BYTES, decode_control, read_framed, write_control, write_wayland,
};
use litway::protocol::{ClientMsg, PROTOCOL_VERSION, ServerMsg, WaylandDir, WaylandMeta};
use tokio::net::TcpListener;

fn meta(app: u64, dir: WaylandDir, seq: u64, len: usize) -> WaylandMeta {
    WaylandMeta {
        app,
        dir,
        seq,
        len: len as u32,
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("litway-wl-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn counters_are_per_app_and_direction() {
    let dump = WaylandDump::new();
    dump.on_chunk(&meta(1, WaylandDir::C2s, 0, 3), b"aaa");
    dump.on_chunk(&meta(1, WaylandDir::S2c, 0, 3), b"bbb");
    dump.on_chunk(&meta(1, WaylandDir::C2s, 1, 3), b"ccc");
    dump.on_chunk(&meta(1, WaylandDir::C2s, 3, 3), b"ddd");
    dump.on_chunk(&meta(2, WaylandDir::C2s, 0, 3), b"eee");

    assert_eq!(dump.received(), 5);
    assert_eq!(dump.gaps(), 1);
}

#[tokio::test]
async fn client_receives_wayland_chunks_and_detects_gap() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let hello = read_framed(&mut stream, MAX_FRAME_BYTES).await.unwrap();
        let _: ClientMsg = decode_control(&hello.body).unwrap();
        write_control(
            &mut stream,
            &ServerMsg::Welcome {
                version: PROTOCOL_VERSION,
            },
        )
        .await
        .unwrap();
        write_control(&mut stream, &ServerMsg::AppOpened { app: 1 })
            .await
            .unwrap();

        let first = b"first";
        write_wayland(
            &mut stream,
            &meta(1, WaylandDir::C2s, 0, first.len()),
            first,
        )
        .await
        .unwrap();
        let second = b"second";
        write_wayland(
            &mut stream,
            &meta(1, WaylandDir::C2s, 3, second.len()),
            second,
        )
        .await
        .unwrap();
    });

    let dir = temp_dir("recv");
    let stream = connect(&addr.to_string(), None, true).await.unwrap();
    let state = Arc::new(ClientState::new());
    let dump = Arc::new(WaylandDump::new_with_dump(dir.clone(), 0));
    let reader = tokio::spawn(read_loop(stream, state, dump.clone()));

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if dump.received() == 2 && dump.gaps() == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("wayland chunks were not counted");

    server.await.unwrap();
    reader.await.unwrap().unwrap();

    let dumped = std::fs::read(dir.join("app-1-c2s.bin")).unwrap();
    assert_eq!(dumped, b"firstsecond");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dump_is_split_by_app_and_direction() {
    let dir = temp_dir("split");
    let dump = WaylandDump::new_with_dump(dir.clone(), 0);
    dump.on_chunk(&meta(1, WaylandDir::C2s, 0, 3), b"c2s");
    dump.on_chunk(&meta(1, WaylandDir::S2c, 0, 3), b"s2c");

    assert_eq!(std::fs::read(dir.join("app-1-c2s.bin")).unwrap(), b"c2s");
    assert_eq!(std::fs::read(dir.join("app-1-s2c.bin")).unwrap(), b"s2c");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dump_respects_max_bytes() {
    let dir = temp_dir("limit");
    let dump = WaylandDump::new_with_dump(dir.clone(), 4);
    dump.on_chunk(&meta(1, WaylandDir::C2s, 0, 6), b"abcdef");
    dump.on_chunk(&meta(1, WaylandDir::C2s, 1, 3), b"ghi");

    assert_eq!(std::fs::read(dir.join("app-1-c2s.bin")).unwrap(), b"abcd");
    let _ = std::fs::remove_dir_all(&dir);
}
