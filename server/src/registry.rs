//! 每个 app 的共享状态。
//!
//! Wayland 线程写、TCP task 读；这里只放可廉价克隆的句柄，像素数据在 `Arc` 后面。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use arc_swap::ArcSwapOption;
use tokio::sync::watch;

use crate::compositor::CompositorCmd;
use crate::traffic::TrafficCounters;
use litway_protocol::{AppId, WindowId};

/// server 内部 client 标识；每个 TCP 连接一个。
pub type SessionId = u64;

// 兼容旧调用点：共享类型已经下沉到 protocol，但 server 内部与测试仍可从
// registry 引用。
pub use litway_protocol::{AppConfig, AppMeta, Frame};

/// 单个 toplevel 窗口的可变状态。
#[derive(Debug)]
pub struct WindowState {
    pub id: WindowId,
    pub app: AppId,
    pub title: Mutex<Option<String>>,
    pub config: Mutex<AppConfig>,
    pub latest: ArcSwapOption<Frame>,
    serial: AtomicU64,
}

impl WindowState {
    fn new(id: WindowId, app: AppId, config: AppConfig) -> Self {
        Self {
            id,
            app,
            title: Mutex::new(None),
            config: Mutex::new(config),
            latest: ArcSwapOption::empty(),
            serial: AtomicU64::new(0),
        }
    }

    pub fn next_serial(&self) -> u64 {
        self.serial.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// 单个 app 的可变状态。
#[derive(Debug)]
pub struct AppState {
    pub id: AppId,
    /// 该 app 属于哪个 client 会话；`None` 为 legacy/全局 app。
    pub owner: Option<SessionId>,
    /// 用于把动态配置送回该 app 所属的 compositor 线程。
    pub cmd_tx: Option<calloop::channel::Sender<CompositorCmd>>,
    pub meta: Mutex<AppMeta>,
    pub config: Mutex<AppConfig>,
    pub latest: ArcSwapOption<Frame>,
    pub serial: AtomicU64,
    pub windows: Mutex<BTreeMap<WindowId, Arc<WindowState>>>,
}

impl AppState {
    fn new(
        id: AppId,
        config: AppConfig,
        owner: Option<SessionId>,
        cmd_tx: Option<calloop::channel::Sender<CompositorCmd>>,
    ) -> Self {
        Self {
            id,
            owner,
            cmd_tx,
            meta: Mutex::new(AppMeta::default()),
            config: Mutex::new(config),
            latest: ArcSwapOption::empty(),
            serial: AtomicU64::new(0),
            windows: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn next_serial(&self) -> u64 {
        self.serial.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn add_window(&self, id: WindowId) -> Arc<WindowState> {
        let config = *self.config.lock().expect("app config poisoned");
        let window = Arc::new(WindowState::new(id, self.id, config));
        self.windows
            .lock()
            .expect("windows poisoned")
            .insert(id, window.clone());
        window
    }

    pub fn window(&self, id: WindowId) -> Option<Arc<WindowState>> {
        self.windows
            .lock()
            .expect("windows poisoned")
            .get(&id)
            .cloned()
    }

    pub fn windows(&self) -> Vec<Arc<WindowState>> {
        self.windows
            .lock()
            .expect("windows poisoned")
            .values()
            .cloned()
            .collect()
    }

    pub fn remove_window(&self, id: WindowId) {
        self.windows.lock().expect("windows poisoned").remove(&id);
    }
}

/// 所有 app 的注册表，同时承载 TCP 侧的变更通知。
pub struct AppRegistry {
    apps: RwLock<BTreeMap<AppId, Arc<AppState>>>,
    next_app: AtomicU64,
    next_window: AtomicU64,
    epoch: watch::Sender<u64>,
    pub traffic: Arc<TrafficCounters>,
}

impl AppRegistry {
    pub fn new() -> Self {
        let (epoch, _) = watch::channel(0);
        Self {
            apps: RwLock::new(BTreeMap::new()),
            next_app: AtomicU64::new(1),
            next_window: AtomicU64::new(1),
            epoch,
            traffic: Arc::new(TrafficCounters::default()),
        }
    }

    /// 全局唯一的 app id；多个 per-client compositor 共用。
    pub fn alloc_app_id(&self) -> AppId {
        self.next_app.fetch_add(1, Ordering::SeqCst)
    }

    pub fn alloc_window_id(&self) -> WindowId {
        self.next_window.fetch_add(1, Ordering::SeqCst)
    }

    pub fn traffic_snapshot(&self) -> litway_protocol::Traffic {
        self.traffic.snapshot()
    }

    pub fn traffic_latest(&self) -> Option<litway_protocol::Traffic> {
        self.traffic.latest()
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
        self.add_owned(id, config, None, None)
    }

    pub fn add_owned(
        &self,
        id: AppId,
        config: AppConfig,
        owner: Option<SessionId>,
        cmd_tx: Option<calloop::channel::Sender<CompositorCmd>>,
    ) -> Arc<AppState> {
        let state = Arc::new(AppState::new(id, config, owner, cmd_tx));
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

    pub fn find_window(&self, window: WindowId) -> Option<(Arc<AppState>, Arc<WindowState>)> {
        for app in self.list() {
            if let Some(window_state) = app.window(window) {
                return Some((app, window_state));
            }
        }
        None
    }

    pub fn remove_owner(&self, owner: SessionId) {
        self.apps
            .write()
            .expect("app registry poisoned")
            .retain(|_, app| app.owner != Some(owner));
        self.bump();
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
