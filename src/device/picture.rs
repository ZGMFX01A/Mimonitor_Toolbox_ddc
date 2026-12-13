use crate::adb::{AdbDevice, AdbError};
use crate::device::jni::{
    check_and_heal_jar, ensure_jar_ready, jni_get, jni_set, jni_set_color_gains,
    jni_set_hdr_tone_mapping, refresh_pq,
};
use serde::{Deserialize, Serialize};

/// 自定义色温对应的小米 UI 枚举值（对应 MTK 寄存器值 0）
pub const CUSTOM_COLOR_TEMP_VALUE: i32 = 3;

/// 小米 UI 色温枚举 <-> MTK `g_video__clr_temp` 底层枚举映射对照
/// 来源：固件 `PictureSettingsManager.java` & `PictureSettingsManagerImpl.convertColorTempToMtk`
pub const XIAOMI_TO_MTK_COLOR_TEMP: &[(i32, i32)] = &[
    (0, 1), // 冷色 (COLOR_TEMP_COOL)
    (1, 2), // 标准 (COLOR_TEMP_STANDARD)
    (2, 3), // 暖色 (COLOR_TEMP_WARM)
    (3, 0), // 自定义 (COLOR_TEMP_USER)
    (4, 4), // 偏冷 (COLOR_TEMP_Rather_COOL)
    (5, 5), // 偏暖 (COLOR_TEMP_Rather_WARM)
    (8, 6), // 原色 (COLOR_TEMP_PRIMARY)
];

pub fn xiaomi_to_mtk_color_temp(val: i32) -> Option<i32> {
    XIAOMI_TO_MTK_COLOR_TEMP
        .iter()
        .find(|&&(x, _)| x == val)
        .map(|&(_, m)| m)
}

pub fn mtk_to_xiaomi_color_temp(val: i32) -> Option<i32> {
    XIAOMI_TO_MTK_COLOR_TEMP
        .iter()
        .find(|&&(_, m)| m == val)
        .map(|&(x, _)| x)
}

/// HDR Tone Mapping UI 枚举 <-> MTK `g_video__vid_hdr_tone_mapping_mode` 枚举映射
/// 来源：固件 `SystemControlManager.convertHDRColorTuneValueToMtk` & `arrays.xml`
pub const HDR_TONE_MAPPING_UI_TO_MTK: &[(u32, i32)] = &[
    (0, 5), // HGiG（关闭色调映射自动启用 HGiG）
    (1, 0), // 层次
    (2, 2), // 动态
    (3, 1), // 明亮
];

pub fn hdr_tone_mapping_ui_to_mtk(ui_val: u32) -> Option<i32> {
    HDR_TONE_MAPPING_UI_TO_MTK
        .iter()
        .find(|&&(u, _)| u == ui_val)
        .map(|&(_, m)| m)
}

pub fn hdr_tone_mapping_mtk_to_ui(mtk_val: i32) -> Option<u32> {
    HDR_TONE_MAPPING_UI_TO_MTK
        .iter()
        .find(|&&(_, m)| m == mtk_val)
        .map(|&(u, _)| u)
}

/// 画面设置页常用三档模式抽象（用于按当前 SDR/HDR 信号自动映射到正确的 MTK 底层模式 ID）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureModePreset {
    /// 标准模式（显示器外接源：SDR=14，HDR=18）
    Standard,
    /// 游戏模式（SDR=10，HDR=16）
    Game,
    /// 电影模式（SDR=9，HDR=17）
    Movie,
}

impl PictureModePreset {
    /// 根据当前是否处于 HDR 状态，返回写入 `g_video__picture_mode` 的 MTK 底层模式编号
    pub fn target_mtk_mode(self, is_hdr: bool) -> i32 {
        match (self, is_hdr) {
            (Self::Standard, false) => 14,
            (Self::Standard, true) => 18,
            (Self::Game, false) => 10,
            (Self::Game, true) => 16,
            (Self::Movie, false) => 9,
            (Self::Movie, true) => 17,
        }
    }

    /// 判断给定的 MTK 底层模式编号（含对应子预设）是否归属于该大类模式
    pub fn matches_mtk_mode(self, mode: i32) -> bool {
        match self {
            Self::Standard => is_standard_picture_mode(mode),
            Self::Game => is_game_picture_mode(mode),
            Self::Movie => is_movie_picture_mode(mode),
        }
    }

    /// 获取该模式在当前 SDR/HDR 上下文下的按钮中文标签
    pub fn display_label(self, is_hdr: bool) -> &'static str {
        match (self, is_hdr) {
            (Self::Standard, false) => "标准模式",
            (Self::Standard, true) => "HDR 标准",
            (Self::Game, false) => "游戏模式",
            (Self::Game, true) => "HDR 游戏",
            (Self::Movie, false) => "电影模式",
            (Self::Movie, true) => "HDR 电影",
        }
    }
}

/// 判断 MTK 底层模式编号是否属于标准/显示器类模式（含专业色域子预设）
/// 来源：固件 `PictureSettingsManagerImpl.converSceneModeToXiaomi`
pub fn is_standard_picture_mode(mode: i32) -> bool {
    matches!(mode, 7 | 14 | 69..=73 | 15 | 18 | 30..=34)
}

/// 判断 MTK 底层模式编号是否属于电影模式（SDR 电影 9 / HDR 电影 17）
pub fn is_movie_picture_mode(mode: i32) -> bool {
    matches!(mode, 9 | 17)
}

/// 游戏模式枚举集合（MTK 底层 `g_video__picture_mode` ID）
/// - SDR 游戏：10 及子预设 64..=68（FPS/RPG/RTS/MOBA/SPT）
/// - HDR 游戏：16 及子预设 25..=29（FPS/RPG/RTS/MOBA/SPT）
/// - 杜比视界游戏：13
pub fn is_game_picture_mode(mode: i32) -> bool {
    matches!(mode, 10 | 64..=68 | 16 | 25..=29 | 13)
}

/// 将精密控光档位数值（0..=3）转换为中文名称（与显示器 OSD 及界面按钮一致）
pub fn local_dimming_level_name(level: i32) -> &'static str {
    match level {
        0 => "关",
        1 => "低",
        2 => "中",
        3 => "高",
        _ => "未知",
    }
}

