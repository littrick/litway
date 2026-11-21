//! server 侧流量计数。
//!
//! - app ↔ server：relay 在本地 Wayland socket 上累计收到的字节；
//! - client ↔ server：TCP reader/writer 累计私有协议字节；
//! - server ↔ 系统/硬件：读取 Linux `/proc/self/io` 的 read_bytes/write_bytes。
//!
//! 计数器是进程级累计值；调用方按需做差分。

use std::sync::atomic::{AtomicU64, Ordering};

use crate::protocol::Traffic;

#[derive(Debug, Default)]
pub struct TrafficCounters {
    app_to_server: AtomicU64,
    server_to_app: AtomicU64,
    client_to_server: AtomicU64,
    server_to_client: AtomicU64,
}

impl TrafficCounters {
    pub fn add_app_to_server(&self, bytes: u64) {
        self.app_to_server.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_server_to_app(&self, bytes: u64) {
        self.server_to_app.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_client_to_server(&self, bytes: u64) {
        self.client_to_server.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_server_to_client(&self, bytes: u64) {
        self.server_to_client.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> Traffic {
        let (system_read, system_write) = system_io();
        Traffic {
            app_to_server: self.app_to_server.load(Ordering::Relaxed),
            server_to_app: self.server_to_app.load(Ordering::Relaxed),
            client_to_server: self.client_to_server.load(Ordering::Relaxed),
            server_to_client: self.server_to_client.load(Ordering::Relaxed),
            system_read,
            system_write,
        }
    }
}

/// Linux 进程 I/O 计数；非 Linux 返回 0。
fn system_io() -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        let Ok(text) = std::fs::read_to_string("/proc/self/io") else {
            return (0, 0);
        };
        let mut read = 0;
        let mut write = 0;
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("read_bytes:") {
                read = value.trim().parse().unwrap_or(0);
            } else if let Some(value) = line.strip_prefix("write_bytes:") {
                write = value.trim().parse().unwrap_or(0);
            }
        }
        (read, write)
    }
    #[cfg(not(target_os = "linux"))]
    {
        (0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_accumulate() {
        let traffic = TrafficCounters::default();
        traffic.add_app_to_server(3);
        traffic.add_app_to_server(4);
        traffic.add_server_to_app(5);
        traffic.add_client_to_server(6);
        traffic.add_server_to_client(7);

        let snapshot = traffic.snapshot();
        assert_eq!(snapshot.app_to_server, 7);
        assert_eq!(snapshot.server_to_app, 5);
        assert_eq!(snapshot.client_to_server, 6);
        assert_eq!(snapshot.server_to_client, 7);
    }
}
