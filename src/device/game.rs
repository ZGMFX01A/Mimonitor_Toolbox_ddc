use crate::adb::{AdbDevice, AdbError};
use crate::device::jni::{jni_set, refresh_pq};
pub use crate::device::picture::is_game_picture_mode;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

pub const DP_SOURCES: &[&str] = &["29", "30"];
pub const HDMI_SOURCES: &[&str] = &["23", "24"];
pub const VALID_SOURCES: &[&str] = &["23", "24", "29", "30"];

/// 校验信号源是否为合法支持的输入源
/// 返回 Ok(true) 表示 DP/Type-C，Ok(false) 表示 HDMI
/// 未知源报错禁写，严禁默认
pub fn validate_source(source_str: &str) -> Result<bool, AdbError> {
    let trimmed = source_str.trim();
    if DP_SOURCES.contains(&trimmed) {
        Ok(true)
    } else if HDMI_SOURCES.contains(&trimmed) {
        Ok(false)
    } else {
        Err(AdbError::CommandFailed(format!(
            "未知或不支持的信号源输入: '{}'，仅支持 HDMI 1 (23), HDMI 2 (24), DP (29), Type-C (30)",
            trimmed
        )))
    }
}

/// 获取当前信号源对应的 FreeSync JNI 键名与开启数值
/// DP 29/30: adaptive_sync 开启 1，关闭 0
/// HDMI 23/24: freesync_switch 开启 3，关闭 0
pub fn get_freesync_param_for_source(is_dp: bool) -> (&'static str, i32) {
    if is_dp {
        ("g_video__dp_adaptive_sync", 1)
    } else {
        ("g_video__freesync_switch", 3)
    }
}

/// 获取当前信号源对应的 320Hz EDID JNI 键名与开启/关闭数值
/// DP 29/30: 3 开, 2 关
/// HDMI 23/24: 6 开, 1 关
pub fn get_320hz_param_for_source(is_dp: bool) -> (&'static str, i32, i32) {
    if is_dp {
        ("g_fusion_picture__dp_edid_version", 3, 2)
    } else {
        ("g_fusion_picture__hdmi_edid_version", 6, 1)
    }
}

/// 狙击镜合法代码: 0=关, 1=1.1x, 3=1.3x, 5=1.5x, 7=1.7x, 10=2.0x (禁止 clamp 0..3 错误)
pub const SNIPER_SCOPE_CODES: &[u32] = &[0, 1, 3, 5, 7, 10];

