//! SF：client stdio 与 APP stdio 直通。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use litway_protocol::codec::{
    KIND_CONTROL, KIND_STDIO, MAX_FRAME_BYTES, STDIO_STDERR, STDIO_STDIN, STDIO_STDOUT,
    decode_control, read_framed, split_stdio, write_control, write_stdio,
};
use litway_protocol::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use litway_server::compositor::CompositorCmd;
use litway_server::sandbox::SandboxKind;
use litway_server::session::SessionManager;
use litway_server::{AppConfig, AppRegistry, net::serve};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Duration, timeout};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("litway-stdio-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

enum Incoming {
    Msg(ServerMsg),
    Stdio(u8, Vec<u8>),
}

async fn read_incoming(stream: &mut TcpStream) -> Incoming {
    let framed = timeout(Duration::from_secs(3), read_framed(stream, MAX_FRAME_BYTES))
        .await
        .expect("timed out")
        .expect("read");
    match framed.kind {
        KIND_CONTROL => Incoming::Msg(decode_control(&framed.body).expect("control")),
        KIND_STDIO => {
            let (stream, data) = split_stdio(&framed.body).expect("stdio");
            Incoming::Stdio(stream, data.to_vec())
        }
        other => panic!("unexpected kind {other}"),
    }
}

#[tokio::test]
async fn app_stdio_is_relayed_both_ways() {
    let dir = temp_dir("relay");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let registry = Arc::new(AppRegistry::new());
    let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
    let sessions = Arc::new(SessionManager::new(
        dir.clone(),
        registry.clone(),
        AppConfig::default(),
        SandboxKind::None,
        Vec::new(),
        false,
        false,
        Vec::new(),
        vec!["/bin/true".into()],
    ));
    tokio::spawn(serve(
        listener,
        registry,
        None,
        cmd_tx,
        Some(sessions.clone()),
    ));

    let mut stream = TcpStream::connect(addr).await.unwrap();
    write_control(
        &mut stream,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_incoming(&mut stream).await,
        Incoming::Msg(ServerMsg::Welcome { .. })
    ));

    write_control(
        &mut stream,
        &ClientMsg::Launch {
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf out; printf err >&2; IFS= read -r line; printf 'got:%s' \"$line\"".into(),
            ],
            tty: None,
            term: None,
        },
    )
    .await
    .unwrap();
    write_stdio(&mut stream, STDIO_STDIN, b"hello\n")
        .await
        .unwrap();

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exited = None;
    for _ in 0..30 {
        match read_incoming(&mut stream).await {
            Incoming::Stdio(STDIO_STDOUT, data) => stdout.extend_from_slice(&data),
            Incoming::Stdio(STDIO_STDERR, data) => stderr.extend_from_slice(&data),
            Incoming::Stdio(stream, _) => panic!("unexpected stdio stream {stream}"),
            Incoming::Msg(ServerMsg::LaunchExited { code, .. }) => {
                exited = Some(code);
                break;
            }
            Incoming::Msg(_) => {}
        }
    }

    assert_eq!(String::from_utf8_lossy(&stdout), "outgot:hello");
    assert_eq!(String::from_utf8_lossy(&stderr), "err");
    assert_eq!(exited, Some(Some(0)));

    drop(stream);
    for _ in 0..100 {
        if sessions.runtime_dir(1).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}
