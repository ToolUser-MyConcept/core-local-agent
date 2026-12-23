//! 任务调度（Rust 核心）：聊天/语音 job 并发槽 + 排队。
//! Python 服务跑 job 前向 Rust 申请槽位（阻塞排队，超时拒绝），
//! 跑完释放；槽位带租约，持有者崩了租约过期自动回收。

use std::collections::HashMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

pub struct Scheduler {
    inner: Mutex<Inner>,
    cond: Condvar,
    max_concurrent: usize,
    lease: Duration,
}

struct Inner {
    running: HashMap<String, Instant>, // lease_id -> expiry
    queued: usize,
    counter: u64,
    completed: u64,
    rejected: u64,
}

#[derive(Serialize)]
pub struct SchedulerStats {
    pub running: usize,
    pub queued: usize,
    pub max_concurrent: usize,
    pub completed: u64,
    pub rejected: u64,
}

impl Scheduler {
    pub fn new(max_concurrent: usize, lease: Duration) -> Self {
        Scheduler {
            inner: Mutex::new(Inner {
                running: HashMap::new(),
                queued: 0,
                counter: 0,
                completed: 0,
                rejected: 0,
            }),
            cond: Condvar::new(),
            max_concurrent: max_concurrent.max(1),
            lease,
        }
    }

    fn reap(inner: &mut Inner) {
        let now = Instant::now();
        inner.running.retain(|_, expiry| *expiry > now);
    }

    /// 申请槽位：满则排队阻塞，wait 超时返回 None（调用方报忙）。
    pub fn acquire(&self, wait: Duration) -> Option<String> {
        let deadline = Instant::now() + wait;
        let mut inner = self.inner.lock().unwrap();
        Self::reap(&mut inner);
        if inner.running.len() >= self.max_concurrent {
            inner.queued += 1;
            loop {
                let now = Instant::now();
                if super::stopped() || now >= deadline {
                    inner.queued -= 1;
                    inner.rejected += 1;
                    return None;
                }
                let (guard, _) = self
                    .cond
                    .wait_timeout(inner, (deadline - now).min(Duration::from_millis(500)))
                    .unwrap();
                inner = guard;
                Self::reap(&mut inner);
                if inner.running.len() < self.max_concurrent {
                    inner.queued -= 1;
                    break;
                }
            }
        }
        inner.counter += 1;
        let id = format!("lease-{}-{}", std::process::id(), inner.counter);
        inner.running.insert(id.clone(), Instant::now() + self.lease);
        Some(id)
    }

    pub fn release(&self, lease_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let existed = inner.running.remove(lease_id).is_some();
        if existed {
            inner.completed += 1;
            self.cond.notify_all();
        }
        existed
    }

    pub fn stats(&self) -> SchedulerStats {
        let mut inner = self.inner.lock().unwrap();
        Self::reap(&mut inner);
        SchedulerStats {
            running: inner.running.len(),
            queued: inner.queued,
            max_concurrent: self.max_concurrent,
            completed: inner.completed,
            rejected: inner.rejected,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slots_queue_and_release() {
        let sched = Arc::new(Scheduler::new(1, Duration::from_secs(60)));
        let a = sched.acquire(Duration::from_millis(100)).unwrap();
        // 满槽时短等超时拒绝
        assert!(sched.acquire(Duration::from_millis(150)).is_none());
        assert_eq!(sched.stats().rejected, 1);
        // 释放后可再申请
        assert!(sched.release(&a));
        assert!(sched.acquire(Duration::from_millis(100)).is_some());
    }
    #[test]
    fn lease_expiry_reaps() {
        let sched = Scheduler::new(1, Duration::from_millis(50));
        let _a = sched.acquire(Duration::from_millis(100)).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert!(sched.acquire(Duration::from_millis(100)).is_some());
    }
    use std::sync::Arc;
}