pub const SNIPER_SCOPE_OPTIONS: &[(u32, &'static str)] = &[
    (0, "关"),
    (1, "1.1x"),
    (3, "1.3x"),
    (5, "1.5x"),
    (7, "1.7x"),
    (10, "2.0x"),
];

pub const FRONT_SIGHT_OPTIONS: &[(u32, &'static str)] =
    &[(0, "关"), (1, "1"), (2, "2"), (3, "3"), (4, "4"), (5, "5")];

pub const FPS_COUNTER_OPTIONS: &[(u32, &'static str)] = &[(0, "关"), (1, "刷新率"), (2, "柱状图")];

pub const STOPWATCH_OPTIONS: &[(u32, &'static str)] = &[(0, "关"), (1, "开")];

pub const TIMER_OPTIONS: &[(u32, &'static str)] = &[
    (0, "关"),
    (60, "1分钟"),
    (300, "5分钟"),
    (1800, "30分钟"),
    (3600, "60分钟"),
];

pub fn validate_sniper_scope(code: u32) -> Result<(), AdbError> {
    if SNIPER_SCOPE_CODES.contains(&code) {
        Ok(())
    } else {
        Err(AdbError::CommandFailed(format!(
            "非法的狙击镜代码: {}，必须为 0, 1, 3, 5, 7, 10 之一",
            code
        )))
    }
}

/// 定时器合法参数值: 0=关, 60=1分钟, 300=5分钟, 1800=30分钟, 3600=60分钟
pub const TIMER_VALUES: &[u32] = &[0, 60, 300, 1800, 3600];

pub fn validate_timer_seconds(seconds: u32) -> Result<(), AdbError> {
    if TIMER_VALUES.contains(&seconds) {
        Ok(())
    } else {
        Err(AdbError::CommandFailed(format!(
            "非法的定时器秒数: {}，仅支持 0, 60, 300, 1800, 3600",
            seconds
        )))
    }
}

/// FreeSync 记忆全局暂停标记（供后续预设激活时暂停该记忆）
static FREESYNC_MEMORY_SUSPENDED: AtomicBool = AtomicBool::new(false);

/// 设置 FreeSync 模式记忆是否暂停（如预设激活时调用）
pub fn set_freesync_memory_suspended(suspended: bool) {
    FREESYNC_MEMORY_SUSPENDED.store(suspended, Ordering::SeqCst);
}

/// 查询 FreeSync 模式记忆当前是否处于暂停状态
pub fn is_freesync_memory_suspended() -> bool {
    FREESYNC_MEMORY_SUSPENDED.load(Ordering::SeqCst)
}

/// 真实游戏特性配置与状态（全 Option 结构，未知不默认）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GameParameters {
    #[serde(default)]
    pub video_game_mode: Option<bool>,
    pub freesync: Option<bool>,
    pub mode_320: Option<bool>,
    pub front_sight_index: Option<u32>,
    pub dynamic_front_sight: Option<bool>,
    pub sniper_scope: Option<u32>,
    pub sniper_night_vision: Option<bool>,
    pub fps_counter: Option<u32>,
    pub stopwatch: Option<u32>,
    pub timer: Option<u32>,
    pub picture_mode: Option<i32>,
    /// 标记 `picture_mode` 是否来自本次实时 MTK JNI 硬件寄存器（false 表示仅来自 Settings 缓存）
    #[serde(default)]
    pub picture_mode_from_jni: bool,
    pub current_source: Option<String>,
}

/// 将 FreeSync 原始 JNI 寄存器值解析为明确的布尔状态（0 为关、fs_on 为开，其余异常值如 -1 视为未知）
pub fn parse_freesync_raw(raw: i32, fs_on: i32) -> Option<bool> {
    if raw == 0 {
        Some(false)
    } else if raw == fs_on {
        Some(true)
    } else {
        None
    }
}

impl GameParameters {
    /// 设备游戏开关、FreeSync 或游戏画面预设均可确认游戏状态。
    /// 保留原编号供关闭 FreeSync 时恢复；无法确认时保持未知。
    pub fn game_mode_active(&self) -> Option<bool> {
        if self.video_game_mode == Some(true)
            || self.freesync == Some(true)
            || self.picture_mode.is_some_and(is_game_picture_mode)
        {
            Some(true)
        } else if self.video_game_mode == Some(false)
            || self.picture_mode.is_some_and(|mode| crate::device::picture::get_picture_scene_name(mode) != "未知场景")
        {
            Some(false)
        } else {
            None
        }
    }
}

/// 查询设备当前 FreeSync 是否开启（兼容预设模块调用）
pub fn query_freesync_state(adb: &AdbDevice) -> Result<bool, AdbError> {
    let source_str = adb.get_setting("mitv.tvplayer.hdmi.last.source")?;
    let is_dp = validate_source(&source_str)?;
    let (key, on_val) = get_freesync_param_for_source(is_dp);
    let values = crate::device::jni::jni_batch_get_or_single(adb, &[key])?;
    let val = values
        .get(key)
        .ok_or_else(|| AdbError::CommandFailed(format!("未读取到 JNI 键值: {key}")))?;
    parse_freesync_raw(*val, on_val)
        .ok_or_else(|| AdbError::CommandFailed(format!("FreeSync 寄存器值异常: {key}={val}")))
}

/// 查询设备当前全部游戏特性的真实硬件/系统状态（未知不默认）
pub fn query_game_parameters(adb: &AdbDevice) -> Result<GameParameters, AdbError> {
    let settings = adb.get_settings(&[
        "tv_picture_video_game_mode",
        "picture_mode",
        "picture_preset_scenario",
        "front_sight_index",
        "mt_game_dynamic_ft",
        "mt_game_scope",
        "mt_game_scope_night",
        "monitor_menu_fps_counter",
        "monitor_menu_stopwatch",
        "monitor_menu_timer",
        "mitv.tvplayer.hdmi.last.source",
    ])?;
    let current_source = settings.get("mitv.tvplayer.hdmi.last.source").cloned();
    let is_dp = current_source
        .as_deref()
        .and_then(|s| validate_source(s).ok());
    let (freesync, mode_320, jni_pic_mode, jni_game_mode) = if let Some(dp) = is_dp {
        let (fs_key, fs_on) = get_freesync_param_for_source(dp);
        let (hz_key, hz_on, _) = get_320hz_param_for_source(dp);
        let values = crate::device::jni::jni_batch_get_or_single(
            adb,
            &[
                hz_key,
                fs_key,
                "g_video__picture_mode",
                "g_video__vid_game_mode",
            ],
        )?;
        (
            values.get(fs_key).and_then(|&v| parse_freesync_raw(v, fs_on)),
            values.get(hz_key).map(|v| *v == hz_on),
            values.get("g_video__picture_mode").copied().filter(|&v| v >= 0),
            values
                .get("g_video__vid_game_mode")
                .copied()
                .filter(|&v| v == 0 || v == 1)
                .map(|v| v == 1),
        )
    } else {
        let values = crate::device::jni::jni_batch_get_or_single(
            adb,
            &["g_video__picture_mode", "g_video__vid_game_mode"],
        )
        .unwrap_or_default();
        (
            None,
            None,
            values.get("g_video__picture_mode").copied().filter(|&v| v >= 0),
            values
                .get("g_video__vid_game_mode")
                .copied()
                .filter(|&v| v == 0 || v == 1)
                .map(|v| v == 1),
        )
    };

    let front_sight_index = settings
        .get("front_sight_index")
        .cloned()
        .and_then(|s| s.trim().parse::<u32>().ok());

    let dynamic_front_sight =
        settings
            .get("mt_game_dynamic_ft")
            .cloned()
            .and_then(|s| match s.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            });

    let sniper_scope = settings
        .get("mt_game_scope")
        .cloned()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&c| SNIPER_SCOPE_CODES.contains(&c));

    let sniper_night_vision =
        settings
            .get("mt_game_scope_night")
            .cloned()
            .and_then(|s| match s.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            });

    let fps_counter = settings
        .get("monitor_menu_fps_counter")
        .cloned()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&v| v <= 2);

    let stopwatch = settings
        .get("monitor_menu_stopwatch")
        .cloned()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&v| v <= 1);

    let timer = settings
        .get("monitor_menu_timer")
        .cloned()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&v| TIMER_VALUES.contains(&v));

    let picture_mode_from_jni = jni_pic_mode.is_some();
    let picture_mode = jni_pic_mode.or_else(|| {
        settings
            .get("picture_mode")
            .cloned()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .filter(|&v| v >= 0)
    });

    let video_game_mode = jni_game_mode.or_else(|| {
        settings
            .get("tv_picture_video_game_mode")
            .and_then(|s| match s.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            })
    });

    Ok(GameParameters {
        video_game_mode,
        freesync,
        mode_320,
        front_sight_index,
        dynamic_front_sight,
        sniper_scope,
        sniper_night_vision,
        fps_counter,
        stopwatch,
        timer,
        picture_mode,
        picture_mode_from_jni,
        current_source,
    })
}

