//! GPU 能力探测与 APP 沙盒环境注入。
//!
//! server 启动时扫描一次（在监听端口/创建 session 之前）：
//!
//! - DRM render/card 设备节点与 `/dev/nvidia*` 是否存在、当前用户是否可读写；
//! - Vulkan ICD（区分硬件驱动与 Lavapipe 等软件驱动）；
//! - VA-API 驱动（`*_drv_video.so`），用于硬件视频解码。
//!
//! 当前沙盒不做 namespace，设备节点与宿主共享；这里只校验权限并把
//! GPU 相关环境注入 APP。检测到设备但不可访问时给出组权限提示，避免
//! APP 拿到驱动却在打开设备时失败。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use nix::unistd::{AccessFlags, access};

/// GPU 厂商，用于选择 VA-API 驱动。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GpuKind {
    Intel,
    Amd,
    Nvidia,
    Other,
    Unknown,
}

impl GpuKind {
    /// 用于日志/HUD 的厂商名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Intel => "Intel",
            Self::Amd => "AMD",
            Self::Nvidia => "NVIDIA",
            Self::Other => "Other",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct GpuDevice {
    pub path: PathBuf,
    pub kind: GpuKind,
    /// true 表示 render node（`renderD*`），普通应用通常只需要它。
    pub render: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VaapiDriver {
    /// `LIBVA_DRIVER_NAME` 的取值，例如 `iHD`、`radeonsi`。
    pub name: String,
    pub path: PathBuf,
}

/// 一次启动内复用的 GPU 探测结果。
#[derive(Debug, Default, Clone)]
pub struct GpuProfile {
    /// 当前用户可读写的设备。
    pub devices: Vec<GpuDevice>,
    /// 存在但当前用户不可读写的设备；通常需要加入 render/video 组。
    pub blocked: Vec<PathBuf>,
    pub hardware_icds: Vec<PathBuf>,
    /// Lavapipe 等软件 Vulkan ICD；compositor 暂不支持 dmabuf 时用它兜底。
    pub software_icd: Option<PathBuf>,
    pub vaapi_drivers: Vec<VaapiDriver>,
}

/// 可注入探测路径，便于单元测试用临时目录模拟设备与驱动。
#[derive(Debug, Clone)]
pub struct DetectPaths {
    pub dev: PathBuf,
    pub sys_drm: PathBuf,
    pub icd_dirs: Vec<PathBuf>,
    pub vaapi_dirs: Vec<PathBuf>,
}

impl DetectPaths {
    pub fn system() -> Self {
        Self {
            dev: PathBuf::from("/dev"),
            sys_drm: PathBuf::from("/sys/class/drm"),
            icd_dirs: vec![
                PathBuf::from("/usr/share/vulkan/icd.d"),
                PathBuf::from("/etc/vulkan/icd.d"),
            ],
            vaapi_dirs: vec![
                PathBuf::from("/usr/lib/x86_64-linux-gnu/dri"),
                PathBuf::from("/usr/lib/aarch64-linux-gnu/dri"),
                PathBuf::from("/usr/lib/dri"),
            ],
        }
    }
}

impl GpuProfile {
    /// 用系统默认路径探测。
    pub fn detect() -> Self {
        Self::detect_with(&DetectPaths::system())
    }

    pub fn detect_with(paths: &DetectPaths) -> Self {
        let mut profile = Self::default();
        let mut seen_devices = BTreeSet::new();
        let mut seen_blocked = BTreeSet::new();

        // ---- DRM 设备：renderD* / card* ----
        let dri_dir = paths.dev.join("dri");
        let mut nodes: Vec<PathBuf> = fs::read_dir(&dri_dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .collect()
            })
            .unwrap_or_default();
        nodes.sort();
        for path in nodes {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let render = name.starts_with("renderD");
            if !render && !is_card_name(name) {
                continue;
            }
            if !accessible(&path) {
                if seen_blocked.insert(path.clone()) {
                    profile.blocked.push(path);
                }
                continue;
            }
            let mut kind = read_vendor(&paths.sys_drm.join(name));
            if kind == GpuKind::Unknown && render {
                // 部分内核只给 card* 暴露 device/vendor，renderD* 没有；
                // 主机只有一块 GPU 时按 card 的厂商补全。
                kind = single_card_vendor(&paths.sys_drm);
            }
            if seen_devices.insert(path.clone()) {
                profile.devices.push(GpuDevice { path, kind, render });
            }
        }

        // ---- NVIDIA 专有设备 ----
        let mut nvidia_nodes = vec![
            paths.dev.join("nvidiactl"),
            paths.dev.join("nvidia-modeset"),
            paths.dev.join("nvidia-uvm"),
        ];
        if let Ok(entries) = fs::read_dir(&paths.dev) {
            nvidia_nodes.extend(
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(is_nvidia_node)
                    }),
            );
        }
        nvidia_nodes.sort();
        for path in nvidia_nodes {
            if !path.exists() {
                continue;
            }
            if !accessible(&path) {
                if seen_blocked.insert(path.clone()) {
                    profile.blocked.push(path);
                }
                continue;
            }
            if seen_devices.insert(path.clone()) {
                profile.devices.push(GpuDevice {
                    path,
                    kind: GpuKind::Nvidia,
                    render: false,
                });
            }
        }