/// 格式化精密控光记忆档位（例如 `关 (0)`、`高 (3)`；未记录时返回 `未记录`）
pub fn format_local_dimming_level(level: Option<i32>) -> String {
    match level {
        Some(v) if (0..=3).contains(&v) => format!("{} ({v})", local_dimming_level_name(v)),
        Some(v) => format!("未知 ({v})"),
        None => "未记录".to_string(),
    }
}

/// 判断 MTK 底层模式编号是否属于 HDR / Dolby Vision / HLG 画面模式
pub fn is_hdr_picture_mode(mode: i32) -> bool {
    matches!(
        mode,
        4 | 5 | 6 | 13 | 15..=19 | 25..=35 | 55 | 59 | 61 | 76
    )
}

/// HDR Tone Mapping 支持的 MTK 底层画面模式集合（所有 HDR / Dolby Vision / HLG 模式）
pub fn is_hdr_tone_mapping_picture_mode(mode: i32) -> bool {
    is_hdr_picture_mode(mode)
}

/// 将 MTK 底层 `g_video__picture_mode` / `g_video__preset_picture_mode` 编号转换为与显示器 OSD 一致的中文场景名
/// 来源：固件 `PictureSettingsManagerImpl.converSceneModeToXiaomi`、`converPresetModeToXiaomi` 及 `DisplayView`
pub fn get_picture_scene_name(mode: i32) -> &'static str {
    match mode {
        0 => "自定义",
        2 => "运动",
        3 => "艳丽",
        4 => "Dolby Vision Filmmaker",
        5 => "Dolby Vision IQ",
        6 => "Dolby Vision 柔和",
        7 => "标准",
        9 => "电影",
        10 => "游戏",
        13 => "Dolby Vision 游戏",
        14 => "标准", // 固件 SCENE_MODE_MONITOR，在显示器外接源 OSD 中映射为“标准模式”
        15 => "HDR 标准",
        16 => "HDR 游戏",
        17 => "HDR 电影",
        18 => "HDR 标准", // 固件 SCENE_MODE_HDR_MONITOR，在显示器外接源 OSD 中映射为“HDR标准”
        19 => "HDR 艳丽",
        22 => "IMAX",
        25 => "HDR 游戏 FPS",
        26 => "HDR 游戏 RPG",
        27 => "HDR 游戏 RTS",
        28 => "HDR 游戏 MOBA",
        29 => "HDR 游戏 SPT",
        30 => "HDR 专业 AdobeRGB",
        31 => "HDR 专业 DCI-P3",
        32 => "HDR 专业 CG设计",
        33 => "HDR 专业 暗室",
        34 => "HDR 专业 sRGB",
        35 => "HDR10+",
        55 => "HLG",
        59 => "Dolby Vision 明亮",
        61 => "Dolby Vision 自定义",
        64 => "SDR 游戏 FPS",
        65 => "SDR 游戏 RPG",
        66 => "SDR 游戏 RTS",
        67 => "SDR 游戏 MOBA",
        68 => "SDR 游戏 SPT",
        69 => "SDR 专业 AdobeRGB",
        70 => "SDR 专业 DCI-P3",
        71 => "SDR 专业 CG设计",
        72 => "SDR 专业 暗室",
        73 => "SDR 专业 sRGB",
        75 => "Filmmaker",
        76 => "HDR Filmmaker",
        _ => "未知场景",
    }
}

/// 综合三类来源解析当前是否处于 HDR 信号上下文（严格优先级：有效 JNI 硬件模式 > Windows DXGI > 有效 Settings 缓存）
pub fn resolve_hdr_active(
    jni_mode: Option<i32>,
    cached_mode: Option<i32>,
    dxgi_hdr: Option<bool>,
) -> Option<bool> {
    jni_mode
        .filter(|&m| m >= 0)
        .map(is_hdr_picture_mode)
        .or(dxgi_hdr)
        .or_else(|| cached_mode.filter(|&m| m >= 0).map(is_hdr_picture_mode))
}

/// 画面参数完整状态集合（全部以 Option 区分真实已读与未知值，杜绝伪造 50/0/14）
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PictureParametersState {
    pub mode: Option<i32>,
    /// 标记 `mode` 是否来自本次实时 MTK JNI 硬件寄存器（false 表示仅来自 Settings 缓存或未知）
    #[serde(default)]
    pub mode_from_jni: bool,
    /// 子预设场景编号（MTK `g_video__preset_picture_mode`）
    #[serde(default)]
    pub preset_scenario: Option<i32>,
    /// 当前是否处于 HDR 信号上下文（优先级：JNI 硬件模式 > Windows DXGI > Settings 缓存）
    /// 注意：MTK 的 `g_video__vid_hdr` / `picture_list_hdr` 是“HDR 功能总开关”而非当前输入信号标记，不能用于此字段。
    #[serde(default)]
    pub hdr_active: Option<bool>,
    /// 底层硬件游戏模式状态（优先取 MTK `g_video__vid_game_mode`）
    #[serde(default)]
    pub game_mode_active: Option<bool>,
    /// 本次读取是否成功同步到 MTK JNI 底层硬件寄存器（false 表示仅回退到系统 Settings 缓存）
    #[serde(default)]
    pub jni_synced: bool,
    pub backlight: Option<u32>,
    pub black_level: Option<u32>,
    pub contrast: Option<u32>,
    pub saturation: Option<u32>,
    pub hue: Option<u32>,
    pub sharpness: Option<u32>,
    pub color_temp: Option<i32>,
    pub red_gain: Option<u32>,
    pub green_gain: Option<u32>,
    pub blue_gain: Option<u32>,
    pub local_dimming: Option<u32>,
    pub color_space: Option<u32>,
    pub hdr_tone_mapping: Option<u32>,
    pub light_sensor: Option<bool>,
    pub dynamic_definition: Option<u32>,
    pub response_time: Option<u32>,
}

