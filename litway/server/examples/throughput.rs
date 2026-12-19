//! 协议吞吐 benchmark：registry 按目标 fps 发布合成帧，原始 TCP 客户端计数。
//!
//! 运行：
//!   cargo run --release --manifest-path litway/Cargo.toml --example throughput
//! 可选环境变量：
//!   BENCH_SECONDS=2  BENCH_WIDTH=...  （默认跑内置矩阵）

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use litway_protocol::codec::{
    MAX_FRAME_BYTES, decode_control, read_framed, split_frame, write_control,
};
use litway_protocol::{ClientMsg, FrameMeta, PROTOCOL_VERSION, PixelFormat, ServerMsg};
use litway_server::compositor::CompositorCmd;
use litway_server::net::serve;
use litway_server::registry::{AppConfig, AppRegistry, Frame};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{MissedTickBehavior, interval, timeout};

struct Result {
    width: u32,
    height: u32,
    fps: u16,
    duration: f64,
    published: u64,
    received: u64,
    payload_bytes: u64,
    wire_bytes: u64,
}

impl Result {
    fn row(&self) -> String {
        let secs = self.duration.max(0.001);
        let mbps = self.payload_bytes as f64 / 1e6 / secs;
        let wire_mbps = self.wire_bytes as f64 / 1e6 / secs;
        let achieved = self.received as f64 / secs;
        let theory = (self.width as f64 * self.height as f64 * 4.0 * self.fps as f64) / 1e6;
        let drop = if self.published == 0 {
            0.0
        } else {
            100.0 * (self.published - self.received) as f64 / self.published as f64
        };
        format!(
            "{:>5}x{:<5} {:>3}fps | 理论 {:>7.1} MB/s | 实测 {:>7.1} MB/s ({:>6.0} Mbps) | 达成 {:>5.1} fps | 收/发 {:>5}/{:<5} | 丢 {:>5.1}%",
            self.width,
            self.height,
            self.fps,
            theory,
            mbps,
            wire_mbps * 8.0,
            achieved,
            self.received,
            self.published,
            drop
        )
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let seconds: f64 = std::env::var("BENCH_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2.0);

    let mut cases = Vec::new();
    if let (Ok(w), Ok(h), Ok(fps)) = (
        std::env::var("BENCH_WIDTH"),
        std::env::var("BENCH_HEIGHT"),
        std::env::var("BENCH_FPS"),
    ) {
        cases.push((w.parse()?, h.parse()?, fps.parse()?));
    } else {
        for (w, h) in [
            (640, 480),
            (1280, 720),
            (1920, 1080),
            (2560, 1440),
            (3840, 2160),
        ] {
            let rates: &[u16] = if w >= 3840 {
                &[30]
            } else if w >= 2560 {
                &[30, 60]
            } else {
                &[15, 30, 60]
            };
            for fps in rates {
                cases.push((w, h, *fps));
            }
        }
    }

    println!("本地 loopback；全量帧、无压缩/差分；每例 {seconds:.1}s");
    println!("分辨率        fps | 吞吐 / 达成率");
    println!("{}", "-".repeat(120));
    for (w, h, fps) in cases {
        let r = bench_case(w, h, fps, seconds).await?;
        println!("{}", r.row());
    }
    Ok(())
}

async fn bench_case(width: u32, height: u32, fps: u16, seconds: f64) -> anyhow::Result<Result> {
    let pixel_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| io::Error::other("frame too large"))?;
    if pixel_len > u32::MAX as usize {
        anyhow::bail!("frame too large for protocol");
    }

    let registry = Arc::new(AppRegistry::new());
    let app = registry.add(1, AppConfig { width, height, fps });
    let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(serve(listener, registry.clone(), None, cmd_tx, None));

    let mut stream = TcpStream::connect(addr).await?;
    stream.set_nodelay(true)?;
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
    .await?;
    let welcome = read_framed(&mut stream, MAX_FRAME_BYTES).await?;
    let _: ServerMsg = decode_control(&welcome.body)?;

    let published = Arc::new(AtomicU64::new(0));
    let pixels: Arc<Vec<u8>> = Arc::new(vec![0u8; pixel_len]);
    let publisher = {
        let registry = registry.clone();
        let app = app.clone();
        let published = published.clone();
        let pixels = pixels.clone();
        tokio::spawn(async move {
            let mut ticker = interval(Duration::from_secs_f64(1.0 / fps as f64));
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            // 吃掉 interval 的立即首 tick，避免 2s 窗口多算一帧。
            ticker.tick().await;
            let deadline = Instant::now() + Duration::from_secs_f64(seconds);
            let mut serial = 0u64;
            while Instant::now() < deadline {
                ticker.tick().await;
                serial += 1;
                let meta = FrameMeta {
                    app: 1,
                    window: 0,
                    serial,
                    width,
                    height,
                    format: PixelFormat::Xrgb8888,
                    transform: 0,
                    scale: 1,
                    pixel_len: pixel_len as u32,
                    codec: litway_protocol::FrameCodec::Raw,
                };
                app.latest
                    .store(Some(Arc::new(Frame::cpu(meta, pixels.clone()))));
                registry.bump();
                published.fetch_add(1, Ordering::Relaxed);
            }
        })
    };

    let start = Instant::now();
    let reader_deadline = start + Duration::from_secs_f64(seconds + 1.0);
    let mut received = 0u64;
    let mut payload_bytes = 0u64;
    let mut wire_bytes = 0u64;
    let mut last_frame_at = start;

    loop {
        let remaining = reader_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match timeout(remaining, read_framed(&mut stream, MAX_FRAME_BYTES)).await {
            Ok(Ok(framed)) => {
                wire_bytes += 5 + framed.body.len() as u64;
                if framed.kind == 1
                    && let Ok((meta, _pixels)) = split_frame(&framed.body)
                {
                    received += 1;
                    payload_bytes += meta.pixel_len as u64;
                    last_frame_at = Instant::now();
                }
            }
            _ => break,
        }
    }

    let duration = last_frame_at.saturating_duration_since(start).as_secs_f64();
    publisher.abort();
    server.abort();

    Ok(Result {
        width,
        height,
        fps,
        duration,
        published: published.load(Ordering::Relaxed),
        received,
        payload_bytes,
        wire_bytes,
    })
}