/// 设置 FreeSync 状态
/// 必须先读源且验证 23/24/29/30，未知源报错禁写，严禁 unwrap_or_default 走 HDMI
/// 关时恢复原模式必须先于 refresh_pq 且失败不能吞
pub fn set_freesync(
    adb: &AdbDevice,
    enabled: bool,
    restore_mode: Option<i32>,
) -> Result<(), AdbError> {
    let source_str = adb.get_setting("mitv.tvplayer.hdmi.last.source")?;
    let is_dp = validate_source(&source_str)?;

    let (key, on_val) = get_freesync_param_for_source(is_dp);
    let target_val = if enabled { on_val } else { 0 };

    jni_set(adb, key, target_val, 3)?;

    // 关闭 FreeSync 且有记忆模式时：同时写 MTK 底层模式寄存器与 Settings，再刷新 PQ（失败不得吞）
    if !enabled {
        if let Some(prev) = restore_mode {
            jni_set(adb, "g_video__picture_mode", prev, 3)?;
            adb.put_setting("picture_mode", &prev.to_string())?;
        }
    }

    refresh_pq(adb)?;
    Ok(())
}

/// FreeSync 开启/关闭时的后台权威记忆决策
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreesyncMemoryAction {
    /// FreeSync 状态未发生变化，保持现有记忆不变
    Keep,
    /// FreeSync 由关切开：更新本次恢复目标（非游戏模式记为 Some(mode)，原本已在游戏模式则清空为 None）
    Record(Option<i32>),
    /// FreeSync 由开切关：按本次记忆目标恢复画面模式（若为 None 则不改模式）
    Restore(Option<i32>),
}

/// 根据本次操作前的真实硬件回读计算 FreeSync 模式记忆动作：
/// - 仅信任实时 JNI 画面模式（`picture_mode_from_jni == true`），绝不把 Settings 过期缓存存成恢复目标；
/// - 若在游戏模式下开启 FreeSync，显式返回 `Record(None)` 以清空历史无关目标，避免关闭后误切回旧标准模式。
pub fn resolve_freesync_memory_action(
    enabled: bool,
    current: &GameParameters,
    existing_memory: Option<i32>,
) -> Result<FreesyncMemoryAction, String> {
    let Some(currently_enabled) = current.freesync else {
        return Err("无法确认当前 FreeSync 硬件状态，未执行切换".into());
    };
    if enabled && !currently_enabled {
        if !current.picture_mode_from_jni {
            return Err("无法从硬件寄存器读取原画面模式，未切换 FreeSync".into());
        }
        let mode = current
            .picture_mode
            .filter(|&m| m >= 0)
            .ok_or_else(|| "无法读取原画面模式，未切换 FreeSync".to_string())?;
        if is_game_picture_mode(mode) {
            Ok(FreesyncMemoryAction::Record(None))
        } else {
            Ok(FreesyncMemoryAction::Record(Some(mode)))
        }
    } else if !enabled && currently_enabled {
        Ok(FreesyncMemoryAction::Restore(existing_memory))
    } else {
        Ok(FreesyncMemoryAction::Keep)
    }
}

/// 校验关闭 FreeSync 后的硬件回读是否确认已关闭 FreeSync 且真实 JNI 画面模式切回到目标模式（或同大类等价模式）
pub fn is_freesync_restore_verified(params: &GameParameters, target_mode: i32) -> bool {
    if params.freesync != Some(false) || !params.picture_mode_from_jni {
        return false;
    }
    let Some(actual) = params.picture_mode.filter(|&m| m >= 0) else {
        return false;
    };
    if actual == target_mode {
        return true;
    }
    [
        crate::device::picture::PictureModePreset::Standard,
        crate::device::picture::PictureModePreset::Game,
        crate::device::picture::PictureModePreset::Movie,
    ]
    .into_iter()
    .any(|preset| preset.matches_mtk_mode(target_mode) && preset.matches_mtk_mode(actual))
}

/// 后台常驻准星游戏模式联动决策结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrosshairAutoDecision {
    /// 刚进入游戏模式：恢复之前记忆的准星样式（1..=5）
    Restore { index: u32 },
    /// 刚退出游戏模式：记忆当前准星样式并自动隐藏为 0
    HideAndRemember { previous_index: i32 },
}

/// 后台常驻准星游戏模式联动状态机（不依赖 GPUI 页面存活）
#[derive(Debug, Default)]
pub struct CrosshairAutoTracker {
    generation: u64,
    last_game_mode: Option<bool>,
}

