//! Shared per-application state.
//!
//! The registry is written by the Wayland thread and read by TCP tasks. It only
//! contains cheap-to-clone handles; pixel data lives behind `Arc`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use arc_swap::ArcSwapOption;

use crate::protocol::{AppId, FrameMeta};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AppMeta {
    /// `xdg_toplevel.set_app_id`.
    pub app_id: Option<String>,
    /// `xdg_toplevel.set_title`.
    pub title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u16,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
        }
    }
}

/// A published frame: packed rows, 4 bytes per pixel.
#[derive(Debug, Clone)]
pub struct Frame {
    pub meta: FrameMeta,
    pub pixels: Arc<[u8]>,
}

/// Mutable state for one connected application.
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

#[derive(Debug, Default)]
pub struct AppRegistry {
    apps: RwLock<BTreeMap<AppId, Arc<AppState>>>,
}

impl AppRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&self, id: AppId, config: AppConfig) -> Arc<AppState> {
        let state = Arc::new(AppState::new(id, config));
        self.apps
            .write()
            .expect("app registry poisoned")
            .insert(id, state.clone());
        state
    }

    pub fn remove(&self, id: AppId) -> Option<Arc<AppState>> {
        self.apps
            .write()
            .expect("app registry poisoned")
            .remove(&id)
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
