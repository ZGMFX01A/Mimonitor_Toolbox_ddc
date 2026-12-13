use super::{AppCommand, AppEvent, MessageBus};
use crate::{
    adb::{AdbDevice, AdbError},
    config,
    presets::{
        recovery::DeviceIdentity,
        scheduler::{valid_task, AdbPresetExecutor, AutoTaskScheduler, PresetDeviceExecutor},
        ApplyResult,
    },
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

struct Offline;
impl PresetDeviceExecutor for Offline {
    fn is_connected(&self) -> bool {
        false
    }
    fn device_identity(&self) -> Option<DeviceIdentity> {
        None
    }
    fn capture_snapshot(&self) -> Result<HashMap<String, serde_json::Value>, AdbError> {
        Err(AdbError::NotFound)
    }
    fn apply_preset(&self, _: &HashMap<String, serde_json::Value>) -> ApplyResult {
        ApplyResult::default()
    }
}
pub(super) struct SchedulerEngine {
    state: AutoTaskScheduler,
    last: Option<Instant>,
    generation: u64,
    identity: Option<DeviceIdentity>,
}
impl SchedulerEngine {
    pub fn new() -> Self {
        let mut state = AutoTaskScheduler::new();
        let cfg = config::load_settings();
        if let Some(value) = cfg.extra.get("scheduler_recovery") {
            if let Err(error) = state.import_recovery_from_value(value) {
                crate::logger::log_preset(&error);
            }
        }
        for task in &cfg.auto_tasks {
            if let Some(snapshot) = task.snapshot.as_ref().filter(|s| !s.is_empty()) {
                let already_recorded = state.active_task_id.as_ref() == Some(&task.id)
                    || state
                        .pending_restore_record
                        .as_ref()
                        .is_some_and(|r| r.task_id == task.id)
                    || state.orphaned_restores.iter().any(|r| r.task_id == task.id);
                if !already_recorded {
                    state.orphaned_restores.push(
                        crate::presets::recovery::PendingRestoreRecord::from_legacy_snapshot(
                            task.id.clone(),
                            snapshot.clone(),
                            "旧版任务快照：请确认当前设备后还原",
                        ),
                    );
                }
            }
        }
        // A previous run may have stopped after applying a task. Recover its original baseline first.
        if state.pending_restore_record.is_none() {
            if let Some(snapshot) = state.initial_baseline.take() {
                let task_id = state
                    .active_task_id
                    .take()
                    .unwrap_or_else(|| "上次会话".into());
                state.pending_restore = Some((task_id.clone(), snapshot.clone()));
                state.pending_restore_record =
                    Some(crate::presets::recovery::PendingRestoreRecord {
                        task_id,
                        snapshot,
                        source_device: state.session.as_ref().and_then(|s| s.source_device.clone()),
                        created_at: crate::presets::recovery::chrono_like_now(),
                        requires_user_confirmation: true,
                        user_confirmed: false,
                        confirmed_device: None,
                        reason: "上次会话未完成还原".into(),
                    });
            }
        }
        state.active_task_id = None;
        for record in state
            .pending_restore_record
            .iter_mut()
            .chain(state.orphaned_restores.iter_mut())
        {
            record.user_confirmed = false;
            record.confirmed_device = None;
        }
        Self {
            state,
            last: None,
            generation: 0,
            identity: None,
        }
    }
    /// 检查调度器当前是否处于任务执行中或存在待还原基线
    pub fn is_active_or_pending_restore(&self) -> bool {
        self.state.active_task_id.is_some()
            || self.state.pending_restore.is_some()
            || self.state.pending_restore_record.is_some()
    }
    pub fn edit(
        &mut self,
        command: &AppCommand,
        bus: &MessageBus,
        device: Option<&AdbDevice>,
    ) -> bool {
        let cfg = config::load_settings();
        let mut tasks = cfg.auto_tasks.clone();
        match command {
            AppCommand::SaveAutoTask(task) => {
                self.state.blocked_task_ids.retain(|id| id != &task.id);
                if !valid_task(task)
                    || !cfg.presets.iter().any(|p| p.id == task.preset_id)
                        && task.preset_id != crate::presets::BASELINE_PRESET_ID
                {
                    let _ = bus.event_sender.send(AppEvent::ToastNotification {
                        message: "请选择有效预设，起止时间须为 HH:MM 且不能相同".into(),
                        is_error: true,
                    });
                    return true;
                }
                if let Some(old) = tasks.iter_mut().find(|old| old.id == task.id) {
                    let snapshot = old.snapshot.clone();
                    *old = task.clone();
                    old.snapshot = snapshot;
                } else {
                    tasks.push(task.clone());
                }
            }
            AppCommand::DeleteAutoTask(id) => {
                let old = tasks.iter().find(|t| &t.id == id);
                self.state
                    .on_task_deleted(id, old.and_then(|t| t.snapshot.clone()));
                tasks.retain(|t| &t.id != id);
            }
            AppCommand::ConfirmTaskRestore(id) => {
                let Some(device) = device else {
                    let _ = bus.event_sender.send(AppEvent::ToastNotification {
                        message: "请先连接原显示器，再确认还原".into(),
                        is_error: true,
                    });
                    return true;
                };
                if self
                    .state
                    .pending_restore_record
                    .as_ref()
                    .is_none_or(|r| &r.task_id == id)
                {
                    if let Some(index) = self
                        .state
                        .orphaned_restores
                        .iter()
                        .position(|r| &r.task_id == id)
                    {
                        let record = self.state.orphaned_restores.remove(index);
                        self.state.pending_restore =
                            Some((record.task_id.clone(), record.snapshot.clone()));
                        self.state.pending_restore_record = Some(record);
                    }
                    self.state.confirm_restore_for_task(
                        id,
                        Some(DeviceIdentity::new(
                            device.serial(),
                            crate::presets::query_hardware_serial(device),
                        )),
                    );
                } else {
                    let _ = bus.event_sender.send(AppEvent::ToastNotification {
                        message: "请先处理当前待还原记录".into(),
                        is_error: true,
                    });
                }
            }
            _ => return false,
        }
        self.persist(tasks, bus, true);
        self.last = None;
        true
    }
    fn persist(&self, tasks: Vec<config::AutoTaskItem>, bus: &MessageBus, replace_tasks: bool) {
        let recovery = self.state.export_recovery_to_value();
        match config::update_settings(|cfg| {
            if replace_tasks {
                cfg.auto_tasks = tasks;
            } else {
                // 仅按任务 ID 合并运行时 snapshot 字段，避免在耗时 ADB 期间覆盖用户在 UI 新增/修改的任务
                let snapshots: std::collections::HashMap<_, _> = tasks
                    .into_iter()
                    .map(|t| (t.id, t.snapshot))
                    .collect();
                for task in &mut cfg.auto_tasks {
                    if let Some(snap) = snapshots.get(&task.id) {
                        task.snapshot = snap.clone();
                    }
                }
            }
            cfg.extra.insert("scheduler_recovery".into(), recovery);
        }) {
            Ok(cfg) => {
                let _ = bus
                    .event_sender
                    .send(AppEvent::ConfigUpdated((*cfg).clone()));
            }
            Err(error) => {
                let _ = bus.event_sender.send(AppEvent::ToastNotification {
                    message: format!("自动任务状态保存失败：{error}"),
                    is_error: true,
                });
            }
        }
    }
    pub fn tick(&mut self, device: Option<&AdbDevice>, bus: &MessageBus) {
        if self.last.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return;
        }
        self.last = Some(Instant::now());
        let cfg = config::load_settings();
        if cfg.auto_tasks.is_empty()
            && self.state.pending_restore.is_none()
            && self.state.orphaned_restores.is_empty()
        {
            return;
        }
        let generation = bus
            .active_generation
            .load(std::sync::atomic::Ordering::Acquire);
        if generation != self.generation {
            self.identity = None;
            self.generation = generation;
        }
        let mut tasks = cfg.auto_tasks.clone();
        let before = (tasks.clone(), self.state.export_recovery_to_value());
        let presets = cfg
            .presets
            .iter()
            .map(|p| (p.id.clone(), p.values.clone()))
            .collect();
        use chrono::Timelike;
        let time = chrono::Local::now();
        let minute = time.hour() * 60 + time.minute();
        if let Some(adb) = device {
            // 若此前硬件序列号瞬时查询失败为 None，允许在本次 tick 重试获取，避免整段会话安全基线退化
            if self
                .identity
                .as_ref()
                .is_none_or(|id| id.hardware_serial.is_none())
            {
                self.identity = Some(DeviceIdentity::new(
                    adb.serial(),
                    crate::presets::query_hardware_serial(adb),
                ));
            }
            let executor = AdbPresetExecutor {
                adb,
                identity: self.identity.clone().unwrap(),
            };
            let snapshot_origin: Option<DeviceIdentity> = cfg
                .extra
                .get("preset_snapshot_device")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let safe_snapshot = if snapshot_origin
                .as_ref()
                .is_some_and(|source| source.is_definitely_same_device(&executor.identity))
            {
                cfg.preset_snapshot.as_ref()
            } else {
                None
            };
            let transitions = self.state.poll_and_check_with_executor(
                minute,
                &mut tasks,
                &presets,
                safe_snapshot,
                true,
                &executor,
            );
            // 仅基于调度器实际硬件写入成功的显式跃迁列表发出通知，杜绝空恢复误报或双跃迁漏报
            let target_device = if transitions.is_empty() {
                None
            } else {
                crate::device::hdr::resolve_configured_device_name()
            };
            for transition in transitions {
                match transition {
                    crate::presets::scheduler::SchedulerTransition::Activated { task_id } => {
                        let task = tasks.iter().find(|t| t.id == task_id);
                        let preset_name = task
                            .and_then(|t| {
                                if t.preset_id == crate::presets::BASELINE_PRESET_ID {
                                    Some("初始基线".to_string())
                                } else {
                                    cfg.presets
                                        .iter()
                                        .find(|p| p.id == t.preset_id)
                                        .map(|p| p.name.clone())
                                }
                            })
                            .unwrap_or_else(|| "目标预设".into());
                        let time_range = task
                            .map(|t| format!(" ({}–{})", t.start, t.end))
                            .unwrap_or_default();
                        let _ = bus.event_sender.send(AppEvent::AutoSwitchNotice {
                            title: format!("定时任务已生效{time_range}"),
                            detail: format!("配置已自动切换至「{preset_name}」"),
                            target_device_name: target_device.clone(),
                            generation,
                        });
                    }
                    crate::presets::scheduler::SchedulerTransition::Restored => {
                        let _ = bus.event_sender.send(AppEvent::AutoSwitchNotice {
                            title: "自动任务已结束".into(),
                            detail: "显示器配置已自动还原".into(),
                            target_device_name: target_device.clone(),
                            generation,
                        });
                    }
                }
            }
        } else {
            self.state.poll_and_check_with_executor(
                minute,
                &mut tasks,
                &presets,
                cfg.preset_snapshot.as_ref(),
                false,
                &Offline,
            );
        }
        if before != (tasks.clone(), self.state.export_recovery_to_value()) {
            self.persist(tasks, bus, false);
        }
    }
}