impl PictureParametersState {
    /// 判断当前是否处于 HDR 信号上下文：
    /// 1. 若 `mode` 来自本次实时 JNI 硬件寄存器，以 `is_hdr_picture_mode(mode)` 为唯一真源；
    /// 2. 否则优先采用 `hdr_active`（已在读取阶段按 DXGI > Settings 缓存完成解析）；
    /// 3. 最后兜底兼容仅填充 `mode` 的旧调用/测试构造。
    pub fn is_hdr_context(&self) -> bool {
        if self.mode_from_jni {
            if let Some(mode) = self.mode.filter(|&m| m >= 0) {
                return is_hdr_picture_mode(mode);
            }
        }
        if let Some(hdr) = self.hdr_active {
            return hdr;
        }
        self.mode
            .filter(|&m| m >= 0)
            .is_some_and(is_hdr_picture_mode)
    }

    /// 解析用于界面展示的最终有效场景编号：
    /// - 若 `mode` 仅来自 Settings 缓存且与更可靠的 `hdr_active`（如 DXGI 状态）冲突，返回 None 避免把过期缓存当真实现场展示；
    /// - 若子预设提供了更具体的专业/游戏子场景且与主模式同属 SDR/HDR，则优先展示子预设。
    pub fn effective_display_mode(&self) -> Option<i32> {
        let mode = self.mode.filter(|&m| m >= 0)?;
        if !self.mode_from_jni {
            if let Some(hdr) = self.hdr_active {
                if is_hdr_picture_mode(mode) != hdr {
                    return None;
                }
            }
        }
        match self.preset_scenario {
            Some(preset)
                if preset != mode
                    && matches!(preset, 25..=34 | 64..=73)
                    && is_hdr_picture_mode(mode) == is_hdr_picture_mode(preset)
                    && ((is_game_picture_mode(mode) && is_game_picture_mode(preset))
                        || (is_standard_picture_mode(mode) && is_standard_picture_mode(preset))) =>
            {
                Some(preset)
            }
            _ => Some(mode),
        }
    }
}

/// 画面连续拖拽滑块参数类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PictureSliderParam {
    Backlight,
    BlackLevel,
    Contrast,
    Saturation,
    Hue,
    Sharpness,
    RedGain,
    GreenGain,
    BlueGain,
    DynamicDefinition,
    ResponseTime,
}

/// 画面参数集合
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PictureParameters {
    pub mode: i32,
    pub backlight: u32,
    pub black_level: u32,
    pub contrast: u32,
    pub saturation: u32,
    pub hue: u32,
    pub sharpness: u32,
    pub color_temp: i32,
    pub red_gain: u32,
    pub green_gain: u32,
    pub blue_gain: u32,
    pub local_dimming: u32,
    pub color_space: u32,
    pub hdr_tone_mapping: u32,
    pub light_sensor: bool,
    pub dynamic_definition: u32,
    pub response_time: u32,
}

impl Default for PictureParameters {
    fn default() -> Self {
        Self {
            mode: 14,
            backlight: 50,
            black_level: 50,
            contrast: 50,
            saturation: 50,
            hue: 50,
            sharpness: 50,
            color_temp: 0,
            red_gain: 1024,
            green_gain: 1024,
            blue_gain: 1024,
            local_dimming: 3,
            color_space: 0,
            hdr_tone_mapping: 0,
            light_sensor: false,
            dynamic_definition: 0,
            response_time: 0,
        }
    }
}

/// 将基础画质 Android Global Setting 键名映射到对应的 MTK 底层硬件寄存器键名
fn plain_setting_to_jni_key(key: &str) -> Option<&'static str> {
    match key {
        "picture_brightness" => Some("g_video__brightness"),
        "picture_contrast" => Some("g_video__contrast"),
        "picture_saturation" => Some("g_video__vid_sat"),
        "picture_hue" => Some("g_video__vid_hue"),
        "picture_sharpness" => Some("g_video__vid_shp"),
        _ => None,
    }
}

