//! The machine's timing lock: a run that measures latency or rate takes it, so it never
//! overlaps another such run — in this process (the measured tests here serialise on it)
//! or in another (the `share_uplink` gates, a run of real app instances). Every such run on
//! this machine follows one convention: `mkdir /tmp/sona-rig.mutex`, an `owner` file inside
//! naming who holds it, removed when done. A lock whose holder is gone and that is either
//! ours or older than two hours is stale and taken over.
//!
//! `SONA_RIG_HELD=1`: whoever runs the tests holds the machine's lock already (taken by
//! hand for a batch of measured runs, after letting the machine settle); the tests then
//! only take turns within this process and leave the dir alone.

use std::path::Path;
use std::time::{Duration, SystemTime};

const DIR: &str = "/tmp/sona-rig.mutex";
const WHO: &str = "gshare-harness-test";

/// Held for as long as the lock is: the dir, and this process's own turn (so two tests of
/// one process never race each other over a stale dir).
pub struct RigLock {
    _turn: tokio::sync::MutexGuard<'static, ()>,
    /// The dir is ours to remove.
    owned: bool,
}

static LOCAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn holder_gone(owner: &str) -> bool {
    // "<who> <pid> <date…>"
    let pid = owner
        .split_whitespace()
        .nth(1)
        .and_then(|p| p.parse::<u32>().ok());
    match pid {
        Some(pid) => pid != std::process::id() && !Path::new(&format!("/proc/{pid}")).exists(),
        None => true,
    }
}

fn stale() -> bool {
    let owner_path = Path::new(DIR).join("owner");
    let Ok(owner) = std::fs::read_to_string(&owner_path) else {
        // Being written, or left empty: old enough is stale.
        return Path::new(DIR)
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > Duration::from_secs(60));
    };
    let age = owner_path
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .unwrap_or_default();
    holder_gone(&owner) && (owner.starts_with(WHO) || age > Duration::from_secs(2 * 3600))
}

/// Wait for the lock and hold it until the guard drops (on a panic too).
pub async fn take(what: &str) -> RigLock {
    let turn = LOCAL.lock().await;
    if std::env::var("SONA_RIG_HELD").as_deref() == Ok("1") {
        return RigLock {
            _turn: turn,
            owned: false,
        };
    }
    let mut said = false;
    loop {
        if std::fs::create_dir(DIR).is_ok() {
            let _ = std::fs::write(
                Path::new(DIR).join("owner"),
                format!("{WHO} {} {what}\n", std::process::id()),
            );
            return RigLock {
                _turn: turn,
                owned: true,
            };
        }
        if stale() {
            let _ = std::fs::remove_dir_all(DIR);
            continue;
        }
        if !said {
            let owner = std::fs::read_to_string(Path::new(DIR).join("owner")).unwrap_or_default();
            eprintln!("waiting for {DIR} ({})", owner.trim());
            said = true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

impl Drop for RigLock {
    fn drop(&mut self) {
        if self.owned {
            let _ = std::fs::remove_dir_all(DIR);
        }
    }
}
