//! 基于 `unshare` 的每 client 沙盒。
//!
//! server 不直接 `unsafe` 操作子进程：它启动 `litway-sandbox-exec`，由该
//! 帮助程序建立 user/mount/ipc/uts/net namespace、搭最小根文件系统，再
//! `execve` 目标命令。
//!
//! 当前 v1 不做 PID namespace（需要 fork/clone）；先完成 mount/user/net 隔离。
//! 沙盒默认无网络、无 GPU；GPU/网络需要显式开启。

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use litway_protocol::TerminalSize;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::pty::{Winsize, openpty};
use nix::sched::{CloneFlags, unshare};
use nix::sys::prctl;
use nix::sys::signal::Signal;
use nix::unistd::{
    Gid, Uid, chdir, execvp, getegid, geteuid, getgid, getpid, getuid, pivot_root, sethostname,
    setresgid, setresuid,
};

/// 沙盒实现。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxKind {
    /// 仅测试/开发：直接 exec，不做隔离。
    None,
    /// unshare 沙盒（生产目标）。
    Unshare,
}

/// 启动一个沙盒进程所需的全部参数。
#[derive(Debug, Clone)]
pub struct SandboxSpec {
    pub kind: SandboxKind,
    pub runtime_dir: PathBuf,
    pub wayland_display: String,
    /// 额外只读 bind 的目录（例如 demo_app 所在目录）。
    pub ro_binds: Vec<PathBuf>,
    pub allow_net: bool,
    pub allow_dri: bool,
    /// 额外注入的环境变量（例如 GPU/软件渲染选择）。
    pub env: Vec<(String, String)>,
    pub command: Vec<String>,
}

impl SandboxSpec {
    pub fn validate(&self) -> Result<(), String> {
        if self.command.is_empty() {
            return Err("sandbox command is empty".into());
        }
        if self.command.iter().any(|arg| arg.contains('\0')) {
            return Err("sandbox command contains NUL".into());
        }
        if !self.runtime_dir.is_absolute() {
            return Err("sandbox runtime_dir must be absolute".into());
        }
        if !self.runtime_dir.exists() {
            return Err(format!(
                "sandbox runtime_dir does not exist: {}",
                self.runtime_dir.display()
            ));
        }
        for path in &self.ro_binds {
            if !path.is_absolute() {
                return Err(format!("ro_bind must be absolute: {}", path.display()));
            }
            if !path.exists() {
                return Err(format!("ro_bind does not exist: {}", path.display()));
            }
        }
        Ok(())
    }

    /// `litway-sandbox-exec` 的参数（不含程序名）。
    pub fn helper_args(&self) -> Vec<String> {
        let mut args = vec![
            "--runtime".into(),
            self.runtime_dir.display().to_string(),
            "--wayland-display".into(),
            self.wayland_display.clone(),
        ];
        for path in &self.ro_binds {
            args.push("--ro-bind".into());
            args.push(path.display().to_string());
        }
        if self.allow_net {
            args.push("--allow-net".into());
        }
        if self.allow_dri {
            args.push("--allow-dri".into());
        }
        for (key, value) in &self.env {
            args.push("--env".into());
            args.push(format!("{key}={value}"));
        }
        args.push("--".into());
        args.extend(self.command.iter().cloned());
        args
    }
}

/// worker 进程路径：优先环境变量，其次与 server 同目录。
pub fn sandbox_exec_path() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os("LITWAY_SANDBOX_EXEC") {
        return Ok(PathBuf::from(path));
    }
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("current exe has no parent"))?;
    Ok(dir.join("litway-sandbox-exec"))
}

/// 启动结果：child 加上可选的 PTY master。
pub struct Spawned {
    pub child: tokio::process::Child,
    pub pty_master: Option<OwnedFd>,
}