        // ---- Vulkan ICD ----
        for dir in &paths.icd_dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                if is_software_icd(&path) {
                    if profile.software_icd.as_ref().is_none_or(|old| path < *old) {
                        profile.software_icd = Some(path);
                    }
                } else {
                    profile.hardware_icds.push(path);
                }
            }
        }
        profile.hardware_icds.sort();
        profile.hardware_icds.dedup();

        // ---- VA-API 驱动 ----
        for dir in &paths.vaapi_dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                let Some(name) = vaapi_driver_name(&path) else {
                    continue;
                };
                if !profile
                    .vaapi_drivers
                    .iter()
                    .any(|driver| driver.name == name)
                {
                    profile.vaapi_drivers.push(VaapiDriver { name, path });
                }
            }
        }
        profile.vaapi_drivers.sort();

        profile
    }

    pub fn has_hardware(&self) -> bool {
        !self.devices.is_empty()
    }

    /// 选择与已探测厂商匹配的 VA-API 驱动。
    fn select_vaapi(&self) -> Option<&VaapiDriver> {
        let vendor = self
            .devices
            .iter()
            .map(|device| device.kind)
            .find(|kind| matches!(kind, GpuKind::Intel | GpuKind::Amd | GpuKind::Nvidia));
        let preferred: &[&str] = match vendor {
            Some(GpuKind::Intel) => &["iHD", "i965"],
            Some(GpuKind::Amd) => &["radeonsi", "r600"],
            Some(GpuKind::Nvidia) => &["nvidia", "nouveau"],
            _ => &[],
        };
        for name in preferred {
            if let Some(driver) = self
                .vaapi_drivers
                .iter()
                .find(|driver| driver.name.eq_ignore_ascii_case(name))
            {
                return Some(driver);
            }
        }
        // 厂商未知时若只有一种驱动，仍然可以尝试。
        (self.vaapi_drivers.len() == 1).then(|| &self.vaapi_drivers[0])
    }

    /// 生成注入 APP 的环境变量。
    ///
    /// `lookup` 用于读取 server 进程的环境；显式设置的值优先（运维可以
    /// 覆盖 GPU 选择）。compositor 已支持 linux-dmabuf v3（LINEAR），
    /// 有可访问 GPU 时优先注入硬件 Vulkan ICD，让 APP 走 GPU 渲染；无
    /// GPU 或权限不足时回退 Lavapipe。VA-API 环境用于硬件视频解码。
    pub fn sandbox_env(&self, lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
        let mut env = Vec::new();
        for key in [
            "VK_ICD_FILENAMES",
            "VK_DRIVER_FILES",
            "LIBVA_DRIVER_NAME",
            "LIBVA_DRIVERS_PATH",
            "LIBGL_ALWAYS_SOFTWARE",
            "MESA_LOADER_DRIVER_OVERRIDE",
        ] {
            if let Some(value) = lookup(key).filter(|value| !value.is_empty()) {
                env.push((key.to_string(), value));
            }
        }

        let vulkan_configured = env
            .iter()
            .any(|(key, _)| key == "VK_ICD_FILENAMES" || key == "VK_DRIVER_FILES");
        if !vulkan_configured && let Some(icd) = self.preferred_vulkan_icd() {
            env.push(("VK_ICD_FILENAMES".into(), path_string(icd)));
        }

        let vaapi_configured = env.iter().any(|(key, _)| key == "LIBVA_DRIVER_NAME");
        if self.has_hardware()
            && !vaapi_configured
            && let Some(driver) = self.select_vaapi()
        {
            env.push(("LIBVA_DRIVER_NAME".into(), driver.name.clone()));
            if !env.iter().any(|(key, _)| key == "LIBVA_DRIVERS_PATH")
                && let Some(dir) = driver.path.parent()
            {
                env.push(("LIBVA_DRIVERS_PATH".into(), path_string(dir)));
            }
        }

        env
    }

    /// 优先硬件 ICD；没有可访问 GPU 或没有硬件 ICD 时回退 Lavapipe。
    fn preferred_vulkan_icd(&self) -> Option<&PathBuf> {
        if self.has_hardware()
            && let Some(icd) = self.select_hardware_icd()
        {
            return Some(icd);
        }
        self.software_icd.as_ref()
    }

    fn select_hardware_icd(&self) -> Option<&PathBuf> {
        let vendor = self
            .devices
            .iter()
            .map(|device| device.kind)
            .find(|kind| matches!(kind, GpuKind::Intel | GpuKind::Amd | GpuKind::Nvidia));
        let preferred: &[&str] = match vendor {
            Some(GpuKind::Intel) => &["intel_icd"],
            Some(GpuKind::Amd) => &["radeon_icd"],
            Some(GpuKind::Nvidia) => &["nvidia_icd"],
            _ => &[],
        };
        for name in preferred {
            if let Some(icd) = self.hardware_icds.iter().find(|icd| {
                icd.file_name()
                    .and_then(|file| file.to_str())
                    .is_some_and(|file| file.contains(name))
            }) {
                return Some(icd);
            }
        }
        self.hardware_icds.first()
    }

    /// server 启动日志：清楚区分“没有 GPU”和“有 GPU 但不可访问”。
    pub fn log_startup(&self) {
        let devices: Vec<String> = self
            .devices
            .iter()
            .map(|device| format!("{} ({:?})", device.path.display(), device.kind))
            .collect();
        let blocked: Vec<String> = self
            .blocked
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        if self.devices.is_empty() && self.blocked.is_empty() {
            tracing::info!("no GPU device found; sandbox apps use software rendering");
        } else if self.devices.is_empty() {
            tracing::warn!(
                blocked = ?blocked,
                "GPU devices exist but are not accessible; add the server user to the render/video groups"
            );
        } else {
            tracing::info!(
                devices = ?devices,
                blocked = ?blocked,
                vaapi = ?self.vaapi_drivers,
                hardware_icds = ?self.hardware_icds,
                "GPU detected for sandbox"
            );
        }
    }
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn accessible(path: &Path) -> bool {
    access(path, AccessFlags::R_OK | AccessFlags::W_OK).is_ok()
}

