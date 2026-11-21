//! 回收孤儿/孙进程留下的僵尸。
//!
//! 容器里 server 常作为 PID 1；APP 派生的子进程退出后会被 reparent 到
//! server，但 tokio 只等待直接子进程，孤儿会一直保持 `<defunct>`。
//! 这里把 server 设为 child subreaper，并定期扫描 `/proc` 回收未被
//! 直接 `Child::wait` 跟踪的僵尸。

use std::collections::HashSet;
use std::fs;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::Duration;

use nix::sys::prctl;
use nix::sys::wait::{WaitPidFlag, waitpid};
use nix::unistd::Pid;

/// 直接子进程 pid；这些由 tokio `Child::wait` 回收，reaper 不碰。
static TRACKED: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
/// spawn + track 与 reaper 扫描互斥，避免刚 spawn 的子进程被误回收。
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

fn tracked() -> &'static Mutex<HashSet<i32>> {
    TRACKED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// 持有期间 reaper 不会扫描/回收。
#[allow(dead_code)] // 字段只用于保持锁的生命周期
pub struct SpawnGuard(MutexGuard<'static, ()>);

pub fn spawn_guard() -> SpawnGuard {
    SpawnGuard(SPAWN_LOCK.lock().unwrap_or_else(|error| error.into_inner()))
}

/// 标记直接子进程；应在 `spawn()` 后立刻调用。
pub fn track(pid: Option<u32>) {
    if let Some(pid) = pid {
        tracked()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(pid as i32);
    }
}

/// 直接子进程已被 tokio 回收，不再保护。
pub fn untrack(pid: i32) {
    if pid > 0 {
        tracked()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&pid);
    }
}

fn is_tracked(pid: i32) -> bool {
    tracked()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains(&pid)
}

/// 设为 child subreaper：孤儿子进程会 reparent 到 server。
pub fn enable_subreaper() {
    if let Err(error) = prctl::set_child_subreaper(true) {
        tracing::warn!(%error, "failed to set child subreaper");
    }
}

/// 启动后台回收线程；进程生命周期内常驻。
pub fn start() {
    let spawned = thread::Builder::new()
        .name("litway-reaper".into())
        .spawn(|| {
            loop {
                reap_orphans();
                thread::sleep(Duration::from_millis(500));
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "failed to start child reaper");
    }
}

/// 扫描并回收本进程名下、未被跟踪的僵尸。
pub fn reap_orphans() {
    let _guard = SPAWN_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let me = std::process::id() as i32;
    let Ok(entries) = fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((state, ppid)) = parse_stat(&stat) else {
            continue;
        };
        if state == 'Z' && ppid == me && !is_tracked(pid) {
            let _ = waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG));
            tracing::debug!(pid, "reaped orphan zombie");
        }
    }
}

/// `/proc/<pid>/stat` 的 comm 可能包含空格/括号，从最后一个 `)` 之后解析。
fn parse_stat(stat: &str) -> Option<(char, i32)> {
    let rest = stat.get(stat.rfind(')')? + 1..)?.trim_start();
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse().ok()?;
    Some((state, ppid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_with_spaces_in_comm() {
        let line = "123 (a b) S 1 123 123 0 -1 4194560";
        assert_eq!(parse_stat(line), Some(('S', 1)));
    }
}
