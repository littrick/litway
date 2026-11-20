use std::collections::BTreeSet;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use litway::server::{AppConfig, AppRegistry, start};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("litway-test-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn wait_until<F: Fn() -> bool>(f: F, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

#[test]
fn client_connect_and_disconnect_updates_registry() {
    let dir = temp_dir("conn");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(listener, registry.clone(), AppConfig::default()).unwrap();

    let client = UnixStream::connect(&path).unwrap();
    assert!(
        wait_until(|| registry.len() == 1, Duration::from_secs(3)),
        "client was not registered"
    );

    let apps = registry.list();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].id, 1);

    drop(client);
    assert!(
        wait_until(|| registry.is_empty(), Duration::from_secs(3)),
        "client was not removed after disconnect"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_clients_get_distinct_app_ids() {
    let dir = temp_dir("two");
    let path = dir.join("litway-0");
    let listener = UnixListener::bind(&path).unwrap();
    let registry = Arc::new(AppRegistry::new());
    let mut handle = start(listener, registry.clone(), AppConfig::default()).unwrap();

    let first = UnixStream::connect(&path).unwrap();
    assert!(
        wait_until(|| registry.len() == 1, Duration::from_secs(3)),
        "first client was not registered"
    );

    let second = UnixStream::connect(&path).unwrap();
    assert!(
        wait_until(|| registry.len() == 2, Duration::from_secs(3)),
        "second client was not registered"
    );

    let ids: BTreeSet<_> = registry.ids().into_iter().collect();
    assert_eq!(ids.len(), 2);

    drop(first);
    drop(second);
    assert!(
        wait_until(|| registry.is_empty(), Duration::from_secs(3)),
        "clients were not removed after disconnect"
    );

    handle.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
