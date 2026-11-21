//! client 侧按 app 保存最新帧。
//!
//! reader 整帧替换 `ArcSwapOption`，截图/控制读取同一份 `Arc`，不会看到半帧。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use arc_swap::{ArcSwap, ArcSwapOption};

use litway_protocol::{AppConfig, AppId, AppMeta, ClientMsg, Frame, Traffic, WindowId};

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

/// 单个 toplevel 窗口在 client 侧的状态。
#[derive(Debug)]
pub struct WindowSlot {
    pub app: AppId,
    pub title: Mutex<Option<String>>,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub latest: ArcSwapOption<Frame>,
}

impl WindowSlot {
    fn new(app: AppId, title: Option<String>, width: u32, height: u32) -> Self {
        Self {
            app,
            title: Mutex::new(title),
            width: AtomicU32::new(width),
            height: AtomicU32::new(height),
            latest: ArcSwapOption::empty(),
        }
    }

    pub fn title(&self) -> Option<String> {
        self.title.lock().expect("window title poisoned").clone()
    }

    pub fn size(&self) -> (u32, u32) {
        (
            self.width.load(Ordering::Relaxed),
            self.height.load(Ordering::Relaxed),
        )
    }
}

/// 所有已知 app/window 的最新帧 + 最近一次流量快照。
#[derive(Debug)]
pub struct ClientState {
    apps: RwLock<BTreeMap<AppId, Arc<AppSlot>>>,
    windows: RwLock<BTreeMap<WindowId, Arc<WindowSlot>>>,
    input_tx: Mutex<Option<tokio::sync::mpsc::Sender<ClientMsg>>>,
    traffic: ArcSwap<Traffic>,
    traffic_epoch: AtomicU64,
}

impl Default for ClientState {
    fn default() -> Self {
        Self {
            apps: RwLock::new(BTreeMap::new()),
            windows: RwLock::new(BTreeMap::new()),
            input_tx: Mutex::new(None),
            traffic: ArcSwap::from_pointee(Traffic::default()),
            traffic_epoch: AtomicU64::new(0),
        }
    }
}

impl ClientState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open_window(
        &self,
        window: WindowId,
        app: AppId,
        title: Option<String>,
        width: u32,
        height: u32,
    ) -> Arc<WindowSlot> {
        let mut windows = self.windows.write().expect("client state poisoned");
        if let Some(slot) = windows.get(&window) {
            *slot.title.lock().expect("window title poisoned") = title;
            slot.width.store(width, Ordering::Relaxed);
            slot.height.store(height, Ordering::Relaxed);
            return slot.clone();
        }
        let slot = Arc::new(WindowSlot::new(app, title, width, height));
        windows.insert(window, slot.clone());
        slot
    }

    pub fn window(&self, window: WindowId) -> Option<Arc<WindowSlot>> {
        self.windows
            .read()
            .expect("client state poisoned")
            .get(&window)
            .cloned()
    }

    pub fn windows(&self) -> Vec<(WindowId, Arc<WindowSlot>)> {
        self.windows
            .read()
            .expect("client state poisoned")
            .iter()
            .map(|(id, slot)| (*id, slot.clone()))
            .collect()
    }

    pub fn remove_window(&self, window: WindowId) -> Option<Arc<WindowSlot>> {
        self.windows
            .write()
            .expect("client state poisoned")
            .remove(&window)
    }

    pub fn remove_app_windows(&self, app: AppId) {
        self.windows
            .write()
            .expect("client state poisoned")
            .retain(|_, slot| slot.app != app);
    }

    pub fn set_input_sender(&self, tx: tokio::sync::mpsc::Sender<ClientMsg>) {
        *self.input_tx.lock().expect("input sender poisoned") = Some(tx);
    }

    pub fn send_input(&self, msg: ClientMsg) {
        let guard = self.input_tx.lock().expect("input sender poisoned");
        if let Some(tx) = guard.as_ref() {
            let _ = tx.try_send(msg);
        }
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