/// 切换画面模式（对齐固件 `SystemControlManager.setSceneMode`：同步写 MTK 硬件寄存器与 Settings 并刷新 PQ）
pub fn set_picture_mode(adb: &AdbDevice, mode: i32) -> Result<(), AdbError> {
    ensure_jar_ready(adb)?;
    jni_set(adb, "g_video__picture_mode", mode, 3)?;
    adb.put_setting("picture_mode", &mode.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置背光 (1 - 100)
pub fn set_backlight(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    let clamped = val.clamp(1, 100);
    ensure_jar_ready(adb)?;
    jni_set(adb, "g_disp__disp_back_light", clamped as i32, 3)?;
    refresh_pq(adb)?;
    adb.put_setting("picture_backlight", &clamped.to_string())?;
    adb.put_setting("xiaomi_picture_backlight", &clamped.to_string())?;
    Ok(())
}

/// 读取当前背光值 (优先读取 JNI 底层硬件寄存器，若失败则回退至 Android Settings 读数)
pub fn get_backlight(adb: &AdbDevice) -> Result<u32, AdbError> {
    let _ = ensure_jar_ready(adb);
    if let Ok(b) = jni_get(adb, "g_disp__disp_back_light") {
        if b >= 0 {
            return Ok(b as u32);
        }
    }
    let s = adb.get_setting("picture_backlight")?;
    s.parse::<u32>()
        .map_err(|e| AdbError::CommandFailed(e.to_string()))
}

/// 设置常规画面参数 (0 - 100)，若存在对应 MTK 底层寄存器则双写 JNI + Settings 并触发 refresh_pq
pub fn set_plain_setting(adb: &AdbDevice, key: &str, val: u32) -> Result<(), AdbError> {
    let clamped = val.clamp(0, 100);
    if let Some(jni_key) = plain_setting_to_jni_key(key) {
        ensure_jar_ready(adb)?;
        jni_set(adb, jni_key, clamped as i32, 3)?;
        adb.put_setting(key, &clamped.to_string())?;
        refresh_pq(adb)?;
        Ok(())
    } else {
        adb.put_setting(key, &clamped.to_string())
    }
}

/// 设置黑色级别 (0 - 100)
pub fn set_black_level(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    set_plain_setting(adb, "picture_brightness", val)
}

/// 设置对比度 (0 - 100)
pub fn set_contrast(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    set_plain_setting(adb, "picture_contrast", val)
}

/// 设置饱和度 (0 - 100)
pub fn set_saturation(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    set_plain_setting(adb, "picture_saturation", val)
}

/// 设置色调 (0 - 100)
pub fn set_hue(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    set_plain_setting(adb, "picture_hue", val)
}

/// 设置锐度 (0 - 100)
pub fn set_sharpness(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    set_plain_setting(adb, "picture_sharpness", val)
}

/// 根据 PictureSliderParam 统一分发写入
pub fn set_picture_slider_param(
    adb: &AdbDevice,
    param: PictureSliderParam,
    val: u32,
) -> Result<(), AdbError> {
    match param {
        PictureSliderParam::Backlight => set_backlight(adb, val),
        PictureSliderParam::BlackLevel => set_black_level(adb, val),
        PictureSliderParam::Contrast => set_contrast(adb, val),
        PictureSliderParam::Saturation => set_saturation(adb, val),
        PictureSliderParam::Hue => set_hue(adb, val),
        PictureSliderParam::Sharpness => set_sharpness(adb, val),
        PictureSliderParam::RedGain
        | PictureSliderParam::GreenGain
        | PictureSliderParam::BlueGain => {
            // RGB 增益有效硬件范围为 524..=1524，必须通过 set_color_gains 成组提交 JNI 才能生效，
            // 严禁走 set_plain_setting 被错误钳制到 0..=100
            adb.transaction(|| {
                let jni_gains = crate::device::jni::jni_batch_get_or_single(
                    adb,
                    &[
                        "g_video__clr_gain_r",
                        "g_video__clr_gain_g",
                        "g_video__clr_gain_b",
                    ],
                )
                .unwrap_or_default();
                let read_gain = |jni_key: &str, setting_key: &str| -> u32 {
                    if let Some(&v) = jni_gains.get(jni_key) {
                        if (524..=1524).contains(&v) {
                            return v as u32;
                        }
                    }
                    adb.get_setting(setting_key)
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .filter(|&v| (524..=1524).contains(&v))
                        .unwrap_or(1024)
                };
                let mut r = read_gain("g_video__clr_gain_r", "picture_red_gain");
                let mut g = read_gain("g_video__clr_gain_g", "picture_green_gain");
                let mut b = read_gain("g_video__clr_gain_b", "picture_blue_gain");
                let clamped = val.clamp(524, 1524);
                match param {
                    PictureSliderParam::RedGain => r = clamped,
                    PictureSliderParam::GreenGain => g = clamped,
                    PictureSliderParam::BlueGain => b = clamped,
                    _ => {}
                }
                set_color_gains(adb, r, g, b)
            })
        }
        PictureSliderParam::DynamicDefinition => set_dynamic_definition(adb, val),
        PictureSliderParam::ResponseTime => set_response_time(adb, val),
    }
}

/// 设置色温（入参 `ui_val` 为小米 UI 枚举：0=冷, 1=标准, 2=暖, 3=自定义, 8=原色）
/// 对齐固件 `SystemControlManager.setColorTemp`：JNI 寄存器与 `picture_color_temperature` 均存 MTK 枚举值
pub fn set_color_temp(adb: &AdbDevice, ui_val: i32) -> Result<(), AdbError> {
    let mtk_val = xiaomi_to_mtk_color_temp(ui_val)
        .ok_or_else(|| AdbError::CommandFailed(format!("未知色温枚举: {}", ui_val)))?;
    ensure_jar_ready(adb)?;
    jni_set(adb, "g_video__clr_temp", mtk_val, 3)?;
    adb.put_setting("picture_color_temperature", &mtk_val.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置 RGB 增益 (524 - 1524，强制切换为自定义色温：小米 UI 3 / MTK 0)
pub fn set_color_gains(adb: &AdbDevice, r: u32, g: u32, b: u32) -> Result<(), AdbError> {
    let r_clamped = r.clamp(524, 1524);
    let g_clamped = g.clamp(524, 1524);
    let b_clamped = b.clamp(524, 1524);

    ensure_jar_ready(adb)?;
    let mtk_custom = xiaomi_to_mtk_color_temp(CUSTOM_COLOR_TEMP_VALUE).unwrap_or(0);
    jni_set(adb, "g_video__clr_temp", mtk_custom, 3)?;
    adb.put_setting("picture_color_temperature", &mtk_custom.to_string())?;

    jni_set_color_gains(adb, r_clamped, g_clamped, b_clamped)?;
    adb.put_setting("picture_red_gain", &r_clamped.to_string())?;
    adb.put_setting("picture_green_gain", &g_clamped.to_string())?;
    adb.put_setting("picture_blue_gain", &b_clamped.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置精密控光 (0: 关, 1: 低, 2: 中, 3: 高)
pub fn set_local_dimming(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    let clamped = val.clamp(0, 3);
    ensure_jar_ready(adb)?;
    jni_set(adb, "g_video__vid_local_dimming", clamped as i32, 3)?;
    adb.put_setting("picture_local_dimming", &clamped.to_string())?;
    adb.put_setting("tv_picture_video_local_dimming", &clamped.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置色域映射
pub fn set_color_space(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    ensure_jar_ready(adb)?;
    jni_set(adb, "g_video__vid_gamut_mapping_mode", val as i32, 3)?;
    adb.put_setting("tv_picture_advanced_video_color_space", &val.to_string())?;
    adb.put_setting("tv_picture_video_color_space", &val.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置 HDR Tone Mapping (UI 枚举 0 - 3)
pub fn set_hdr_tone_mapping(adb: &AdbDevice, ui_val: u32) -> Result<(), AdbError> {
    let mtk_val = hdr_tone_mapping_ui_to_mtk(ui_val).ok_or_else(|| {
        AdbError::CommandFailed(format!("未知 HDR Tone Mapping 枚举: {}", ui_val))
    })?;

    check_and_heal_jar(adb)?;
    jni_set_hdr_tone_mapping(adb, mtk_val, 3)?;
    adb.put_setting("picture_hdr_tone_mapping", &mtk_val.to_string())?;
    adb.put_setting("settings_display_hdr_color_tone", &ui_val.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置自动光感
pub fn set_light_sensor(adb: &AdbDevice, enabled: bool) -> Result<(), AdbError> {
    let val = if enabled { 1 } else { 0 };
    ensure_jar_ready(adb)?;
    // 光感 upd 为 1，不需要发 refresh_pq
    jni_set(adb, "g_video__light_sensor_switch", val, 1)?;
    adb.put_setting("tv_picture_light_sensor", &val.to_string())?;
    Ok(())
}

/// 设置动态清晰度 (0: 关, 1: 低, 2: 中, 3: 高)
pub fn set_dynamic_definition(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    let clamped = val.clamp(0, 3);
    ensure_jar_ready(adb)?;
    jni_set(adb, "g_video__vid_insert_black", clamped as i32, 3)?;
    adb.put_setting("picture_dynamic_definition", &clamped.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 设置灰阶响应时间 (1: 普通, 2: 快速, 3: 高速)
pub fn set_response_time(adb: &AdbDevice, val: u32) -> Result<(), AdbError> {
    let clamped = val.clamp(1, 3);
    ensure_jar_ready(adb)?;
    jni_set(adb, "g_video__vid_od_response_time", clamped as i32, 3)?;
    adb.put_setting("picture_response_time", &clamped.to_string())?;
    refresh_pq(adb)?;
    Ok(())
}

/// 恢复当前画面模式默认设置 (JNI g_fusion_picture__pic_reset_def_bypicmode 0)
pub fn reset_current_mode(adb: &AdbDevice) -> Result<(), AdbError> {
    ensure_jar_ready(adb)?;
    jni_set(adb, "g_fusion_picture__pic_reset_def_bypicmode", 0, 3)?;
    refresh_pq(adb)?;
    Ok(())
}

/// 画面参数批量 JNI 读取的底层硬件寄存器键列表（已在实机验证一次 batchGet 约 40~60ms）
/// 说明：刻意不读 `g_video__vid_hdr`，该键是固件 HDR 功能允许开关（常开为 1），并非当前输入信号状态。
pub const PICTURE_ALL_JNI_KEYS: &[&str] = &[
    "g_video__picture_mode",
    "g_video__preset_picture_mode",
    "g_video__vid_game_mode",
    "g_disp__disp_back_light",
    "g_video__brightness",
    "g_video__contrast",
    "g_video__vid_sat",
    "g_video__vid_hue",
    "g_video__vid_shp",
    "g_video__clr_temp",
    "g_video__clr_gain_r",
    "g_video__clr_gain_g",
    "g_video__clr_gain_b",
    "g_video__vid_local_dimming",
    "g_video__vid_gamut_mapping_mode",
    "g_video__vid_hdr_tone_mapping_mode",
    "g_video__light_sensor_switch",
    "g_video__vid_insert_black",
    "g_video__vid_od_response_time",
];

fn is_hard_adb_error(err: &AdbError) -> bool {
    matches!(
        err,
        AdbError::Cancelled
            | AdbError::DeviceOffline
            | AdbError::Unauthorized
            | AdbError::ServerNotReady(_)
    )
}

/// 批量获取画面页完整参数状态（在单一 ADB 事务内批量执行 Settings 读取和全量 MTK JNI 读取，再以 JNI 硬件真源覆盖 Settings）
pub fn fetch_picture_parameters(adb: &AdbDevice) -> Result<PictureParametersState, AdbError> {
    let mut state = PictureParametersState::default();
    let mut cached_mode: Option<i32> = None;
    let mut jni_mode: Option<i32> = None;

    adb.transaction(|| -> Result<(), AdbError> {
        // 1. 批量读取 global settings 作为兜底基线
        let settings_keys = [
            "picture_mode",
            "picture_preset_scenario",
            "tv_picture_video_game_mode",
            "picture_backlight",
            "xiaomi_picture_backlight",
            "picture_brightness",
            "picture_contrast",
            "picture_saturation",
            "picture_hue",
            "picture_sharpness",
            "picture_color_temperature",
            "picture_red_gain",
            "picture_green_gain",
            "picture_blue_gain",
            "picture_local_dimming",
            "tv_picture_video_local_dimming",
            "picture_hdr_tone_mapping",
            "settings_display_hdr_color_tone",
            "picture_dynamic_definition",
            "picture_response_time",
            "tv_picture_advanced_video_color_space",
            "tv_picture_video_color_space",
            "tv_picture_light_sensor",
        ];

        let keys_str = settings_keys.join(" ");
        let shell_cmd = format!(
            "for k in {}; do echo $k=$(settings get global $k); done",
            keys_str
        );
        match adb.shell(&shell_cmd) {
            Ok(out) => {
                for line in out.lines() {
                    let trimmed = line.trim();
                    if let Some((k, v)) = trimmed.split_once('=') {
                        let k = k.trim();
                        let v = v.trim();
                        if v.is_empty() || v == "null" || v == "N/A" {
                            continue;
                        }
                        match k {
                            "picture_mode" => {
                                if let Some(parsed) = v.parse::<i32>().ok().filter(|&m| m >= 0) {
                                    cached_mode = Some(parsed);
                                    state.mode = Some(parsed);
                                }
                            }
                            "picture_preset_scenario" => {
                                state.preset_scenario = v.parse::<i32>().ok().filter(|&m| m >= 0);
                            }
                            "tv_picture_video_game_mode" => {
                                if let Ok(num) = v.parse::<i32>() {
                                    state.game_mode_active = Some(num == 1);
                                }
                            }
                            "picture_backlight" | "xiaomi_picture_backlight" => {
                                if state.backlight.is_none() {
                                    state.backlight = v.parse::<u32>().ok();
                                }
                            }
                            "picture_brightness" => state.black_level = v.parse::<u32>().ok(),
                            "picture_contrast" => state.contrast = v.parse::<u32>().ok(),
                            "picture_saturation" => state.saturation = v.parse::<u32>().ok(),
                            "picture_hue" => state.hue = v.parse::<u32>().ok(),
                            "picture_sharpness" => state.sharpness = v.parse::<u32>().ok(),
                            // 固件 SystemControlManager.setColorTemp 写入 Settings 的也是 MTK 枚举值，需反转为小米 UI 枚举
                            "picture_color_temperature" => {
                                state.color_temp = v
                                    .parse::<i32>()
                                    .ok()
                                    .and_then(mtk_to_xiaomi_color_temp);
                            }
                            "picture_red_gain" => state.red_gain = v.parse::<u32>().ok(),
                            "picture_green_gain" => state.green_gain = v.parse::<u32>().ok(),
                            "picture_blue_gain" => state.blue_gain = v.parse::<u32>().ok(),
                            "picture_local_dimming" | "tv_picture_video_local_dimming" => {
                                if state.local_dimming.is_none() {
                                    state.local_dimming = v.parse::<u32>().ok();
                                }
                            }
                            "settings_display_hdr_color_tone" => {
                                if let Ok(parsed) = v.parse::<u32>() {
                                    if parsed <= 3 {
                                        state.hdr_tone_mapping = Some(parsed);
                                    }
                                }
                            }
                            "picture_hdr_tone_mapping" => {
                                if state.hdr_tone_mapping.is_none() {
                                    if let Ok(mtk_val) = v.parse::<i32>() {
                                        state.hdr_tone_mapping =
                                            hdr_tone_mapping_mtk_to_ui(mtk_val);
                                    }
                                }
                            }
                            "picture_dynamic_definition" => {
                                state.dynamic_definition = v.parse::<u32>().ok()
                            }
                            "picture_response_time" => state.response_time = v.parse::<u32>().ok(),
                            "tv_picture_advanced_video_color_space"
                            | "tv_picture_video_color_space" => {
                                if state.color_space.is_none() {
                                    state.color_space = v.parse::<u32>().ok();
                                }
                            }
                            "tv_picture_light_sensor" => {
                                if let Ok(num) = v.parse::<i32>() {
                                    state.light_sensor = Some(num == 1);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Err(err) if is_hard_adb_error(&err) => return Err(err),
            Err(err) => {
                crate::logger::log_adb(&format!("批量读取画面 Settings 失败，继续尝试 JNI：{err}"));
            }
        }

        // 2. 批量读取全量 MTK JNI 底层真实硬件寄存器（JNI 才是硬件真实状态，覆盖 settings 读数）
        match crate::device::jni::jni_batch_get_or_single(adb, PICTURE_ALL_JNI_KEYS) {
            Ok(jni_vals) => {
                // 画面模式与子预设
                if let Some(&mode) = jni_vals.get("g_video__picture_mode") {
                    if mode >= 0 {
                        jni_mode = Some(mode);
                        state.mode = Some(mode);
                        state.mode_from_jni = true;
                    }
                }
                if let Some(&preset) = jni_vals.get("g_video__preset_picture_mode") {
                    if preset >= 0 {
                        state.preset_scenario = Some(preset);
                    }
                }
                // 硬件游戏模式标记
                if let Some(&gm) = jni_vals.get("g_video__vid_game_mode") {
                    if gm == 0 || gm == 1 {
                        state.game_mode_active = Some(gm == 1);
                    }
                }
                // 背光
                if let Some(&bk) = jni_vals.get("g_disp__disp_back_light") {
                    if bk >= 0 {
                        state.backlight = Some(bk as u32);
                    }
                }
                // 基础画面参数（黑位/对比度/饱和度/色调/锐度）
                if let Some(&v) = jni_vals.get("g_video__brightness") {
                    if (0..=100).contains(&v) {
                        state.black_level = Some(v as u32);
                    }
                }
                if let Some(&v) = jni_vals.get("g_video__contrast") {
                    if (0..=100).contains(&v) {
                        state.contrast = Some(v as u32);
                    }
                }
                if let Some(&v) = jni_vals.get("g_video__vid_sat") {
                    if (0..=100).contains(&v) {
                        state.saturation = Some(v as u32);
                    }
                }
                if let Some(&v) = jni_vals.get("g_video__vid_hue") {
                    if (0..=100).contains(&v) {
                        state.hue = Some(v as u32);
                    }
                }
                if let Some(&v) = jni_vals.get("g_video__vid_shp") {
                    if (0..=100).contains(&v) {
                        state.sharpness = Some(v as u32);
                    }
                }
                // 色域
                if let Some(&gamut) = jni_vals.get("g_video__vid_gamut_mapping_mode") {
                    if gamut >= 0 {
                        state.color_space = Some(gamut as u32);
                    }
                }
                // 色温：MTK -> Xiaomi
                if let Some(&mtk_clr) = jni_vals.get("g_video__clr_temp") {
                    if let Some(xi_clr) = mtk_to_xiaomi_color_temp(mtk_clr) {
                        state.color_temp = Some(xi_clr);
                    }
                }
                // RGB 三色增益 (524..=1524)
                if let Some(&v) = jni_vals.get("g_video__clr_gain_r") {
                    if (524..=1524).contains(&v) {
                        state.red_gain = Some(v as u32);
                    }
                }
                if let Some(&v) = jni_vals.get("g_video__clr_gain_g") {
                    if (524..=1524).contains(&v) {
                        state.green_gain = Some(v as u32);
                    }
                }
                if let Some(&v) = jni_vals.get("g_video__clr_gain_b") {
                    if (524..=1524).contains(&v) {
                        state.blue_gain = Some(v as u32);
                    }
                }
                // 精密控光
                if let Some(&dim) = jni_vals.get("g_video__vid_local_dimming") {
                    if (0..=3).contains(&dim) {
                        state.local_dimming = Some(dim as u32);
                    }
                }
                // HDR Tone Mapping: MTK -> UI
                if let Some(&hdr_mode) = jni_vals.get("g_video__vid_hdr_tone_mapping_mode") {
                    if let Some(ui_tone) = hdr_tone_mapping_mtk_to_ui(hdr_mode) {
                        state.hdr_tone_mapping = Some(ui_tone);
                    }
                }
                // 自动光感
                if let Some(&sensor) = jni_vals.get("g_video__light_sensor_switch") {
                    if sensor == 0 || sensor == 1 {
                        state.light_sensor = Some(sensor == 1);
                    }
                }
                // 动态清晰度 (0..=3)
                if let Some(&dd) = jni_vals.get("g_video__vid_insert_black") {
                    if (0..=3).contains(&dd) {
                        state.dynamic_definition = Some(dd as u32);
                    }
                }
                // 灰阶响应时间 (1..=3)
                if let Some(&rt) = jni_vals.get("g_video__vid_od_response_time") {
                    if (1..=3).contains(&rt) {
                        state.response_time = Some(rt as u32);
                    }
                }

                // 只有至少读出核心硬件键（模式或背光）时，才认定本次已从硬件寄存器真源同步
                state.jni_synced = jni_vals
                    .get("g_video__picture_mode")
                    .is_some_and(|&v| v >= 0)
                    || jni_vals
                        .get("g_disp__disp_back_light")
                        .is_some_and(|&v| v >= 0);
            }
            Err(err) if is_hard_adb_error(&err) => return Err(err),
            Err(err) => {
                state.jni_synced = false;
                crate::logger::log_adb(&format!(
                    "批量读取画面 JNI 寄存器失败，已回退至系统 Settings 缓存：{err}"
                ));
            }
        }

        Ok(())
    })?;

    // 按“JNI 硬件模式 > Windows DXGI 目标屏状态 > Settings 缓存”严格推导 HDR 上下文，
    // 避免 Settings 旧缓存（如残留 16 或 -1）在 JNI 模式读取失败时阻断 DXGI 回退。
    let dxgi_hdr = if jni_mode.is_none() {
        crate::device::hdr::query_configured_hdr()
    } else {
        None
    };
    state.hdr_active = resolve_hdr_active(jni_mode, cached_mode, dxgi_hdr);

    Ok(state)
}

/// 查询画面参数（别名与 fetch_picture_parameters 行为完全一致）
pub fn query_picture_parameters(adb: &AdbDevice) -> Result<PictureParametersState, AdbError> {
    fetch_picture_parameters(adb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_picture_parameters_state_initial_unknown() {
        let state = PictureParametersState::default();
        // 初始读数全部为 None，严禁伪造 50、14 等假数据
        assert_eq!(state.mode, None);
        assert_eq!(state.preset_scenario, None);
        assert_eq!(state.hdr_active, None);
        assert_eq!(state.game_mode_active, None);
        assert!(!state.jni_synced);
        assert_eq!(state.backlight, None);
        assert_eq!(state.black_level, None);
        assert_eq!(state.contrast, None);
        assert_eq!(state.saturation, None);
        assert_eq!(state.hue, None);
        assert_eq!(state.sharpness, None);
        assert_eq!(state.light_sensor, None);
        assert_eq!(state.local_dimming, None);
    }

    #[test]
    fn test_picture_scene_names_aligned_with_mtk_firmware() {
        // 标准 / 游戏 / 电影 SDR（MTK 底层 ID）
        assert_eq!(get_picture_scene_name(14), "标准");
        assert_eq!(get_picture_scene_name(7), "标准");
        assert_eq!(get_picture_scene_name(10), "游戏");
        assert_eq!(get_picture_scene_name(9), "电影");

        // HDR 场景（严格按固件 PictureSettingsManagerImpl.converSceneModeToXiaomi 对齐）
        assert_eq!(get_picture_scene_name(15), "HDR 标准");
        assert_eq!(get_picture_scene_name(16), "HDR 游戏");
        assert_eq!(get_picture_scene_name(17), "HDR 电影");
        assert_eq!(get_picture_scene_name(18), "HDR 标准");
        assert_eq!(get_picture_scene_name(19), "HDR 艳丽");

        // Dolby Vision 与扩展场景
        assert_eq!(get_picture_scene_name(59), "Dolby Vision 明亮");
        assert_eq!(get_picture_scene_name(6), "Dolby Vision 柔和");
        assert_eq!(get_picture_scene_name(13), "Dolby Vision 游戏");
        assert_eq!(get_picture_scene_name(5), "Dolby Vision IQ");

        // 游戏与专业子预设（SDR 64..=73，HDR 25..=34）
        assert_eq!(get_picture_scene_name(64), "SDR 游戏 FPS");
        assert_eq!(get_picture_scene_name(25), "HDR 游戏 FPS");
        assert_eq!(get_picture_scene_name(73), "SDR 专业 sRGB");
        assert_eq!(get_picture_scene_name(34), "HDR 专业 sRGB");
        assert_eq!(get_picture_scene_name(999), "未知场景");
    }

    #[test]
    fn test_game_and_hdr_mode_classification() {
        // 游戏模式：SDR 10/64..=68，HDR 16/25..=29，杜比游戏 13
        assert!(is_game_picture_mode(10));
        assert!(is_game_picture_mode(64));
        assert!(is_game_picture_mode(16));
        assert!(is_game_picture_mode(25));
        assert!(is_game_picture_mode(13));
        // HDR 标准(15/18)与 SDR 标准(14)不是游戏模式
        assert!(!is_game_picture_mode(15));
        assert!(!is_game_picture_mode(18));
        assert!(!is_game_picture_mode(14));

        // 预设按钮在 SDR 与 HDR 上下文的目标 MTK 编号
        assert_eq!(PictureModePreset::Standard.target_mtk_mode(false), 14);
        assert_eq!(PictureModePreset::Standard.target_mtk_mode(true), 18);
        assert_eq!(PictureModePreset::Game.target_mtk_mode(false), 10);
        assert_eq!(PictureModePreset::Game.target_mtk_mode(true), 16);
        assert_eq!(PictureModePreset::Movie.target_mtk_mode(false), 9);
        assert_eq!(PictureModePreset::Movie.target_mtk_mode(true), 17);
        assert!(PictureModePreset::Game.matches_mtk_mode(16));
        assert!(PictureModePreset::Standard.matches_mtk_mode(18));
    }

    #[test]
    fn test_color_temp_table_bidirectional_mapping() {
        // 冷0 -> MTK 1
        assert_eq!(xiaomi_to_mtk_color_temp(0), Some(1));
        assert_eq!(mtk_to_xiaomi_color_temp(1), Some(0));

        // 标准1 -> MTK 2
        assert_eq!(xiaomi_to_mtk_color_temp(1), Some(2));
        assert_eq!(mtk_to_xiaomi_color_temp(2), Some(1));

        // 暖色2 -> MTK 3
        assert_eq!(xiaomi_to_mtk_color_temp(2), Some(3));
        assert_eq!(mtk_to_xiaomi_color_temp(3), Some(2));

        // 原色8 -> MTK 6
        assert_eq!(xiaomi_to_mtk_color_temp(8), Some(6));
        assert_eq!(mtk_to_xiaomi_color_temp(6), Some(8));

        // 自定义3 -> MTK 0
        assert_eq!(xiaomi_to_mtk_color_temp(3), Some(0));
        assert_eq!(mtk_to_xiaomi_color_temp(0), Some(3));
    }

    #[test]
    fn test_hdr_tone_mapping_ui_to_mtk() {
        // UI 0 (HGiG) -> MTK 5
        assert_eq!(hdr_tone_mapping_ui_to_mtk(0), Some(5));
        assert_eq!(hdr_tone_mapping_mtk_to_ui(5), Some(0));

        // UI 1 (层次) -> MTK 0
        assert_eq!(hdr_tone_mapping_ui_to_mtk(1), Some(0));
        assert_eq!(hdr_tone_mapping_mtk_to_ui(0), Some(1));

        // UI 2 (动态) -> MTK 2
        assert_eq!(hdr_tone_mapping_ui_to_mtk(2), Some(2));
        assert_eq!(hdr_tone_mapping_mtk_to_ui(2), Some(2));

        // UI 3 (明亮) -> MTK 1
        assert_eq!(hdr_tone_mapping_ui_to_mtk(3), Some(1));
        assert_eq!(hdr_tone_mapping_mtk_to_ui(1), Some(3));
    }

    #[test]
    fn test_is_hdr_tone_mapping_picture_mode() {
        assert!(is_hdr_tone_mapping_picture_mode(16)); // HDR 游戏
        assert!(is_hdr_tone_mapping_picture_mode(15)); // HDR 标准
        assert!(is_hdr_tone_mapping_picture_mode(18)); // HDR 显示器/标准
        assert!(is_hdr_tone_mapping_picture_mode(59)); // Dolby Vision 明亮
        assert!(is_hdr_tone_mapping_picture_mode(25)); // HDR 游戏 FPS
        assert!(!is_hdr_tone_mapping_picture_mode(14)); // 标准 SDR
        assert!(!is_hdr_tone_mapping_picture_mode(10)); // 游戏 SDR
        assert!(!is_hdr_tone_mapping_picture_mode(9)); // 电影 SDR
        assert!(!is_hdr_tone_mapping_picture_mode(64)); // SDR 游戏 FPS
    }

    #[test]
    fn test_is_hdr_context_prefers_real_picture_mode_over_stale_flag() {
        // 1. 实机 JNI 模式 10（SDR 游戏）下即使存在旧标志 hdr_active=Some(true)，也必须判定为 SDR
        let sdr_game = PictureParametersState {
            mode: Some(10),
            mode_from_jni: true,
            hdr_active: Some(true),
            ..Default::default()
        };
        assert!(!sdr_game.is_hdr_context());

        // 2. 实机 JNI 模式 16（HDR 游戏）判定为 HDR
        let hdr_game = PictureParametersState {
            mode: Some(16),
            mode_from_jni: true,
            hdr_active: Some(false),
            ..Default::default()
        };
        assert!(hdr_game.is_hdr_context());

        // 3. Settings 残留 16、JNI 模式缺失但 Windows DXGI 明确为 SDR 时，不得误判为 HDR，也不得把 16 展示为当前真实场景
        let stale_cache_with_dxgi_sdr = PictureParametersState {
            mode: Some(16),
            mode_from_jni: false,
            hdr_active: resolve_hdr_active(None, Some(16), Some(false)),
            ..Default::default()
        };
        assert_eq!(stale_cache_with_dxgi_sdr.hdr_active, Some(false));
        assert!(!stale_cache_with_dxgi_sdr.is_hdr_context());
        assert_eq!(stale_cache_with_dxgi_sdr.effective_display_mode(), None);

        // 4. Settings 为无效值 -1、DXGI 为 HDR 时，正确回退为 HDR
        assert_eq!(resolve_hdr_active(None, Some(-1), Some(true)), Some(true));
        // 5. JNI 模式有效时优先于 DXGI 与缓存
        assert_eq!(resolve_hdr_active(Some(10), Some(16), Some(true)), Some(false));
        assert_eq!(resolve_hdr_active(Some(16), Some(10), Some(false)), Some(true));
        // 6. 均未知时返回 None / false
        assert_eq!(resolve_hdr_active(None, None, None), None);
        assert!(!PictureParametersState::default().is_hdr_context());
    }

    #[test]
    fn test_effective_display_mode_rejects_cross_hdr_sdr_preset_mismatch() {
        // SDR 游戏 10 下残留 HDR 游戏 FPS 子预设 25，不得跨 SDR/HDR 覆盖展示名
        let mismatched = PictureParametersState {
            mode: Some(10),
            mode_from_jni: true,
            preset_scenario: Some(25),
            ..Default::default()
        };
        assert_eq!(mismatched.effective_display_mode(), Some(10));

        // 同属 SDR 的子预设 64（SDR 游戏 FPS）可正常展示
        let sdr_sub = PictureParametersState {
            mode: Some(10),
            mode_from_jni: true,
            preset_scenario: Some(64),
            ..Default::default()
        };
        assert_eq!(sdr_sub.effective_display_mode(), Some(64));

        // 同属 HDR 的子预设 25（HDR 游戏 FPS）可正常展示
        let hdr_sub = PictureParametersState {
            mode: Some(16),
            mode_from_jni: true,
            preset_scenario: Some(25),
            ..Default::default()
        };
        assert_eq!(hdr_sub.effective_display_mode(), Some(25));
    }

    #[test]
    fn test_format_local_dimming_level() {
        assert_eq!(format_local_dimming_level(Some(0)), "关 (0)");
        assert_eq!(format_local_dimming_level(Some(1)), "低 (1)");
        assert_eq!(format_local_dimming_level(Some(2)), "中 (2)");
        assert_eq!(format_local_dimming_level(Some(3)), "高 (3)");
        assert_eq!(format_local_dimming_level(None), "未记录");
    }
}
