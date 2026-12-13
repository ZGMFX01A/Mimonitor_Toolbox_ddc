use crate::config::AppConfig;
use crate::ddc::RawDisplayItem;
use std::time::{Duration, Instant};
use windows::{
    core::Interface,
    Win32::Graphics::Dxgi::{
        Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, CreateDXGIFactory1, IDXGIFactory1,
        IDXGIOutput6,
    },
};

pub fn resolve<'a>(displays: &'a [RawDisplayItem], id: &str) -> Option<&'a RawDisplayItem> {
    if !id.is_empty() {
        let matches = displays
            .iter()
            .filter(|d| d.device_id == id && crate::ddc::is_xiaomi_device_id(&d.device_id))
            .collect::<Vec<_>>();
        return if matches.len() == 1 {
            Some(matches[0])
        } else {
            None
        };
    }
    let xiaomi = displays
        .iter()
        .filter(|d| crate::ddc::is_xiaomi_device_id(&d.device_id))
        .collect::<Vec<_>>();
    if xiaomi.len() == 1 {
        Some(xiaomi[0])
    } else {
        None
    }
}

pub fn query(device_name: &str) -> Option<bool> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut states = Vec::new();
        for index in 0..32 {
            let Ok(adapter) = factory.EnumAdapters1(index) else {
                break;
            };
            for output_index in 0..64 {
                let Ok(output) = adapter.EnumOutputs(output_index) else {
                    break;
                };
                let Ok(output) = output.cast::<IDXGIOutput6>() else {
                    continue;
                };
                let Ok(desc) = output.GetDesc1() else {
                    continue;
                };
                let count = desc
                    .DeviceName
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(desc.DeviceName.len());
                if desc.AttachedToDesktop.as_bool()
                    && String::from_utf16_lossy(&desc.DeviceName[..count]) == device_name
                {
                    states.push(desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);
                }
            }
        }
        if states.len() == 1 {
            states.first().copied()
        } else {
            None
        }
    }
}

/// 根据当前配置解析目标小米显示器的 Windows 显示设备名（如 `\\.\DISPLAY2`）
pub fn resolve_configured_device_name() -> Option<String> {
    let cfg = crate::config::load_settings();
    let displays = crate::ddc::list_raw_windows_displays();
    resolve(&displays, &cfg.hdr_target_display_id).map(|d| d.device_name.clone())
}