fn is_card_name(name: &str) -> bool {
    name.strip_prefix("card")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn is_nvidia_node(name: &str) -> bool {
    matches!(name, "nvidiactl" | "nvidia-modeset" | "nvidia-uvm")
        || name
            .strip_prefix("nvidia")
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn read_vendor(sys_node: &Path) -> GpuKind {
    let raw = fs::read_to_string(sys_node.join("device/vendor"))
        .or_else(|_| fs::read_to_string(sys_node.join("vendor")))
        .unwrap_or_default();
    parse_vendor(&raw)
}

fn parse_vendor(raw: &str) -> GpuKind {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0x8086" => GpuKind::Intel,
        "0x1002" => GpuKind::Amd,
        "0x10de" => GpuKind::Nvidia,
        "" => GpuKind::Unknown,
        _ => GpuKind::Other,
    }
}

/// 当某块 GPU 只暴露 card* 的厂商信息时，按唯一的 card 厂商补全。
fn single_card_vendor(sys_drm: &Path) -> GpuKind {
    let Ok(entries) = fs::read_dir(sys_drm) else {
        return GpuKind::Unknown;
    };
    let mut kinds = BTreeSet::new();
    for entry in entries.filter_map(Result::ok) {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if is_card_name(&name) {
            kinds.insert(read_vendor(&entry.path()));
        }
    }
    if kinds.len() == 1 {
        kinds.into_iter().next().unwrap_or(GpuKind::Unknown)
    } else {
        GpuKind::Unknown
    }
}

fn is_software_icd(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.contains("lvp") || name.contains("swiftshader")
}

fn vaapi_driver_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix("_drv_video.so")?;
    (!stem.is_empty()).then(|| stem.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct Fixture {
        root: PathBuf,
        paths: DetectPaths,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "litway-gpu-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("dev/dri")).unwrap();
            fs::create_dir_all(root.join("sys/drm")).unwrap();
            fs::create_dir_all(root.join("icd")).unwrap();
            fs::create_dir_all(root.join("vaapi")).unwrap();
            let paths = DetectPaths {
                dev: root.join("dev"),
                sys_drm: root.join("sys/drm"),
                icd_dirs: vec![root.join("icd")],
                vaapi_dirs: vec![root.join("vaapi")],
            };
            Self { root, paths }
        }

        fn touch(&self, path: &Path) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"").unwrap();
        }

        fn intel_gpu(&self) {
            self.touch(&self.paths.dev.join("dri/renderD128"));
            self.touch(&self.paths.dev.join("dri/card0"));
            self.touch(&self.paths.sys_drm.join("card0/device/vendor"));
            fs::write(self.paths.sys_drm.join("card0/device/vendor"), "0x8086").unwrap();
            self.touch(&self.paths.icd_dirs[0].join("intel_icd.x86_64.json"));
            self.touch(&self.paths.icd_dirs[0].join("lvp_icd.x86_64.json"));
            self.touch(&self.paths.vaapi_dirs[0].join("i965_drv_video.so"));
            self.touch(&self.paths.vaapi_dirs[0].join("iHD_drv_video.so"));
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn detects_intel_drm_icd_and_vaapi() {
        let fixture = Fixture::new();
        fixture.intel_gpu();
        let profile = GpuProfile::detect_with(&fixture.paths);

        assert!(profile.has_hardware());
        assert!(profile.blocked.is_empty());
        let render = profile
            .devices
            .iter()
            .find(|device| device.render)
            .expect("render node");
        assert_eq!(render.kind, GpuKind::Intel);
        assert!(
            profile
                .hardware_icds
                .iter()
                .any(|icd| icd.to_string_lossy().contains("intel_icd"))
        );
        assert!(
            profile
                .software_icd
                .as_ref()
                .is_some_and(|icd| icd.to_string_lossy().contains("lvp_icd"))
        );
        assert_eq!(
            profile.select_vaapi().map(|driver| driver.name.as_str()),
            Some("iHD")
        );
    }

    #[test]
    fn env_prefers_hardware_vulkan_and_vaapi() {
        let fixture = Fixture::new();
        fixture.intel_gpu();
        let profile = GpuProfile::detect_with(&fixture.paths);
        let env = profile.sandbox_env(|_| None);

        let value = |key: &str| {
            env.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
        };
        assert!(
            value("VK_ICD_FILENAMES").is_some_and(|icd| icd.contains("intel_icd")),
            "有可访问 GPU 时应优先硬件 Vulkan ICD"
        );
        assert_eq!(value("LIBVA_DRIVER_NAME"), Some("iHD"));
        assert!(value("LIBVA_DRIVERS_PATH").is_some_and(|path| path.contains("vaapi")));
    }

    #[test]
    fn hardware_without_icd_falls_back_to_lavapipe() {
        let fixture = Fixture::new();
        fixture.intel_gpu();
        fs::remove_file(fixture.paths.icd_dirs[0].join("intel_icd.x86_64.json")).unwrap();
        let profile = GpuProfile::detect_with(&fixture.paths);
        let env = profile.sandbox_env(|_| None);
        assert!(
            env.iter()
                .find(|(key, _)| key == "VK_ICD_FILENAMES")
                .is_some_and(|(_, value)| value.contains("lvp_icd")),
            "没有硬件 ICD 时回退 Lavapipe"
        );
    }

    #[test]
    fn explicit_env_overrides_are_preserved() {
        let fixture = Fixture::new();
        fixture.intel_gpu();
        let profile = GpuProfile::detect_with(&fixture.paths);
        let env = profile.sandbox_env(|key| match key {
            "VK_ICD_FILENAMES" => Some("/custom/hw_icd.json".into()),
            "LIBVA_DRIVER_NAME" => Some("custom".into()),
            _ => None,
        });

        assert_eq!(
            env.iter()
                .find(|(key, _)| key == "VK_ICD_FILENAMES")
                .map(|(_, value)| value.as_str()),
            Some("/custom/hw_icd.json")
        );
        assert_eq!(
            env.iter()
                .find(|(key, _)| key == "LIBVA_DRIVER_NAME")
                .map(|(_, value)| value.as_str()),
            Some("custom")
        );
        assert_eq!(
            env.iter()
                .filter(|(key, _)| key == "VK_ICD_FILENAMES")
                .count(),
            1
        );
    }

    #[test]
    fn no_devices_means_software_only() {
        let fixture = Fixture::new();
        fixture.touch(&fixture.paths.icd_dirs[0].join("lvp_icd.json"));
        fixture.touch(&fixture.paths.vaapi_dirs[0].join("iHD_drv_video.so"));
        let profile = GpuProfile::detect_with(&fixture.paths);
        assert!(!profile.has_hardware());
        let env = profile.sandbox_env(|_| None);
        assert!(env.iter().any(|(key, _)| key == "VK_ICD_FILENAMES"));
        assert!(!env.iter().any(|(key, _)| key == "LIBVA_DRIVER_NAME"));
    }

    #[test]
    fn nvidia_nodes_are_detected() {
        let fixture = Fixture::new();
        fixture.touch(&fixture.paths.dev.join("nvidiactl"));
        fixture.touch(&fixture.paths.dev.join("nvidia0"));
        let profile = GpuProfile::detect_with(&fixture.paths);
        assert_eq!(profile.devices.len(), 2);
        assert!(
            profile
                .devices
                .iter()
                .all(|device| device.kind == GpuKind::Nvidia)
        );
    }
}
