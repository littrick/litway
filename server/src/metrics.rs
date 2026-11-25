//! Metrics 的采样窗口速度计算。

use std::collections::BTreeMap;
use std::time::Duration;

use litway_protocol::{AppMetrics, Metrics, SessionMetrics, WindowMetrics};

/// 用前后两次累计快照计算 per-session/app/window 速度。
pub fn with_rates(previous: &Metrics, current: &Metrics, elapsed: Duration) -> Metrics {
    let seconds = elapsed.as_secs_f64();
    if seconds <= 0.0 {
        return current.clone();
    }

    let previous_sessions: BTreeMap<u64, &SessionMetrics> = previous
        .sessions
        .iter()
        .map(|item| (item.session, item))
        .collect();
    let previous_apps: BTreeMap<u64, &AppMetrics> =
        previous.apps.iter().map(|item| (item.app, item)).collect();

    let mut out = current.clone();
    for session in &mut out.sessions {
        if let Some(prev) = previous_sessions.get(&session.session) {
            session.app_to_server_bps = bps(session.app_to_server, prev.app_to_server, seconds);
            session.server_to_app_bps = bps(session.server_to_app, prev.server_to_app, seconds);
            session.client_to_server_bps =
                bps(session.client_to_server, prev.client_to_server, seconds);
            session.server_to_client_bps =
                bps(session.server_to_client, prev.server_to_client, seconds);
            session.frame_bytes_bps = bps(session.frame_bytes, prev.frame_bytes, seconds);
            session.fps_milli = fps_milli(session.frames_published, prev.frames_published, seconds);
        }
    }

    for app in &mut out.apps {
        if let Some(prev) = previous_apps.get(&app.app) {
            app.app_to_server_bps = bps(app.app_to_server, prev.app_to_server, seconds);
            app.server_to_app_bps = bps(app.server_to_app, prev.server_to_app, seconds);
            app.frame_bytes_bps = bps(app.frame_bytes, prev.frame_bytes, seconds);
            app.fps_milli = fps_milli(app.frames_published, prev.frames_published, seconds);
            let previous_windows: BTreeMap<u64, &WindowMetrics> = prev
                .windows
                .iter()
                .map(|window| (window.window, window))
                .collect();
            for window in &mut app.windows {
                if let Some(prev) = previous_windows.get(&window.window) {
                    window.frame_bytes_bps = bps(window.frame_bytes, prev.frame_bytes, seconds);
                    window.fps_milli =
                        fps_milli(window.frames_published, prev.frames_published, seconds);
                    window.encoded_fps_milli =
                        fps_milli(window.frames_encoded, prev.frames_encoded, seconds);
                    window.encode_busy_pm =
                        busy_pm(window.encode_busy_us, prev.encode_busy_us, seconds);
                }
            }
        }
    }

    out
}

fn bps(current: u64, previous: u64, seconds: f64) -> u64 {
    let delta = current.saturating_sub(previous) as f64;
    (delta / seconds) as u64
}

fn fps_milli(current: u64, previous: u64, seconds: f64) -> u32 {
    let delta = current.saturating_sub(previous) as f64;
    (delta / seconds * 1000.0).min(u32::MAX as f64) as u32
}

/// 忙碌累计时间 → 采样窗口内的千分比（1000 = 100%）。
fn busy_pm(current_us: u64, previous_us: u64, seconds: f64) -> u32 {
    let delta = current_us.saturating_sub(previous_us) as f64;
    (delta / (seconds * 1_000_000.0) * 1000.0)
        .max(0.0)
        .min(u32::MAX as f64) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use litway_protocol::{AppMetrics, SessionMetrics, WindowMetrics};

    fn window(frames: u64, bytes: u64) -> WindowMetrics {
        WindowMetrics {
            window: 1,
            app: 1,
            frames_published: frames,
            frame_bytes: bytes,
            ..WindowMetrics::default()
        }
    }

    #[test]
    fn computes_window_and_app_rates() {
        let previous = Metrics {
            sessions: vec![SessionMetrics {
                session: 1,
                frames_published: 10,
                frame_bytes: 1000,
                ..SessionMetrics::default()
            }],
            apps: vec![AppMetrics {
                app: 1,
                owner: Some(1),
                frames_published: 10,
                frame_bytes: 1000,
                windows: vec![window(10, 1000)],
                ..AppMetrics::default()
            }],
        };
        let current = Metrics {
            sessions: vec![SessionMetrics {
                session: 1,
                frames_published: 30,
                frame_bytes: 3000,
                ..SessionMetrics::default()
            }],
            apps: vec![AppMetrics {
                app: 1,
                owner: Some(1),
                frames_published: 30,
                frame_bytes: 3000,
                windows: vec![window(30, 3000)],
                ..AppMetrics::default()
            }],
        };

        let rates = with_rates(&previous, &current, Duration::from_secs(2));
        assert_eq!(rates.sessions[0].fps_milli, 10_000);
        assert_eq!(rates.sessions[0].frame_bytes_bps, 1000);
        assert_eq!(rates.apps[0].windows[0].fps_milli, 10_000);
        assert_eq!(rates.apps[0].windows[0].frame_bytes_bps, 1000);
    }

    #[test]
    fn computes_encode_output_rate_and_busy() {
        fn metrics(frames_encoded: u64, encode_busy_us: u64) -> Metrics {
            Metrics {
                apps: vec![AppMetrics {
                    app: 1,
                    windows: vec![WindowMetrics {
                        window: 1,
                        frames_encoded,
                        encode_busy_us,
                        ..WindowMetrics::default()
                    }],
                    ..AppMetrics::default()
                }],
                ..Metrics::default()
            }
        }

        // 2 秒内多编码 20 帧、编码线程忙 200ms：10fps、10% busy。
        let rates = with_rates(
            &metrics(10, 20_000),
            &metrics(30, 220_000),
            Duration::from_secs(2),
        );
        let window = &rates.apps[0].windows[0];
        assert_eq!(window.encoded_fps_milli, 10_000);
        assert_eq!(window.encode_busy_pm, 100);
    }
}
