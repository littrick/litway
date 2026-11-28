use litway_client::net::connect;
use litway_protocol::codec::{MAX_FRAME_BYTES, decode_control, read_framed, write_control};
use litway_protocol::{ClientMsg, ErrorCode, PROTOCOL_VERSION, ServerMsg};
use tokio::net::TcpListener;

#[tokio::test]
async fn client_completes_hello_welcome() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let framed = read_framed(&mut stream, MAX_FRAME_BYTES).await.unwrap();
        let msg: ClientMsg = decode_control(&framed.body).unwrap();
        match msg {
            ClientMsg::Hello {
                version, encode, ..
            } => {
                assert_eq!(version, PROTOCOL_VERSION);
                // client 的 --encode 必须原样带到握手。
                assert_eq!(encode, Some(true));
            }
            other => panic!("unexpected {other:?}"),
        }
        write_control(
            &mut stream,
            &ServerMsg::Welcome {
                version: PROTOCOL_VERSION,
            },
        )
        .await
        .unwrap();
    });

    let _stream = connect(&addr.to_string(), None, Some(true))
        .await
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn client_surfaces_server_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_framed(&mut stream, MAX_FRAME_BYTES).await.unwrap();
        write_control(
            &mut stream,
            &ServerMsg::Error {
                code: ErrorCode::Unauthorized,
                message: "bad token".into(),
            },
        )
        .await
        .unwrap();
    });

    let error = connect(&addr.to_string(), Some("wrong".into()), None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Unauthorized"));
    server.await.unwrap();
}
