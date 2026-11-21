//! client 侧按 app 保存最新帧。
//!
//! reader 整帧替换 `ArcSwapOption`，截图/控制读取同一份 `Arc`，不会看到半帧。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use arc_swap::{ArcSwap, ArcSwapOption};

use litway_protocol::{AppConfig, AppId, AppMeta, Frame, Traffic};

#[derive(Debug)]
pub struct AppSlot {
    pub meta: Mutex<AppMeta>,
    pub config: Mutex<AppConfig>,
    pub latest: ArcSwapOption<Frame>,
}

impl AppSlot {
    fn new() -> Self {
        Self {
            meta: Mutex::new(AppMeta::default()),
            config: Mutex::new(AppConfig::default()),
            latest: ArcSwapOption::empty(),
        }
    }
}

/// 所有已知 app 的最新帧 + 最近一次流量快照。
#[derive(Debug)]
pub struct ClientState {
    apps: RwLock<BTreeMap<AppId, Arc<AppSlot>>>,
    traffic: ArcSwap<Traffic>,
    traffic_epoch: AtomicU64,
}

impl Default for ClientState {
    fn default() -> Self {
        Self {
            apps: RwLock::new(BTreeMap::new()),
            traffic: ArcSwap::from_pointee(Traffic::default()),
            traffic_epoch: AtomicU64::new(0),
        }
    }
}

impl ClientState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_traffic(&self, traffic: Traffic) {
        self.traffic.store(Arc::new(traffic));
        self.traffic_epoch.fetch_add(1, Ordering::Release);
    }

    pub fn traffic(&self) -> Traffic {
        *self.traffic.load_full()
    }

    pub fn traffic_epoch(&self) -> u64 {
        self.traffic_epoch.load(Ordering::Acquire)
    }

    /// 返回已有 slot；没有则创建。
    pub fn open(&self, app: AppId) -> Arc<AppSlot> {
        let mut apps = self.apps.write().expect("client state poisoned");
        if let Some(slot) = apps.get(&app) {
            return slot.clone();
        }
        let slot = Arc::new(AppSlot::new());
        apps.insert(app, slot.clone());
        slot
    }

    pub fn get(&self, app: AppId) -> Option<Arc<AppSlot>> {
        self.apps
            .read()
            .expect("client state poisoned")
            .get(&app)
            .cloned()
    }

    pub fn remove(&self, app: AppId) -> Option<Arc<AppSlot>> {
        self.apps
            .write()
            .expect("client state poisoned")
            .remove(&app)
    }

    pub fn list(&self) -> Vec<(AppId, Arc<AppSlot>)> {
        self.apps
            .read()
            .expect("client state poisoned")
            .iter()
            .map(|(id, slot)| (*id, slot.clone()))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.apps.read().expect("client state poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