/// 通过 Windows DXGI 查询当前配置的小米显示器是否处于 HDR 色彩空间（仅作信号判定辅助回退）
pub fn query_configured_hdr() -> Option<bool> {
    let device_name = resolve_configured_device_name()?;
    query(&device_name)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct HdrStepEffects {
    /// 是否需要刷新画面参数（HDR/SDR 信号切换与控光联动解耦，无论控光联动是否开启均会刷新）
    refresh_picture: bool,
    /// 精密控光联动成功后需展示的自动切换提醒（标题, 详情, 目标显示器名）
    auto_notice: Option<(String, String, String)>,
    /// 精密控光写入失败时的错误提示
    error_toast: Option<String>,
    /// 稳态控光记忆更新（是否 HDR, 档位值 0..=3）
    save_memory: Option<(bool, i32)>,
}

/// 判断是否应暂停精密控光自动联动（存在活动预设或定时任务/待还原快照时暂停控光写入，不影响信号刷新）
fn is_dimming_linkage_suspended(cfg: &AppConfig) -> bool {
    let recovery: Option<crate::presets::recovery::SchedulerRecovery> = cfg
        .extra
        .get("scheduler_recovery")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    cfg.active_preset_id.is_some()
        || recovery.as_ref().is_some_and(|r| {
            r.active_task_id.is_some()
                || r.pending_restore.is_some()
                || !r.orphaned_restores.is_empty()
        })
}

pub struct HdrMemory {
    /// 上一次有效观测到的目标显示器 HDR 状态（短暂枚举/DXGI 失败时保留，避免吞掉切换事件）
    last_signal: Option<(String, bool)>,
    /// 上一次显式配置的目标显示器 ID（用户更换目标屏时主动重置历史状态）
    configured_target_id: String,
    /// 待重试的控光联动目标（与 `last_signal` 解耦，避免写入失败时每轮重复把同一次切换当新信号变化刷新）
    pending_dimming_retry: Option<(String, bool)>,
    last_failed_switch: Option<(String, bool)>,
    generation: u64,
    last_poll: Instant,
    last_dimming_sync: Option<Instant>,
    /// 信号切换后安排的一次延迟补刷（应对固件模式切换略晚于 Windows DXGI 变化的情况）
    pending_followup_refresh: Option<(u64, Instant)>,
}

impl HdrMemory {
    pub fn new() -> Self {
        Self {
            last_signal: None,
            configured_target_id: String::new(),
            pending_dimming_retry: None,
            last_failed_switch: None,
            generation: 0,
            last_poll: Instant::now(),
            last_dimming_sync: None,
            pending_followup_refresh: None,
        }
    }

    /// 独立检查 1.2 秒延迟补刷是否已到期（不受 3 秒轮询节流阻塞，也不额外做 DXGI/显示器枚举）
    fn take_due_followup_refresh(&mut self, generation: u64, has_device: bool, now: Instant) -> bool {
        let Some((pending_gen, due_at)) = self.pending_followup_refresh else {
            return false;
        };
        if !has_device || pending_gen != generation {
            self.pending_followup_refresh = None;
            return false;
        }
        if now >= due_at {
            self.pending_followup_refresh = None;
            return true;
        }
        false
    }

    /// 供状态机单测和 `tick()` 复用的核心步进逻辑：
    /// 1. 只要设备已连接即监测目标显示器 HDR/SDR 信号变化，并独立触发画面参数刷新；
    /// 2. 短暂枚举或 DXGI 查询失败保留 `last_signal` 且不执行稳态记忆覆盖；
    /// 3. 仅在开启控光记忆且未被预设/定时任务接管时执行精密控光自动写入与稳态同步。
    fn step_with(
        &mut self,
        generation: u64,
        has_device: bool,
        cfg: &AppConfig,
        displays: &[RawDisplayItem],
        now: Instant,
        mut query_hdr: impl FnMut(&str) -> Option<bool>,
        mut apply_dimming: impl FnMut(u32) -> Result<(), String>,
        mut read_dimming: impl FnMut() -> Option<i32>,
    ) -> HdrStepEffects {
        let mut effects = HdrStepEffects::default();

        if self.generation != generation {
            self.last_signal = None;
            self.pending_dimming_retry = None;
            self.last_failed_switch = None;
            self.last_dimming_sync = None;
            self.pending_followup_refresh = None;
            self.generation = generation;
        }
        if self.configured_target_id != cfg.hdr_target_display_id {
            self.configured_target_id = cfg.hdr_target_display_id.clone();
            self.last_signal = None;
            self.pending_dimming_retry = None;
            self.last_failed_switch = None;
            self.last_dimming_sync = None;
        }
        if !has_device {
            self.last_signal = None;
            self.pending_dimming_retry = None;
            self.last_failed_switch = None;
            self.pending_followup_refresh = None;
            return effects;
        }

        if self.take_due_followup_refresh(generation, has_device, now) {
            effects.refresh_picture = true;
        }

        // 临时枚举或 DXGI 查询失败时保留 last_signal，绝不清空历史状态也不执行稳态记忆覆盖
        let Some(target) = resolve(displays, &cfg.hdr_target_display_id) else {
            return effects;
        };
        let Some(hdr) = query_hdr(&target.device_name) else {
            return effects;
        };

        let identity = (target.device_id.clone(), hdr);
        let signal_changed = match &self.last_signal {
            Some((prev_id, prev_hdr)) if prev_id == &identity.0 => *prev_hdr != hdr,
            Some(_) => {
                // 目标显示器设备 ID 发生变化，按新设备重新建立基线并清空旧设备的重试状态
                self.pending_dimming_retry = None;
                self.last_failed_switch = None;
                self.last_dimming_sync = None;
                false
            }
            None => false,
        };

        if signal_changed {
            // 无论精密控光联动是否开启、是否存在活动预设，信号变化后均刷新画面设置页状态，
            // 并预约一次稍后的补刷以覆盖显示器固件切换延迟。
            effects.refresh_picture = true;
            self.pending_followup_refresh = Some((generation, now + Duration::from_millis(1200)));
        }

        let linkage_active =
            cfg.hdr_sdr_local_dimming_enabled && !is_dimming_linkage_suspended(cfg);
        if !linkage_active {
            self.pending_dimming_retry = None;
            self.last_failed_switch = None;
            self.last_signal = Some(identity);
            return effects;
        }

        let need_apply_dimming =
            signal_changed || self.pending_dimming_retry.as_ref() == Some(&identity);
        // 信号基线先推进，避免控光写入失败时把同一次信号变化每轮重复识别为“新切换”
        self.last_signal = Some(identity.clone());

        if need_apply_dimming {
            let value = if hdr {
                cfg.local_dimming_memory.hdr
            } else {
                cfg.local_dimming_memory.sdr
            };
            if let Some(value) = value.filter(|v| (0..=3).contains(v)) {
                match apply_dimming(value as u32) {
                    Ok(()) => {
                        self.pending_dimming_retry = None;
                        self.last_failed_switch = None;
                        self.last_dimming_sync = Some(now);
                        let mode_label = if hdr { "HDR" } else { "SDR" };
                        let level_label =
                            crate::device::picture::format_local_dimming_level(Some(value));
                        effects.auto_notice = Some((
                            format!("已切换至 {mode_label} 模式"),
                            format!("精密控光已自动调至 {level_label}"),
                            target.device_name.clone(),
                        ));
                        effects.refresh_picture = true;
                    }
                    Err(error) => {
                        // 记录待重试目标（不阻塞信号基线推进），同一次切换失败仅 Toast 提示一次，
                        // 且重试成功前绝不执行稳态记忆覆盖。
                        self.pending_dimming_retry = Some(identity.clone());
                        if self.last_failed_switch.as_ref() != Some(&identity) {
                            self.last_failed_switch = Some(identity);
                            effects.error_toast = Some(format!("HDR 精密控光联动失败：{error}"));
                        }
                        return effects;
                    }
                }
            } else {
                self.pending_dimming_retry = None;
            }
        }

        // 仅在稳态（无信号切换且无待重试控光）且间隔 >= 30 秒时同步控光记忆
        let due_sync = self
            .last_dimming_sync
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(30));
        if !signal_changed && self.pending_dimming_retry.is_none() && due_sync {
            self.last_dimming_sync = Some(now);
            if let Some(value) = read_dimming().filter(|v| (0..=3).contains(v)) {
                let old = if hdr {
                    cfg.local_dimming_memory.hdr
                } else {
                    cfg.local_dimming_memory.sdr
                };
                if old != Some(value) {
                    effects.save_memory = Some((hdr, value));
                }
            }
        }

        effects
    }

    pub fn tick(&mut self, dev: Option<&crate::adb::AdbDevice>, bus: &crate::message::MessageBus) {
        let now = Instant::now();
        let generation = bus
            .active_generation
            .load(std::sync::atomic::Ordering::Acquire);
        // 1.2 秒延迟补刷提前于 3 秒轮询节流检查，无需重新枚举显示器或查询 DXGI
        if self.take_due_followup_refresh(generation, dev.is_some(), now) {
            let _ = bus
                .cmd_sender
                .send(crate::message::AppCommand::FetchPictureParameters { generation });
        }
        if now.saturating_duration_since(self.last_poll) < Duration::from_secs(3) {
            return;
        }
        self.last_poll = now;
        let cfg = crate::config::load_settings();
        if cfg.extra.get("theme").and_then(|v| v.as_str()) == Some("auto")
            && crate::ui::theme::set_preference("auto")
        {
            let _ = bus
                .event_sender
                .send(crate::message::AppEvent::ConfigUpdated((*cfg).clone()));
        }
        let displays = if dev.is_some() {
            crate::ddc::list_raw_windows_displays()
        } else {
            Vec::new()
        };

        let effects = self.step_with(
            generation,
            dev.is_some(),
            &cfg,
            &displays,
            now,
            query,
            |value| match dev {
                Some(dev) => crate::device::picture::set_local_dimming(dev, value)
                    .map_err(|e| e.to_string()),
                None => Err("设备未连接".into()),
            },
            || {
                dev.and_then(|dev| {
                    crate::device::jni::jni_get(dev, "g_video__vid_local_dimming").ok()
                })
            },
        );

        if let Some((hdr, value)) = effects.save_memory {
            if let Ok(updated) = crate::config::update_settings(|cfg| {
                if hdr {
                    cfg.local_dimming_memory.hdr = Some(value);
                } else {
                    cfg.local_dimming_memory.sdr = Some(value);
                }
            }) {
                let _ = bus
                    .event_sender
                    .send(crate::message::AppEvent::ConfigUpdated((*updated).clone()));
            }
        }
        if let Some((title, detail, target_device_name)) = effects.auto_notice {
            let _ = bus
                .event_sender
                .send(crate::message::AppEvent::AutoSwitchNotice {
                    title,
                    detail,
                    target_device_name: Some(target_device_name),
                    generation,
                });
        }
        if let Some(message) = effects.error_toast {
            let _ = bus
                .event_sender
                .send(crate::message::AppEvent::ToastNotification {
                    message,
                    is_error: true,
                });
        }
        if effects.refresh_picture {
            let _ = bus
                .cmd_sender
                .send(crate::message::AppCommand::FetchPictureParameters { generation });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xiaomi_display() -> RawDisplayItem {
        RawDisplayItem {
            device_name: r"\\.\DISPLAY2".into(),
            device_id: r"MONITOR\XMI300A\2".into(),
            device_string: "XMI300A".into(),
            label: "XMI300A".into(),
        }
    }

    #[test]
    fn ordinary_monitor_never_controls_xiaomi_dimming() {
        let ordinary = RawDisplayItem {
            device_name: "DISPLAY1".into(),
            device_id: "MONITOR\\YHY1600\\1".into(),
            device_string: "YHY1600".into(),
            label: "YHY1600".into(),
        };
        let displays = vec![ordinary.clone()];
        assert!(resolve(&displays, "").is_none());
        assert!(resolve(&displays, &ordinary.device_id).is_none());
        let xiaomi = RawDisplayItem {
            device_id: "MONITOR\\XMI300A\\2".into(),
            ..ordinary
        };
        let displays = vec![xiaomi.clone()];
        assert_eq!(resolve(&displays, ""), Some(&xiaomi));
    }

    #[test]
    fn hdr_signal_change_refreshes_picture_even_when_dimming_memory_disabled() {
        let mut mem = HdrMemory::new();
        let mut cfg = AppConfig::default();
        cfg.hdr_sdr_local_dimming_enabled = false;
        let displays = vec![xiaomi_display()];
        let t0 = Instant::now();

        // 首次观测为 HDR
        let e1 = mem.step_with(1, true, &cfg, &displays, t0, |_| Some(true), |_| Ok(()), || Some(3));
        assert!(!e1.refresh_picture);
        assert!(e1.auto_notice.is_none());

        // 关闭 Windows HDR：即使控光记忆关闭，也必须触发画面参数刷新
        let e2 = mem.step_with(
            1,
            true,
            &cfg,
            &displays,
            t0 + Duration::from_secs(3),
            |_| Some(false),
            |_| panic!("控光记忆关闭时不得写入控光"),
            || None,
        );
        assert!(e2.refresh_picture);
        assert!(e2.auto_notice.is_none());

        // 1.2s 到期检查独立于 3s 节流，提前到点即触发补刷，不重复执行 DXGI 轮询
        assert!(!mem.take_due_followup_refresh(1, true, t0 + Duration::from_millis(4000)));
        assert!(mem.take_due_followup_refresh(1, true, t0 + Duration::from_millis(4300)));
        // 已消费后不重复触发
        assert!(!mem.take_due_followup_refresh(1, true, t0 + Duration::from_millis(5000)));
    }

    #[test]
    fn transient_query_failure_preserves_signal_transition_and_never_clobbers_memory() {
        let mut mem = HdrMemory::new();
        let mut cfg = AppConfig::default();
        cfg.hdr_sdr_local_dimming_enabled = true;
        cfg.local_dimming_memory.sdr = Some(0);
        cfg.local_dimming_memory.hdr = Some(3);
        let displays = vec![xiaomi_display()];
        let t0 = Instant::now();

        // 第 1 拍：稳态 SDR（控光为 0）
        let _ = mem.step_with(1, true, &cfg, &displays, t0, |_| Some(false), |_| Ok(()), || Some(0));

        // 第 2 拍：切换瞬间 DXGI 临时返回 None，不得清空历史基线，也不得覆写记忆
        let e_mid = mem.step_with(
            1,
            true,
            &cfg,
            &displays,
            t0 + Duration::from_secs(3),
            |_| None,
            |_| panic!("查询失败时不得写入控光"),
            || Some(0),
        );
        assert!(e_mid.save_memory.is_none());
        assert!(e_mid.auto_notice.is_none());

        // 第 3 拍：链路恢复且变为 HDR，必须捕获 SDR -> HDR 切换，应用 HDR 记忆 3 并弹出提醒
        let mut applied = Vec::new();
        let e_hdr = mem.step_with(
            1,
            true,
            &cfg,
            &displays,
            t0 + Duration::from_secs(6),
            |_| Some(true),
            |v| {
                applied.push(v);
                Ok(())
            },
            || Some(0),
        );
        assert_eq!(applied, vec![3]);
        assert!(e_hdr.refresh_picture);
        assert!(e_hdr.save_memory.is_none(), "切换当拍不得把旧控光 0 覆盖进 HDR 记忆");
        assert_eq!(
            e_hdr.auto_notice,
            Some((
                "已切换至 HDR 模式".to_string(),
                "精密控光已自动调至 高 (3)".to_string(),
                r"\\.\DISPLAY2".to_string()
            ))
        );
    }

    #[test]
    fn switching_auto_resolved_display_clears_stale_dimming_retry_for_new_monitor() {
        let mut mem = HdrMemory::new();
        let mut cfg = AppConfig::default();
        cfg.hdr_sdr_local_dimming_enabled = true;
        cfg.local_dimming_memory.sdr = Some(0);
        cfg.local_dimming_memory.hdr = Some(3);
        let display_a = xiaomi_display();
        let display_b = RawDisplayItem {
            device_name: r"\\.\DISPLAY3".into(),
            device_id: r"MONITOR\XMI300A\3".into(),
            device_string: "XMI300A".into(),
            label: "XMI300A".into(),
        };
        let t0 = Instant::now();

        // 1. 显示器 A 处于 SDR，切到 HDR 时控光写入失败，产生旧重试目标
        let _ = mem.step_with(1, true, &cfg, &[display_a.clone()], t0, |_| Some(false), |_| Ok(()), || Some(0));
        let e_fail = mem.step_with(
            1,
            true,
            &cfg,
            &[display_a],
            t0 + Duration::from_secs(3),
            |_| Some(true),
            |_| Err("模拟 ADB 瞬断".into()),
            || Some(0),
        );
        assert!(e_fail.error_toast.is_some());

        // 2. 重枚举后自动解析到显示器 B，旧重试目标必须被清空，不得阻止 B 的稳态控光记忆同步
        let e_b = mem.step_with(
            1,
            true,
            &cfg,
            &[display_b],
            t0 + Duration::from_secs(6),
            |_| Some(true),
            |_| Ok(()),
            || Some(2),
        );
        assert_eq!(e_b.save_memory, Some((true, 2)));
    }
}
