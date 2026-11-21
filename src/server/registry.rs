//! 每个 app 的共享状态。
//!
//! Wayland 线程写、TCP task 读；这里只放可廉价克隆的句柄，像素数据在 `Arc` 后面。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use arc_swap::ArcSwapOption;
use tokio::sync::watch;

use crate::protocol::AppId;
use crate::server::traffic::TrafficCounters;

// 兼容旧调用点：共享类型已经下沉到 protocol，但 server 内部与测试仍可从
// registry 引用。
pub use crate::protocol::{AppConfig, AppMeta, Frame};

/// 单个 app 的可变状态。
#[derive(Debug)]
pub struct AppState {
    pub id: AppId,
    pub meta: Mutex<AppMeta>,
    pub config: Mutex<AppConfig>,
    pub latest: ArcSwapOption<Frame>,
    pub serial: AtomicU64,
}

impl AppState {
    fn new(id: AppId, config: AppConfig) -> Self {
        Self {
            id,
            meta: Mutex::new(AppMeta::default()),
            config: Mutex::new(config),
            latest: ArcSwapOption::empty(),
            serial: AtomicU64::new(0),
        }
    }

    pub fn next_serial(&self) -> u64 {
        self.serial.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// 所有 app 的注册表，同时承载 TCP 侧的变更通知。
pub struct AppRegistry {
    apps: RwLock<BTreeMap<AppId, Arc<AppState>>>,
    epoch: watch::Sender<u64>,
    pub traffic: Arc<TrafficCounters>,
}

impl AppRegistry {
    pub fn new() -> Self {
        let (epoch, _) = watch::channel(0);
        Self {
            apps: RwLock::new(BTreeMap::new()),
            epoch,
            traffic: Arc::new(TrafficCounters::default()),
        }
    }

    pub fn traffic_snapshot(&self) -> crate::protocol::Traffic {
        self.traffic.snapshot()
    }

    /// 标记 app 列表/元信息/配置/帧发生变化。
    pub fn bump(&self) {
        self.epoch
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.epoch.subscribe()
    }

    pub fn add(&self, id: AppId, config: AppConfig) -> Arc<AppState> {
        let state = Arc::new(AppState::new(id, config));
        self.apps
            .write()
            .expect("app registry poisoned")
            .insert(id, state.clone());
        self.bump();
        state
    }

    pub fn remove(&self, id: AppId) -> Option<Arc<AppState>> {
        let removed = self
            .apps
            .write()
            .expect("app registry poisoned")
            .remove(&id);
        if removed.is_some() {
            self.bump();
        }
        removed
    }

    pub fn get(&self, id: AppId) -> Option<Arc<AppState>> {
        self.apps
            .read()
            .expect("app registry poisoned")
            .get(&id)
            .cloned()
    }

    pub fn list(&self) -> Vec<Arc<AppState>> {
        self.apps
            .read()
            .expect("app registry poisoned")
            .values()
            .cloned()
            .collect()
    }

    pub fn ids(&self) -> Vec<AppId> {
        self.apps
            .read()
            .expect("app registry poisoned")
            .keys()
            .copied()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.apps.read().expect("app registry poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for AppRegistry {
    fn default() -> Self {
        Self::new()
    }
}
