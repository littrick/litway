//! SF：PTY 下的 Ctrl-C 进程控制。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use litway_protocol::codec::{
    KIND_CONTROL, KIND_STDIO, MAX_FRAME_BYTES, STDIO_STDIN, decode_control, read_framed,
    split_stdio, write_control, write_stdio,
};
use litway_protocol::{ClientMsg, PROTOCOL_VERSION, ServerMsg, TerminalSize};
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
    let dir = std::env::temp_dir().join(format!("litway-pty-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

enum Incoming {
    Msg(ServerMsg),
    Stdio(u8, Vec<u8>),
}

async fn read_incoming(stream: &mut TcpStream) -> Incoming {
    let framed = timeout(Duration::from_secs(5), read_framed(stream, MAX_FRAME_BYTES))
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
async fn ctrl_c_is_delivered_to_app_process_group() {
    let dir = temp_dir("ctrlc");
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
                "trap 'printf caught; exit 42' INT; trap 'printf resized' WINCH; printf 'term:%s;' \"$TERM\"; printf ready; while :; do sleep 1; done".into(),
            ],
            tty: Some(TerminalSize { rows: 24, cols: 80 }),
            term: Some("xterm-256color".into()),
        },
    )
    .await
    .unwrap();

    let mut stdout = Vec::new();
    // 先等 APP 在 PTY 里跑起来。
    loop {
        match read_incoming(&mut stream).await {
            Incoming::Stdio(1, data) => {
                stdout.extend_from_slice(&data);
                if stdout.windows(5).any(|window| window == b"ready") {
                    break;
                }
            }
            Incoming::Stdio(stream, _) => panic!("unexpected stdio stream {stream}"),
            Incoming::Msg(ServerMsg::Error { message, .. }) => {
                panic!("server error: {message}");
            }
            Incoming::Msg(_) => {}
        }
    }

    assert!(
        String::from_utf8_lossy(&stdout).contains("term:xterm-256color"),
        "TERM was not forwarded: {:?}",
        String::from_utf8_lossy(&stdout)
    );

    // 窗口变化应更新 winsize 并触发 SIGWINCH。
    write_control(
        &mut stream,
        &ClientMsg::TerminalResize {
            rows: 40,
            cols: 100,
        },
    )
    .await
    .unwrap();
    loop {
        match read_incoming(&mut stream).await {
            Incoming::Stdio(1, data) => {
                stdout.extend_from_slice(&data);
                if stdout.windows(7).any(|window| window == b"resized") {
                    break;
                }
            }
            Incoming::Stdio(stream, _) => panic!("unexpected stdio stream {stream}"),
            Incoming::Msg(ServerMsg::Error { message, .. }) => {
                panic!("server error: {message}");
            }
            Incoming::Msg(_) => {}
        }
    }

    // 原始终端下 Ctrl-C 就是 0x03；PTY 行规程应把它变成 SIGINT。
    write_stdio(&mut stream, STDIO_STDIN, &[0x03])
        .await
        .unwrap();

    let mut code = None;
    for _ in 0..50 {
        match read_incoming(&mut stream).await {
            Incoming::Stdio(1, data) => stdout.extend_from_slice(&data),
            Incoming::Stdio(stream, _) => panic!("unexpected stdio stream {stream}"),
            Incoming::Msg(ServerMsg::LaunchExited { code: status, .. }) => {
                code = status;
                break;
            }
            Incoming::Msg(ServerMsg::Error { message, .. }) => {
                panic!("server error: {message}");
            }
            Incoming::Msg(_) => {}
        }
    }

    let text = String::from_utf8_lossy(&stdout);
    assert!(text.contains("caught"), "trap output missing: {text:?}");
    assert_eq!(code, Some(42));

    drop(stream);
    for _ in 0..100 {
        if sessions.runtime_dir(1).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}