impl CrosshairAutoTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.last_game_mode = None;
    }

    pub fn has_baseline(&self, generation: u64) -> bool {
        self.generation == generation && self.last_game_mode.is_some()
    }

    /// 仅根据最新观测计算联动决策，不提前推进状态（确保硬件写入失败时后续可重试）
    pub fn plan(
        &mut self,
        generation: u64,
        params: &GameParameters,
        enabled: bool,
        crosshair_memory: Option<i32>,
    ) -> Option<CrosshairAutoDecision> {
        if self.generation != generation {
            self.generation = generation;
            self.last_game_mode = None;
        }
        let previous = self.last_game_mode;
        let current = params.game_mode_active();
        if !enabled {
            return None;
        }
        match (previous, current) {
            (Some(false), Some(true)) => {
                if params.front_sight_index == Some(0) {
                    if let Some(mem) = crosshair_memory.filter(|&v| (1..=5).contains(&v)) {
                        return Some(CrosshairAutoDecision::Restore { index: mem as u32 });
                    }
                }
                None
            }
            (Some(true), Some(false)) => {
                let cur_sight = params.front_sight_index.unwrap_or(0);
                if (1..=5).contains(&cur_sight) {
                    return Some(CrosshairAutoDecision::HideAndRemember {
                        previous_index: cur_sight as i32,
                    });
                }
                None
            }
            _ => None,
        }
    }

    /// 在无需写入或硬件写入确认完成后推进已观测的游戏模式基线
    pub fn commit(&mut self, generation: u64, params: &GameParameters) {
        if self.generation != generation {
            self.generation = generation;
            self.last_game_mode = None;
        }
        if let Some(current) = params.game_mode_active() {
            self.last_game_mode = Some(current);
        }
    }
}

