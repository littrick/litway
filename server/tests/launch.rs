//! Launch 消息：server 接受命令并在沙盒配置下 spawn。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use litway_protocol::codec::{MAX_FRAME_BYTES, decode_control, read_framed, write_control};
use litway_protocol::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use litway_server::compositor::CompositorCmd;
use litway_server::session::SessionManager;
use litway_server::{AppConfig, AppRegistry, net::serve};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Duration, timeout};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "litway-launch-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn next_msg(stream: &mut TcpStream) -> ServerMsg {
    loop {
        let framed = timeout(Duration::from_secs(3), read_framed(stream, MAX_FRAME_BYTES))
            .await
            .expect("timed out")
            .expect("read");
        let msg = decode_control(&framed.body).expect("control");
        if !matches!(msg, ServerMsg::Traffic { .. } | ServerMsg::Metrics { .. }) {
            return msg;
        }
    }
}

#[tokio::test]
async fn launch_spawns_command_and_acknowledges() {
    let dir = temp_dir("ok");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let registry = Arc::new(AppRegistry::new());
    let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
    let sessions = Arc::new(SessionManager::new(
        dir.clone(),
        registry.clone(),
        AppConfig::default(),
        false,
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
            encode: None,
            width: None,
            height: None,
            fps: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        next_msg(&mut stream).await,
        ServerMsg::Welcome { .. }
    ));

    write_control(
        &mut stream,
        &ClientMsg::Launch {
            command: vec!["/bin/true".into()],
            tty: None,
            term: None,
        },
    )
    .await
    .unwrap();
    let mut session = None;
    let mut exited = false;
    for _ in 0..10 {
        match next_msg(&mut stream).await {
            ServerMsg::LaunchAccepted { session: id } => session = Some(id),
            ServerMsg::LaunchExited { code, .. } => {
                assert_eq!(code, Some(0));
                exited = true;
            }
            _ => break,
        }
        if session.is_some() && exited {
            break;
        }
    }
    let session = session.expect("LaunchAccepted missing");
    assert!(exited, "LaunchExited missing");
    assert!(sessions.runtime_dir(session).is_some());

    drop(stream);
    for _ in 0..100 {
        if sessions.runtime_dir(session).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        sessions.runtime_dir(session).is_none(),
        "session should be removed after disconnect"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn launch_is_rejected_when_disabled() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let registry = Arc::new(AppRegistry::new());
    let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
    tokio::spawn(serve(listener, registry, None, cmd_tx, None));

    let mut stream = TcpStream::connect(addr).await.unwrap();
    write_control(
        &mut stream,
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
    let _ = next_msg(&mut stream).await;
    write_control(
        &mut stream,
        &ClientMsg::Launch {
            command: vec!["/bin/true".into()],
            tty: None,
            term: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        next_msg(&mut stream).await,
        ServerMsg::Error { .. }
    ));
}
