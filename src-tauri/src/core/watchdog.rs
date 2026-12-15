//! 看门狗逻辑（Rust 核心）：Python 服务崩溃/假死判定与退避。
//! 纯状态机，线程与进程操作在 lib.rs；规则与 v1 watchdog.py 一致：
//! 心跳 >15s 未更新算假死；拉起后 25s 宽限；60s 内拉起 3 次退避 5 分钟；
//! 稳定运行 2 分钟清零计数；用户主动退出不拉起。

use std::time::{Duration, Instant};

pub const HUNG_AFTER: Duration = Duration::from_secs(15);
pub const LAUNCH_GRACE: Duration = Duration::from_secs(25);
pub const BACKOFF_AFTER: usize = 3;
pub const BACKOFF_SECS: Duration = Duration::from_secs(300);

#[derive(PartialEq, Eq, Debug)]
pub enum WatchAction {
    None,
    Relaunch,
    KillAndRelaunch,
    Backoff,
}

pub struct Watchdog {
    launches: Vec<Instant>,
    cooldown_until: Option<Instant>,
    launched_at: Option<Instant>,
    healthy_since: Option<Instant>,
}

impl Watchdog {
    pub fn new() -> Self {
        Watchdog {
            launches: Vec::new(),
            cooldown_until: None,
            launched_at: None,
            healthy_since: None,
        }
    }

    pub fn note_launched(&mut self, now: Instant) {
        self.launched_at = Some(now);
        self.launches.push(now);
    }

    /// alive: 子进程存活；heartbeat_age: 心跳文件年龄（None=无心跳）；
    /// user_exit: 用户主动退出标记存在。
    pub fn tick(
        &mut self,
        now: Instant,
        alive: bool,
        heartbeat_age: Option<Duration>,
        user_exit: bool,
    ) -> WatchAction {
        if user_exit {
            return WatchAction::None;
        }
        let fresh = alive
            && heartbeat_age.map(|a| a < HUNG_AFTER).unwrap_or(false);
        if fresh {
            if self.healthy_since.is_none() {
                self.healthy_since = Some(now);
            }
            if let Some(since) = self.healthy_since {
                if now.duration_since(since) > Duration::from_secs(120) {
                    self.launches.clear();
                }
            }
            return WatchAction::None;
        }
        self.healthy_since = None;
        let waiting = self
            .launched_at
            .map(|t| now.duration_since(t) < LAUNCH_GRACE)
            .unwrap_or(false);
        if waiting && alive {
            return WatchAction::None;
        }
        if let Some(until) = self.cooldown_until {
            if now < until {
                return WatchAction::Backoff;
            }
            self.cooldown_until = None;
        }
        self.launches
            .retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        if self.launches.len() >= BACKOFF_AFTER {
            self.cooldown_until = Some(now + BACKOFF_SECS);
            self.launches.clear();
            return WatchAction::Backoff;
        }
        if alive {
            WatchAction::KillAndRelaunch // 假死：心跳停但进程在
        } else {
            WatchAction::Relaunch
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn healthy_no_action_dead_relaunch() {
        let mut wd = Watchdog::new();
        let t0 = Instant::now();
        assert_eq!(wd.tick(t0, true, Some(Duration::from_secs(1)), false), WatchAction::None);
        assert_eq!(wd.tick(t0, false, None, false), WatchAction::Relaunch);
        assert_eq!(wd.tick(t0, false, None, true), WatchAction::None);
    }
    #[test]
    fn hung_kill_and_grace() {
        let mut wd = Watchdog::new();
        let t0 = Instant::now();
        wd.note_launched(t0);
        // 宽限内假死不杀
        assert_eq!(
            wd.tick(t0 + Duration::from_secs(10), true, Some(Duration::from_secs(30)), false),
            WatchAction::None
        );
        // 宽限后假死杀后拉起
        assert_eq!(
            wd.tick(t0 + Duration::from_secs(30), true, Some(Duration::from_secs(30)), false),
            WatchAction::KillAndRelaunch
        );
    }
    #[test]
    fn crash_loop_backoff() {
        let mut wd = Watchdog::new();
        let t0 = Instant::now();
        for i in 0..3 {
            wd.note_launched(t0 + Duration::from_secs(i));
        }
        assert_eq!(
            wd.tick(t0 + Duration::from_secs(30), false, None, false),
            WatchAction::Backoff
        );
    }
}
