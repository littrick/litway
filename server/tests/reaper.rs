//! SF：孤儿僵尸回收。

use std::process::Command;
use std::thread;
use std::time::Duration;

use litway_server::reaper;
use nix::errno::Errno;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

fn zombie_pid() -> i32 {
    let child = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .expect("spawn child");
    let pid = child.id() as i32;
    // std::process::Child 的 Drop 不会 wait；让 reaper 负责回收。
    drop(child);
    thread::sleep(Duration::from_millis(300));
    pid
}

#[test]
fn reaps_untracked_but_skips_tracked_children() {
    // 未跟踪的僵尸应被回收。
    let orphan = zombie_pid();
    reaper::reap_orphans();
    assert_eq!(
        waitpid(Pid::from_raw(orphan), Some(WaitPidFlag::WNOHANG)),
        Err(Errno::ECHILD),
        "untracked zombie should be reaped"
    );

    // 跟踪中的直接子进程留给 tokio/调用者 wait。
    let tracked = zombie_pid();
    reaper::track(Some(tracked as u32));
    reaper::reap_orphans();
    assert!(
        matches!(
            waitpid(Pid::from_raw(tracked), Some(WaitPidFlag::WNOHANG)),
            Ok(WaitStatus::Exited(_, 0))
        ),
        "tracked child must not be reaped by reaper"
    );
    reaper::untrack(tracked);
}