/// 启动沙盒进程。返回值是 helper 的 child；helper 会 exec 成目标 app。
///
/// `tty` 为 `Some` 时分配 PTY，slave 作为 stdin/stdout/stderr，子进程成为
/// session leader 并取得控制终端；`None` 时使用普通管道。
pub async fn spawn(spec: &SandboxSpec, tty: Option<TerminalSize>) -> io::Result<Spawned> {
    spec.validate()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

    let mut command = match spec.kind {
        SandboxKind::None => {
            let mut command = tokio::process::Command::new(&spec.command[0]);
            command.args(&spec.command[1..]);
            command.env_clear();
            command
                .env("XDG_RUNTIME_DIR", &spec.runtime_dir)
                .env("WAYLAND_DISPLAY", &spec.wayland_display)
                .env("HOME", "/tmp")
                .env("TMPDIR", "/tmp")
                .env("PATH", "/usr/local/bin:/usr/bin:/bin");
            for (key, value) in &spec.env {
                command.env(key, value);
            }
            command
        }
        SandboxKind::Unshare => {
            let helper = sandbox_exec_path()?;
            let mut command = tokio::process::Command::new(helper);
            command.args(spec.helper_args());
            command
        }
    };

    let mut pty_master = None;
    if let Some(size) = tty {
        let winsize = Winsize {
            ws_row: if size.rows == 0 { 24 } else { size.rows },
            ws_col: if size.cols == 0 { 80 } else { size.cols },
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pair = openpty(Some(&winsize), None)
            .map_err(|error| io::Error::from_raw_os_error(error as i32))?;
        let slave_in = pair.slave.try_clone()?;
        let slave_out = pair.slave.try_clone()?;
        command
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(pair.slave));
        // setsid 后把 fd 0 设为控制终端；之后 PTY 的行规程会把 Ctrl-C
        // 转成 SIGINT 发给前台进程组。
        unsafe {
            command.pre_exec(|| {
                nix::unistd::setsid()
                    .map_err(|error| io::Error::from_raw_os_error(error as i32))?;
                let rc = nix::libc::ioctl(0, nix::libc::TIOCSCTTY, 0);
                if rc < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        pty_master = Some(pair.master);
    } else {
        // stdio 由 server 通过私有协议转发到 client，不能继承 server 的终端。
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }

    tracing::info!(?spec.env, kind = ?spec.kind, pty = pty_master.is_some(), "spawn sandbox command");
    // spawn 与 track 必须原子，避免 reaper 把刚退出/刚 spawn 的直接子进程
    // 当成孤儿回收，导致 tokio 的 wait 拿不到退出码。
    let guard = crate::reaper::spawn_guard();
    let child = command.spawn()?;
    crate::reaper::track(child.id());
    drop(guard);
    Ok(Spawned { child, pty_master })
}

/// 在 helper 进程内执行实际的 namespace/mount 设置并 exec 目标。
///
/// 成功后不返回；失败打印错误并以 127 退出。
pub fn exec_unshare(spec: &SandboxSpec) -> ! {
    if let Err(error) = spec.validate() {
        eprintln!("litway-sandbox-exec: {error}");
        std::process::exit(127);
    }

    match setup_and_exec(spec) {
        Ok(()) => unreachable!("execvp returned without exec"),
        Err(error) => {
            eprintln!("litway-sandbox-exec: {error}");
            std::process::exit(127);
        }
    }
}

fn setup_and_exec(spec: &SandboxSpec) -> Result<(), String> {
    // 1. user namespace：非 root 时把当前 uid/gid 映射成 namespace 内 0。
    if geteuid().as_raw() != 0 {
        unshare(CloneFlags::CLONE_NEWUSER).map_err(|e| format!("unshare user: {e}"))?;
        fs::write("/proc/self/setgroups", "deny").map_err(|e| format!("write setgroups: {e}"))?;
        fs::write("/proc/self/uid_map", format!("0 {} 1\n", getuid().as_raw()))
            .map_err(|e| format!("write uid_map: {e}"))?;
        fs::write("/proc/self/gid_map", format!("0 {} 1\n", getgid().as_raw()))
            .map_err(|e| format!("write gid_map: {e}"))?;
        setresgid(Gid::from_raw(0), Gid::from_raw(0), Gid::from_raw(0))
            .map_err(|e| format!("setresgid: {e}"))?;
        setresuid(Uid::from_raw(0), Uid::from_raw(0), Uid::from_raw(0))
            .map_err(|e| format!("setresuid: {e}"))?;
    } else {
        // root 测试路径：仍然保留原 gid 映射语义，不额外降权。
        let _ = getegid();
    }

    // 2. mount/ipc/uts；默认再隔离 net。
    let mut flags = CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWIPC | CloneFlags::CLONE_NEWUTS;
    if !spec.allow_net {
        flags |= CloneFlags::CLONE_NEWNET;
    }
    unshare(flags).map_err(|e| format!("unshare namespaces: {e}"))?;
    let _ = sethostname("litway-sandbox");

    // 3. 让本 namespace 的 mount 传播不影响宿主。
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    )
    .map_err(|e| format!("make / private: {e}"))?;

    // 4. 搭最小根文件系统。
    let root = PathBuf::from(format!("/tmp/litway-sandbox-{}", getpid().as_raw()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).map_err(|e| format!("create root {}: {e}", root.display()))?;
    mount(
        Some("tmpfs"),
        &root,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=755"),
    )
    .map_err(|e| format!("mount root tmpfs: {e}"))?;

    for path in ["/usr", "/etc"] {
        let source = Path::new(path);
        if source.exists() {
            bind_ro(&root, source)?;
        }
    }
    // 常见发行版的兼容 symlink；/usr 已 bind。
    for (link, target) in [
        ("bin", "usr/bin"),
        ("sbin", "usr/sbin"),
        ("lib", "usr/lib"),
        ("lib64", "usr/lib64"),
    ] {
        let link_path = root.join(link);
        if !link_path.exists() && root.join(target).exists() {
            symlink(target, &link_path).map_err(|e| format!("symlink {link}: {e}"))?;
        }
    }

    let dev = root.join("dev");
    fs::create_dir_all(&dev).map_err(|e| format!("create /dev: {e}"))?;
    mount(
        Some("tmpfs"),
        &dev,
        Some("tmpfs"),
        MsFlags::MS_NOSUID,
        Some("mode=755"),
    )
    .map_err(|e| format!("mount /dev tmpfs: {e}"))?;
    for node in ["/dev/null", "/dev/zero", "/dev/random", "/dev/urandom"] {
        bind_file(Path::new(node), &dev)?;
    }
    if spec.allow_dri {
        let source = Path::new("/dev/dri");
        if source.exists() {
            bind_tree(&dev, source)?;
        }
    }

    let proc_dir = root.join("proc");
    fs::create_dir_all(&proc_dir).map_err(|e| format!("create /proc: {e}"))?;
    mount(
        Some("proc"),
        &proc_dir,
        Some("proc"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        Some("hidepid=2"),
    )
    .map_err(|e| format!("mount /proc: {e}"))?;

    let tmp = root.join("tmp");
    fs::create_dir_all(&tmp).map_err(|e| format!("create /tmp: {e}"))?;
    mount(
        Some("tmpfs"),
        &tmp,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=1777"),
    )
    .map_err(|e| format!("mount /tmp tmpfs: {e}"))?;

    // 5. 只把这个会话的 runtime 与显式允许的 app 目录挂进来。
    bind_rw(&root, &spec.runtime_dir)?;
    for path in &spec.ro_binds {
        bind_ro(&root, path)?;
    }

    // 6. pivot_root 到新根。
    let old_root = root.join(".oldroot");
    fs::create_dir_all(&old_root).map_err(|e| format!("create oldroot: {e}"))?;
    pivot_root(&root, &old_root).map_err(|e| format!("pivot_root: {e}"))?;
    chdir("/").map_err(|e| format!("chdir /: {e}"))?;
    umount2("/.oldroot", MntFlags::MNT_DETACH).map_err(|e| format!("umount oldroot: {e}"))?;
    let _ = fs::remove_dir("/.oldroot");

    // 7. 最小环境；不继承 server 的敏感变量。
    clear_env();
    set_env("XDG_RUNTIME_DIR", &spec.runtime_dir.display().to_string());
    set_env("WAYLAND_DISPLAY", &spec.wayland_display);
    set_env("HOME", "/tmp");
    set_env("TMPDIR", "/tmp");
    set_env("XDG_CACHE_HOME", "/tmp/.cache");
    set_env("XDG_CONFIG_HOME", "/tmp/.config");
    set_env("PATH", "/usr/local/bin:/usr/bin:/bin");
    for (key, value) in &spec.env {
        set_env(key, value);
    }

    prctl::set_pdeathsig(Signal::SIGTERM).map_err(|e| format!("set_pdeathsig: {e}"))?;
    prctl::set_no_new_privs().map_err(|e| format!("set_no_new_privs: {e}"))?;

    // 8. exec。
    let program =
        CString::new(spec.command[0].clone()).map_err(|_| "command contains NUL".to_string())?;
    let argv: Vec<CString> = spec
        .command
        .iter()
        .map(|arg| CString::new(arg.as_str()).map_err(|_| "command contains NUL".to_string()))
        .collect::<Result<_, _>>()?;
    let argv_refs: Vec<&std::ffi::CStr> = argv.iter().map(|arg| arg.as_c_str()).collect();
    let error = execvp(&program, &argv_refs).expect_err("execvp returned without executing");
    Err(format!("execvp {}: {error}", spec.command[0]))
}

fn bind_ro(root: &Path, source: &Path) -> Result<(), String> {
    let target = root.join(source.strip_prefix("/").unwrap_or(source));
    fs::create_dir_all(&target).map_err(|e| format!("create {}: {e}", target.display()))?;
    mount(
        Some(source),
        &target,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )
    .map_err(|e| format!("bind {}: {e}", source.display()))?;
    mount(
        None::<&str>,
        &target,
        None::<&str>,
        MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_RDONLY | MsFlags::MS_NOSUID,
        None::<&str>,
    )
    .map_err(|e| format!("remount ro {}: {e}", source.display()))?;
    Ok(())
}

fn bind_rw(root: &Path, source: &Path) -> Result<(), String> {
    let target = root.join(source.strip_prefix("/").unwrap_or(source));
    fs::create_dir_all(&target).map_err(|e| format!("create {}: {e}", target.display()))?;
    mount(
        Some(source),
        &target,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )
    .map_err(|e| format!("bind rw {}: {e}", source.display()))?;
    mount(
        None::<&str>,
        &target,
        None::<&str>,
        MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        None::<&str>,
    )
    .map_err(|e| format!("remount rw {}: {e}", source.display()))?;
    Ok(())
}

fn bind_file(source: &Path, dev: &Path) -> Result<(), String> {
    if !source.exists() {
        return Ok(());
    }
    let target = dev.join(source.file_name().unwrap_or_default());
    fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&target)
        .map_err(|e| format!("create {}: {e}", target.display()))?;
    mount(
        Some(source),
        &target,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|e| format!("bind {}: {e}", source.display()))?;
    Ok(())
}

fn bind_tree(parent: &Path, source: &Path) -> Result<(), String> {
    let target = parent.join(source.file_name().unwrap_or_default());
    fs::create_dir_all(&target).map_err(|e| format!("create {}: {e}", target.display()))?;
    mount(
        Some(source),
        &target,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )
    .map_err(|e| format!("bind {}: {e}", source.display()))?;
    Ok(())
}

fn clear_env() {
    let keys: Vec<_> = std::env::vars_os().map(|(key, _)| key).collect();
    for key in keys {
        // SAFETY：helper 是单线程的，exec 前修改环境是安全的。
        unsafe { std::env::remove_var(key) };
    }
}

fn set_env(key: &str, value: &str) {
    // SAFETY：同上，helper 单线程。
    unsafe { std::env::set_var(key, value) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(command: Vec<&str>) -> SandboxSpec {
        SandboxSpec {
            kind: SandboxKind::Unshare,
            runtime_dir: PathBuf::from("/tmp"),
            wayland_display: "wayland-0".into(),
            ro_binds: Vec::new(),
            allow_net: false,
            allow_dri: false,
            env: Vec::new(),
            command: command.into_iter().map(str::to_string).collect(),
        }
    }

    #[test]
    fn rejects_empty_command() {
        assert!(spec(Vec::new()).validate().is_err());
    }

    #[test]
    fn rejects_relative_runtime() {
        let mut spec = spec(vec!["/bin/true"]);
        spec.runtime_dir = PathBuf::from("tmp");
        assert!(spec.validate().is_err());
    }

    #[test]
    fn helper_args_are_argv_only() {
        let mut spec = spec(vec!["/bin/echo", "hello world"]);
        spec.ro_binds = vec![PathBuf::from("/tmp")];
        let args = spec.helper_args();
        assert!(args.contains(&"--runtime".to_string()));
        assert!(args.contains(&"--ro-bind".to_string()));
        assert!(args.contains(&"hello world".to_string()));
        assert!(!args.iter().any(|arg| arg.contains("sh -c")));
    }
}