/// 设置 320Hz 竞技刷新率模式
/// 必须先读源且验证 23/24/29/30，未知源报错禁写
pub fn set_320hz(adb: &AdbDevice, enabled: bool) -> Result<(), AdbError> {
    let source_str = adb.get_setting("mitv.tvplayer.hdmi.last.source")?;
    let is_dp = validate_source(&source_str)?;

    let (key, on_val, off_val) = get_320hz_param_for_source(is_dp);
    let target_val = if enabled { on_val } else { off_val };

    jni_set(adb, key, target_val, 3)?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置准星索引 (0..5)
/// 仅已确认的游戏画面预设执行 14 -> 500ms -> 原编号重载。
/// 硬件游戏开关/FreeSync 开启而 Settings 保留非游戏编号时，仅刷新 PQ。
pub fn set_front_sight(adb: &AdbDevice, index: u32, is_game_mode: bool) -> Result<(), AdbError> {
    if index > 5 {
        return Err(AdbError::CommandFailed(format!(
            "准星样式必须在 0..5 之间，非法值: {}",
            index
        )));
    }

    // 优先读取实时 JNI 硬件模式，避免 Settings 残留旧 HDR/SDR 模式导致临时切换 18/14 错位
    let raw_mode = if is_game_mode {
        crate::device::jni::jni_batch_get_or_single(adb, &["g_video__picture_mode"])
            .ok()
            .and_then(|m| m.get("g_video__picture_mode").copied())
            .filter(|&m| m >= 0)
            .or_else(|| {
                adb.get_setting("picture_mode")
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .filter(|&m| m >= 0)
            })
    } else {
        None
    };
    let reload_mode = front_sight_reload_mode(is_game_mode, raw_mode);
    adb.put_setting("front_sight_index", &index.to_string())?;

    if let Some(mode) = reload_mode {
        let temp_standard_mode = if crate::device::picture::is_hdr_picture_mode(mode) {
            18
        } else {
            14
        };
        crate::device::picture::set_picture_mode(adb, temp_standard_mode)?;
        std::thread::sleep(std::time::Duration::from_millis(500));
        crate::device::picture::set_picture_mode(adb, mode)?;
    } else {
        refresh_pq(adb)?;
    }

    Ok(())
}

fn front_sight_reload_mode(is_game_mode: bool, raw_mode: Option<i32>) -> Option<i32> {
    raw_mode.filter(|&mode| is_game_mode && is_game_picture_mode(mode))
}

/// 设置动态准星 (0: 关, 1: 开)
pub fn set_dynamic_front_sight(adb: &AdbDevice, enabled: bool) -> Result<(), AdbError> {
    let val = if enabled { "1" } else { "0" };
    adb.put_setting("mt_game_dynamic_ft", val)?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置狙击镜 (代码必须为 0, 1, 3, 5, 7, 10 之一，禁止现有 clamp 0..3 错误)
pub fn set_sniper_scope(adb: &AdbDevice, code: u32) -> Result<(), AdbError> {
    validate_sniper_scope(code)?;
    adb.put_setting("mt_game_scope", &code.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置狙击镜夜视 (0: 关, 1: 开)
pub fn set_sniper_night_vision(adb: &AdbDevice, enabled: bool) -> Result<(), AdbError> {
    let val = if enabled { "1" } else { "0" };
    adb.put_setting("mt_game_scope_night", val)?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置 FPS 计数器 (0: 关, 1: 刷新率, 2: 柱状图)
pub fn set_fps_counter(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    if val > 2 {
        return Err(AdbError::CommandFailed(format!(
            "FPS 计数器选项必须在 0..2 之间: {}",
            val
        )));
    }
    adb.put_setting("monitor_menu_fps_counter", &val.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置秒表 (0: 关, 1: 开)
pub fn set_stopwatch(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    if val > 1 {
        return Err(AdbError::CommandFailed(format!(
            "秒表选项必须在 0..1 之间: {}",
            val
        )));
    }
    adb.put_setting("monitor_menu_stopwatch", &val.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置定时器 (0, 60, 300, 1800, 3600)
pub fn set_timer(adb: &AdbDevice, seconds: u32) -> Result<(), AdbError> {
    validate_timer_seconds(seconds)?;
    adb.put_setting("monitor_menu_timer", &seconds.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 切换游戏模式及相关依赖参数的应用计划
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SwitchGameApplyPlan {
    pub switch_to_game: bool,
    pub front_sight: Option<u32>,
    pub dynamic_front_sight: Option<bool>,
    pub sniper_scope: Option<u32>,
    pub sniper_night_vision: Option<bool>,
}

/// 纯步骤执行器抽象接口，支持单元测试回归与实机注入
pub trait GameStepExecutor {
    fn switch_to_game_mode(&mut self) -> Result<(), AdbError>;
    fn set_front_sight(&mut self, index: u32) -> Result<(), AdbError>;
    fn set_dynamic_front_sight(&mut self, enabled: bool) -> Result<(), AdbError>;
    fn set_sniper_scope(&mut self, code: u32) -> Result<(), AdbError>;
    fn set_sniper_night_vision(&mut self, enabled: bool) -> Result<(), AdbError>;
    fn refresh_pq(&mut self) -> Result<(), AdbError>;
}

/// 生产环境真实 ADB 设备步骤执行器
pub struct RealGameStepExecutor<'a>(pub &'a AdbDevice, pub bool);

impl<'a> GameStepExecutor for RealGameStepExecutor<'a> {
    fn switch_to_game_mode(&mut self) -> Result<(), AdbError> {
        // 以当前真实硬件画面模式判断是否处于 HDR 信号（g_video__vid_hdr 只是总开关，不能用来判定信号）
        let is_hdr = crate::device::jni::jni_batch_get_or_single(self.0, &["g_video__picture_mode"])
            .ok()
            .and_then(|m| m.get("g_video__picture_mode").copied())
            .filter(|&mode| mode >= 0)
            .map(crate::device::picture::is_hdr_picture_mode)
            .or_else(crate::device::hdr::query_configured_hdr)
            .unwrap_or(false);
        let target_mode = crate::device::picture::PictureModePreset::Game.target_mtk_mode(is_hdr);
        crate::device::picture::set_picture_mode(self.0, target_mode)
    }

    fn set_front_sight(&mut self, index: u32) -> Result<(), AdbError> {
        set_front_sight(self.0, index, self.1)
    }

    fn set_dynamic_front_sight(&mut self, enabled: bool) -> Result<(), AdbError> {
        set_dynamic_front_sight(self.0, enabled)
    }

    fn set_sniper_scope(&mut self, code: u32) -> Result<(), AdbError> {
        set_sniper_scope(self.0, code)
    }

    fn set_sniper_night_vision(&mut self, enabled: bool) -> Result<(), AdbError> {
        set_sniper_night_vision(self.0, enabled)
    }

    fn refresh_pq(&mut self) -> Result<(), AdbError> {
        refresh_pq(self.0)
    }
}

/// 执行模式切换与相关依赖参数下发的纯步骤执行器
/// 步骤Err立即停止、发包含步骤名的AdbOperationFailed，绝不继续启用依赖
pub fn execute_switch_game_apply_steps<E: GameStepExecutor>(
    executor: &mut E,
    plan: &SwitchGameApplyPlan,
) -> Result<(), (&'static str, AdbError)> {
    if let Some(fs) = plan.front_sight {
        executor.set_front_sight(fs).map_err(|e| ("设置准星", e))?;
    }

    if let Some(dyn_fs) = plan.dynamic_front_sight {
        executor
            .set_dynamic_front_sight(dyn_fs)
            .map_err(|e| ("设置动态准星", e))?;
    }

    if let Some(sc) = plan.sniper_scope {
        executor
            .set_sniper_scope(sc)
            .map_err(|e| ("设置狙击镜", e))?;
    }

    if let Some(nv) = plan.sniper_night_vision {
        executor
            .set_sniper_night_vision(nv)
            .map_err(|e| ("设置狙击夜视", e))?;
    }

    if plan.switch_to_game {
        executor
            .switch_to_game_mode()
            .map_err(|e| ("切换游戏模式", e))?;
    }

    if !plan.switch_to_game {
        executor.refresh_pq().map_err(|e| ("刷新PQ画质参数", e))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_source_contract() {
        assert_eq!(validate_source("29").unwrap(), true);
        assert_eq!(validate_source("30").unwrap(), true);
        assert_eq!(validate_source(" 29 \n").unwrap(), true);

        assert_eq!(validate_source("23").unwrap(), false);
        assert_eq!(validate_source("24").unwrap(), false);

        assert!(validate_source("").is_err());
        assert!(validate_source("hdmi").is_err());
        assert!(validate_source("1").is_err());
        assert!(validate_source("31").is_err());
    }

    #[test]
    fn test_sniper_scope_codes_contract() {
        for &valid in &[0, 1, 3, 5, 7, 10] {
            assert!(validate_sniper_scope(valid).is_ok());
        }

        // 禁止 0..3 clamp，比如 2、4、6、8、11 都必须被明确拒绝
        assert!(validate_sniper_scope(2).is_err());
        assert!(validate_sniper_scope(4).is_err());
        assert!(validate_sniper_scope(6).is_err());
        assert!(validate_sniper_scope(8).is_err());
        assert!(validate_sniper_scope(11).is_err());
    }

    #[test]
    fn test_timer_values_contract() {
        for &valid in &[0, 60, 300, 1800, 3600] {
            assert!(validate_timer_seconds(valid).is_ok());
        }
        assert!(validate_timer_seconds(1).is_err());
        assert!(validate_timer_seconds(100).is_err());
    }

    #[test]
    fn test_freesync_and_320hz_params() {
        // DP: adaptive_sync 1, 320hz 开 3 关 2
        let (fs_key, fs_on) = get_freesync_param_for_source(true);
        assert_eq!(fs_key, "g_video__dp_adaptive_sync");
        assert_eq!(fs_on, 1);

        let (hz_key, hz_on, hz_off) = get_320hz_param_for_source(true);
        assert_eq!(hz_key, "g_fusion_picture__dp_edid_version");
        assert_eq!(hz_on, 3);
        assert_eq!(hz_off, 2);

        // HDMI: freesync 3, 320hz 开 6 关 1
        let (fs_key, fs_on) = get_freesync_param_for_source(false);
        assert_eq!(fs_key, "g_video__freesync_switch");
        assert_eq!(fs_on, 3);

        let (hz_key, hz_on, hz_off) = get_320hz_param_for_source(false);
        assert_eq!(hz_key, "g_fusion_picture__hdmi_edid_version");
        assert_eq!(hz_on, 6);
        assert_eq!(hz_off, 1);
    }

    #[test]
    fn test_freesync_memory_suspended_toggle() {
        assert_eq!(is_freesync_memory_suspended(), false);
        set_freesync_memory_suspended(true);
        assert_eq!(is_freesync_memory_suspended(), true);
        set_freesync_memory_suspended(false);
        assert_eq!(is_freesync_memory_suspended(), false);
    }

    #[test]
    fn test_game_parameters_unknown_no_default() {
        let params = GameParameters::default();
        // 契约：所有字段必须为 None，未知不默认！
        assert_eq!(params.freesync, None);
        assert_eq!(params.mode_320, None);
        assert_eq!(params.front_sight_index, None);
        assert_eq!(params.dynamic_front_sight, None);
        assert_eq!(params.sniper_scope, None);
        assert_eq!(params.sniper_night_vision, None);
        assert_eq!(params.fps_counter, None);
        assert_eq!(params.stopwatch, None);
        assert_eq!(params.timer, None);
        assert_eq!(params.picture_mode, None);
        assert_eq!(params.current_source, None);
    }

    #[test]
    fn game_mode_uses_freesync_hardware_state_when_picture_setting_is_stale() {
        // 实机可能出现非游戏画面编号（如 HDR 标准 15 / SDR 标准 14）但 FreeSync JNI 已开启的场景
        let mut params = GameParameters {
            picture_mode: Some(15), freesync: Some(true), ..Default::default()
        };
        assert_eq!(params.game_mode_active(), Some(true));
        params.picture_mode = None;
        assert_eq!(params.game_mode_active(), Some(true));
        params.freesync = None;
        assert_eq!(params.game_mode_active(), None);
        params.freesync = Some(false);
        assert_eq!(params.game_mode_active(), None);
        params.picture_mode = Some(14);
        assert_eq!(params.game_mode_active(), Some(false));
        params.picture_mode = Some(15);
        assert_eq!(params.game_mode_active(), Some(false));
        // 全部 MTK 游戏模式编号：SDR 游戏(10, 64..=68)、HDR 游戏(16, 25..=29)、杜比游戏(13)
        for mode in [10, 64, 65, 66, 67, 68, 16, 25, 26, 27, 28, 29, 13] {
            params.picture_mode = Some(mode);
            assert_eq!(params.game_mode_active(), Some(true), "mode {mode}");
        }
    }

    #[test]
    fn game_mode_reads_device_switch_without_relying_on_freesync() {
        let mut params = GameParameters {
            video_game_mode: Some(true), picture_mode: Some(14),
            freesync: Some(false), ..Default::default()
        };
        assert_eq!(params.game_mode_active(), Some(true));
        params.video_game_mode = Some(false);
        assert_eq!(params.game_mode_active(), Some(false));
        params.picture_mode = None;
        assert_eq!(params.game_mode_active(), Some(false));
        params.freesync = Some(true);
        assert_eq!(params.game_mode_active(), Some(true));
    }

    #[test]
    fn unrecognized_picture_mode_does_not_confirm_a_game_mode_exit() {
        let params = GameParameters { picture_mode: Some(999), ..Default::default() };
        assert_eq!(params.game_mode_active(), None);
    }

    #[test]
    fn crosshair_reload_preserves_game_presets_and_never_rewrites_retained_modes() {
        for mode in [None, Some(15), Some(18), Some(14), Some(999)] {
            assert_eq!(front_sight_reload_mode(true, mode), None);
        }
        for mode in [10, 64, 16, 25, 29, 13] {
            assert_eq!(front_sight_reload_mode(true, Some(mode)), Some(mode));
            assert_eq!(front_sight_reload_mode(false, Some(mode)), None);
        }
    }

    #[test]
    fn test_options_arrays_integrity() {
        assert_eq!(FRONT_SIGHT_OPTIONS.len(), 6);
        assert_eq!(SNIPER_SCOPE_OPTIONS.len(), 6);
        assert_eq!(FPS_COUNTER_OPTIONS.len(), 3);
        assert_eq!(STOPWATCH_OPTIONS.len(), 2);
        assert_eq!(TIMER_OPTIONS.len(), 5);
    }

    #[derive(Default)]
    struct MockGameStepExecutor {
        calls: Vec<String>,
        fail_mode: bool,
        fail_sight: bool,
        fail_dynamic: bool,
        fail_scope: bool,
        fail_night_vision: bool,
        fail_refresh: bool,
    }

    impl GameStepExecutor for MockGameStepExecutor {
        fn switch_to_game_mode(&mut self) -> Result<(), AdbError> {
            self.calls.push("switch_to_game_mode".into());
            if self.fail_mode {
                Err(AdbError::CommandFailed("mode err".into()))
            } else {
                Ok(())
            }
        }
        fn set_front_sight(&mut self, index: u32) -> Result<(), AdbError> {
            self.calls.push(format!("set_front_sight({})", index));
            if self.fail_sight {
                Err(AdbError::CommandFailed("sight err".into()))
            } else {
                Ok(())
            }
        }
        fn set_dynamic_front_sight(&mut self, enabled: bool) -> Result<(), AdbError> {
            self.calls
                .push(format!("set_dynamic_front_sight({})", enabled));
            if self.fail_dynamic {
                Err(AdbError::CommandFailed("dyn err".into()))
            } else {
                Ok(())
            }
        }
        fn set_sniper_scope(&mut self, code: u32) -> Result<(), AdbError> {
            self.calls.push(format!("set_sniper_scope({})", code));
            if self.fail_scope {
                Err(AdbError::CommandFailed("scope err".into()))
            } else {
                Ok(())
            }
        }
        fn set_sniper_night_vision(&mut self, enabled: bool) -> Result<(), AdbError> {
            self.calls
                .push(format!("set_sniper_night_vision({})", enabled));
            if self.fail_night_vision {
                Err(AdbError::CommandFailed("night err".into()))
            } else {
                Ok(())
            }
        }
        fn refresh_pq(&mut self) -> Result<(), AdbError> {
            self.calls.push("refresh_pq".into());
            if self.fail_refresh {
                Err(AdbError::CommandFailed("refresh err".into()))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn test_mode_failure_stops_before_refresh() {
        let mut executor = MockGameStepExecutor {
            fail_mode: true,
            ..Default::default()
        };
        let plan = SwitchGameApplyPlan {
            switch_to_game: true,
            front_sight: Some(1),
            dynamic_front_sight: Some(true),
            sniper_scope: Some(1),
            sniper_night_vision: Some(true),
        };
        let res = execute_switch_game_apply_steps(&mut executor, &plan);
        assert!(res.is_err());
        assert_eq!(res.unwrap_err().0, "切换游戏模式");
        assert_eq!(
            executor.calls,
            vec![
                "set_front_sight(1)",
                "set_dynamic_front_sight(true)",
                "set_sniper_scope(1)",
                "set_sniper_night_vision(true)",
                "switch_to_game_mode"
            ]
        );
    }

    #[test]
    fn test_front_sight_failure_no_dynamic() {
        let mut executor = MockGameStepExecutor {
            fail_sight: true,
            ..Default::default()
        };
        let plan = SwitchGameApplyPlan {
            switch_to_game: false,
            front_sight: Some(2),
            dynamic_front_sight: Some(true),
            sniper_scope: None,
            sniper_night_vision: None,
        };
        let res = execute_switch_game_apply_steps(&mut executor, &plan);
        assert!(res.is_err());
        assert_eq!(res.unwrap_err().0, "设置准星");
        assert_eq!(executor.calls, vec!["set_front_sight(2)"]);
    }

    #[test]
    fn test_sniper_scope_failure_no_night_vision() {
        let mut executor = MockGameStepExecutor {
            fail_scope: true,
            ..Default::default()
        };
        let plan = SwitchGameApplyPlan {
            switch_to_game: false,
            front_sight: None,
            dynamic_front_sight: None,
            sniper_scope: Some(3),
            sniper_night_vision: Some(true),
        };
        let res = execute_switch_game_apply_steps(&mut executor, &plan);
        assert!(res.is_err());
        assert_eq!(res.unwrap_err().0, "设置狙击镜");
        assert_eq!(executor.calls, vec!["set_sniper_scope(3)"]);
    }

    #[test]
    fn test_all_steps_success_executed_in_order() {
        let mut executor = MockGameStepExecutor::default();
        let plan = SwitchGameApplyPlan {
            switch_to_game: true,
            front_sight: Some(1),
            dynamic_front_sight: Some(true),
            sniper_scope: Some(5),
            sniper_night_vision: Some(true),
        };
        let res = execute_switch_game_apply_steps(&mut executor, &plan);
        assert!(res.is_ok());
        assert_eq!(
            executor.calls,
            vec![
                "set_front_sight(1)",
                "set_dynamic_front_sight(true)",
                "set_sniper_scope(5)",
                "set_sniper_night_vision(true)",
                "switch_to_game_mode"
            ]
        );
    }

    #[test]
    fn freesync_restore_verification_requires_hardware_readback_match() {
        // 原始寄存器异常值 -1 不得视为关闭
        assert_eq!(parse_freesync_raw(-1, 1), None);
        assert_eq!(parse_freesync_raw(0, 1), Some(false));
        assert_eq!(parse_freesync_raw(1, 1), Some(true));
        assert_eq!(parse_freesync_raw(2, 2), Some(true));
        assert_eq!(parse_freesync_raw(1, 2), None);

        // FreeSync 已关且实时 JNI 画面模式已切回 SDR 标准 14 -> 通过
        let verified = GameParameters {
            freesync: Some(false),
            picture_mode: Some(14),
            picture_mode_from_jni: true,
            ..Default::default()
        };
        assert!(is_freesync_restore_verified(&verified, 14));
        // Settings 恰好等于目标 14，但 JNI 画面模式缺失 -> 严禁误判为硬件已恢复
        let cached_only = GameParameters {
            freesync: Some(false),
            picture_mode: Some(14),
            picture_mode_from_jni: false,
            ..Default::default()
        };
        assert!(!is_freesync_restore_verified(&cached_only, 14));
        // 同大类等价实时 JNI 模式（如 HDR 标准 18 与 SDR 标准 14）允许确认
        let hdr_std = GameParameters {
            freesync: Some(false),
            picture_mode: Some(18),
            picture_mode_from_jni: true,
            ..Default::default()
        };
        assert!(is_freesync_restore_verified(&hdr_std, 14));
        // 实时 JNI 仍停留在游戏模式 10 -> 硬件未恢复
        let still_game = GameParameters {
            freesync: Some(false),
            picture_mode: Some(10),
            picture_mode_from_jni: true,
            ..Default::default()
        };
        assert!(!is_freesync_restore_verified(&still_game, 14));
        let still_on = GameParameters {
            freesync: Some(true),
            picture_mode: Some(14),
            picture_mode_from_jni: true,
            ..Default::default()
        };
        assert!(!is_freesync_restore_verified(&still_on, 14));
        assert!(!is_freesync_restore_verified(&GameParameters::default(), 14));
    }

    #[test]
    fn crosshair_auto_tracker_handles_background_game_mode_transitions_and_retries_on_failure() {
        let mut tracker = CrosshairAutoTracker::new();
        let in_game_with_sight = GameParameters {
            video_game_mode: Some(true),
            picture_mode: Some(10),
            picture_mode_from_jni: true,
            front_sight_index: Some(2),
            ..Default::default()
        };
        let sdr_standard_with_sight = GameParameters {
            video_game_mode: Some(false),
            picture_mode: Some(14),
            picture_mode_from_jni: true,
            front_sight_index: Some(2),
            ..Default::default()
        };
        let in_game_hidden = GameParameters {
            video_game_mode: Some(true),
            picture_mode: Some(10),
            picture_mode_from_jni: true,
            front_sight_index: Some(0),
            ..Default::default()
        };

        // 首次观测建立基线
        assert_eq!(tracker.plan(1, &in_game_with_sight, true, None), None);
        tracker.commit(1, &in_game_with_sight);

        // 离开游戏模式 -> 决策隐藏并记忆样式 2；模拟写入失败不调用 commit，下次仍能重试
        assert_eq!(
            tracker.plan(1, &sdr_standard_with_sight, true, None),
            Some(CrosshairAutoDecision::HideAndRemember { previous_index: 2 })
        );
        assert_eq!(
            tracker.plan(1, &sdr_standard_with_sight, true, None),
            Some(CrosshairAutoDecision::HideAndRemember { previous_index: 2 })
        );
        // 写入成功后 commit 推进状态
        tracker.commit(1, &sdr_standard_with_sight);

        // 重新进入游戏模式 -> 恢复样式 2
        assert_eq!(
            tracker.plan(1, &in_game_hidden, true, Some(2)),
            Some(CrosshairAutoDecision::Restore { index: 2 })
        );
        tracker.commit(1, &in_game_hidden);

        // 切设备代次后重置基线，不跨代次误触发
        assert_eq!(tracker.plan(2, &sdr_standard_with_sight, true, Some(2)), None);
    }

    #[test]
    fn freesync_memory_action_clears_stale_target_from_game_mode_and_rejects_cached_mode() {
        // 1. 已有历史记忆 14，但本次是从真实 JNI 游戏模式 10 开启 FreeSync -> 必须清空为 None，不得沿用 14
        let from_game = GameParameters {
            freesync: Some(false),
            picture_mode: Some(10),
            picture_mode_from_jni: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_freesync_memory_action(true, &from_game, Some(14)),
            Ok(FreesyncMemoryAction::Record(None))
        );

        // 2. 开启前 JNI 模式缺失、Settings 残留旧 HDR 模式 18 -> 拒绝把过期缓存当作恢复目标
        let cached_only = GameParameters {
            freesync: Some(false),
            picture_mode: Some(18),
            picture_mode_from_jni: false,
            ..Default::default()
        };
        assert!(resolve_freesync_memory_action(true, &cached_only, Some(14)).is_err());

        // 3. 从真实 JNI 标准模式 14 开启 -> 记录 Some(14)
        let from_standard = GameParameters {
            freesync: Some(false),
            picture_mode: Some(14),
            picture_mode_from_jni: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_freesync_memory_action(true, &from_standard, None),
            Ok(FreesyncMemoryAction::Record(Some(14)))
        );

        // 4. 从开启状态关闭 -> 返回本次记录目标
        let closing = GameParameters {
            freesync: Some(true),
            picture_mode: Some(10),
            picture_mode_from_jni: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_freesync_memory_action(false, &closing, Some(14)),
            Ok(FreesyncMemoryAction::Restore(Some(14)))
        );
        assert_eq!(
            resolve_freesync_memory_action(false, &closing, None),
            Ok(FreesyncMemoryAction::Restore(None))
        );

        // 5. 当前 FreeSync 硬件状态未知（如寄存器返回 -1 -> None）时，不得误走 Keep 继续改写硬件或沿用旧目标
        let unknown = GameParameters {
            freesync: None,
            picture_mode: Some(10),
            picture_mode_from_jni: true,
            ..Default::default()
        };
        assert!(resolve_freesync_memory_action(true, &unknown, Some(14)).is_err());
        assert!(resolve_freesync_memory_action(false, &unknown, Some(14)).is_err());
    }
}
