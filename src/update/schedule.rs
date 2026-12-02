//! 自动更新后台周期调度状态机。
//! 调度器仅驱动自动检查→自动下载→自动交接安装，手动操作会立即接管并延后下次自动周期。
use super::Status;
use std::time::{Duration, Instant};

/// 后台自动检查周期（6 小时）
const PERIOD: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Check,
    Download,
    Install,
    Cancel,
}

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    Check,
    Download,
}

pub struct Schedule {
    enabled: bool,
    check_requested: bool,
    next: Instant,
    phase: Option<Phase>,
    failures: u32,
}

impl Schedule {
    /// 创建自动更新调度器；若是刚完成升级重启或回滚恢复，延后一个完整周期再检查
    pub fn new(enabled: bool, recovering: bool, now: Instant) -> Self {
        Self {
            enabled,
            check_requested: enabled && !recovering,
            next: if recovering { now + PERIOD } else { now },
            phase: None,
            failures: 0,
        }
    }

    /// 记录用户发起的手动操作，交出当前自动相位并推迟下次自动检查
    pub fn manual(&mut self, now: Instant) {
        self.phase = None;
        self.check_requested = false;
        self.next = now + PERIOD;
    }

    pub fn tick(
        &mut self,
        enabled: bool,
        busy: bool,
        status: &Status,
        now: Instant,
    ) -> Option<Action> {
        if enabled != self.enabled {
            self.enabled = enabled;
            self.check_requested = enabled;
            if enabled {
                self.next = now;
            } else if self.phase.take().is_some() {
                return Some(Action::Cancel);
            }
        }
        if !enabled {
            return None;
        }
        if self.phase.is_some() {
            match status {
                Status::Error(_) => {
                    self.phase = None;
                    // 失败指数退避：5min -> 10min -> 20min -> 40min -> 60min
                    self.next =
                        now + Duration::from_secs((300u64 << self.failures.min(4)).min(3600));
                    self.failures = self.failures.saturating_add(1);
                }
                Status::Cancelled | Status::Current => {
                    self.phase = None;
                    self.failures = 0;
                    self.next = now + PERIOD;
                }
                Status::Available(_) if self.phase == Some(Phase::Check) && !busy => {
                    self.phase = Some(Phase::Download);
                    return Some(Action::Download);
                }
                Status::Ready(_) if self.phase == Some(Phase::Download) && !busy => {
                    self.phase = None;
                    self.failures = 0;
                    self.next = now + PERIOD;
                    return Some(Action::Install);
                }
                _ => {}
            }
        } else if !busy
            && (self.check_requested
                || (now >= self.next
                    && matches!(
                        status,
                        Status::Idle | Status::Current | Status::Error(_) | Status::Cancelled
                    )))
        {
            self.check_requested = false;
            self.phase = Some(Phase::Check);
            return Some(Action::Check);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::Failure;

    #[test]
    fn automatic_flow_advances_check_download_install() {
        let t0 = Instant::now();
        let mut s = Schedule::new(true, false, t0);
        assert_eq!(s.tick(true, false, &Status::Idle, t0), Some(Action::Check));
        assert_eq!(
            s.tick(true, false, &Status::Available("0.3.0".into()), t0),
            Some(Action::Download)
        );
        assert_eq!(
            s.tick(true, false, &Status::Ready("0.3.0".into()), t0),
            Some(Action::Install)
        );
        assert_eq!(s.tick(true, false, &Status::Current, t0), None);
    }

    #[test]
    fn disabling_mid_flight_cancels_automatic_phase() {
        let t0 = Instant::now();
        let mut s = Schedule::new(true, false, t0);
        assert_eq!(s.tick(true, false, &Status::Idle, t0), Some(Action::Check));
        assert_eq!(
            s.tick(false, true, &Status::Checking, t0),
            Some(Action::Cancel)
        );
    }

    #[test]
    fn failures_back_off_exponentially() {
        let t0 = Instant::now();
        let mut s = Schedule::new(true, false, t0);
        assert_eq!(s.tick(true, false, &Status::Idle, t0), Some(Action::Check));
        assert_eq!(s.tick(true, false, &Status::Error(Failure::Check), t0), None);
        assert_eq!(
            s.tick(
                true,
                false,
                &Status::Error(Failure::Check),
                t0 + Duration::from_secs(299)
            ),
            None
        );
        assert_eq!(
            s.tick(
                true,
                false,
                &Status::Error(Failure::Check),
                t0 + Duration::from_secs(300)
            ),
            Some(Action::Check)
        );
    }
}
