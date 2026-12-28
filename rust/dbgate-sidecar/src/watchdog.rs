//! Exits the process, when parent process or user doesn't need it any more.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ipc;

pub struct Watchdog {
    started: Instant,
    /// Times are in milliseconds from `started`
    last_ping: AtomicU64,
    last_activity: AtomicU64,
    is_active: AtomicBool,
    /// Zero for no timeout
    inactivity_timeout: AtomicU64,
}

impl Watchdog {
    pub fn start(ping_timeout: Duration) -> Arc<Watchdog> {
        let watchdog = Arc::new(Watchdog {
            started: Instant::now(),
            last_ping: AtomicU64::new(0),
            last_activity: AtomicU64::new(0),
            is_active: AtomicBool::new(false),
            inactivity_timeout: AtomicU64::new(0),
        });
        let res = watchdog.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(10));
            watchdog.check(ping_timeout.as_millis() as u64);
        });
        res
    }

    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn check(&self, ping_timeout: u64) {
        let now = self.now();
        if now.saturating_sub(self.last_ping.load(Ordering::Relaxed)) > ping_timeout {
            ipc::log("info", "DBGM-00000 Connection not alive, exiting");
            std::process::exit(0);
        }
        let timeout = self.inactivity_timeout.load(Ordering::Relaxed);
        if timeout > 0
            && !self.is_active.load(Ordering::Relaxed)
            && now.saturating_sub(self.last_activity.load(Ordering::Relaxed)) > timeout
        {
            ipc::log("info", "DBGM-00000 Session not active, exiting");
            std::process::exit(0);
        }
    }

    pub fn ping(&self) {
        self.last_ping.store(self.now(), Ordering::Relaxed);
    }

    pub fn set_inactivity_timeout(&self, timeout: Duration) {
        self.inactivity_timeout
            .store(timeout.as_millis() as u64, Ordering::Relaxed);
    }

    pub fn activity_started(&self) {
        self.is_active.store(true, Ordering::Relaxed);
    }

    pub fn activity_finished(&self) {
        self.last_activity.store(self.now(), Ordering::Relaxed);
        self.is_active.store(false, Ordering::Relaxed);
    }
}
