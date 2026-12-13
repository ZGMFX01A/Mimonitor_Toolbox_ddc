use gpui::prelude::*;
use gpui::{div, rgb, Context, Div, Entity, IntoElement, Render, WeakEntity, Window};
use std::sync::Arc;

use crate::adb::AdbDeviceState;
use crate::device::picture::{
    get_picture_scene_name, PictureModePreset, PictureParametersState, PictureSliderParam,
};
use crate::message::{AppCommand, MessageBus};
use crate::ui::components::{
    action_button, badge, card_container, option_button, ContinuousSlider,
};
use crate::ui::theme::ThemeColors;

/// 单个画质连续滑块状态封装
pub struct SliderParamState {
    pub param: PictureSliderParam,
    pub label: &'static str,
    pub confirmed: Option<u32>,
    pub pending: Option<u32>,
    pub revision: u64,
    pub awaiting_confirm: bool,
    pub entity: Entity<ContinuousSlider>,
}

/// 画面设置页面持久实体
pub struct PicturePage {
    pub advanced: Entity<super::advanced_picture::AdvancedPicture>,
    pub bus: Arc<MessageBus>,
    pub generation: u64,
    pub is_connected: bool,
    pub is_fetching: bool,
    pub status_message: Option<String>,
    pub is_error: bool,

    // 画面模式预设与 HDR/JNI 同步元数据
    pub confirmed_mode: Option<i32>,
    /// 最新一次后台回读的真实画面模式（不受 pending_mode 遮蔽，确保与高级画面页的 HDR 上下文严格一致）
    pub observed_mode: Option<i32>,
    pub observed_mode_from_jni: bool,
    pub confirmed_preset_scenario: Option<i32>,
    pub confirmed_hdr_active: Option<bool>,
    pub last_jni_synced: bool,
    pub pending_mode: Option<i32>,
    pub mode_revision: u64,
    pub mode_awaiting_confirm: bool,

    // 自动光感开关
    pub confirmed_light_sensor: Option<bool>,
    pub pending_light_sensor: Option<bool>,
    pub light_sensor_revision: u64,
    pub light_sensor_awaiting_confirm: bool,

    // 精密控光 (0/1/2/3)
    pub confirmed_local_dimming: Option<u32>,
    pub pending_local_dimming: Option<u32>,
    pub local_dimming_revision: u64,
    pub local_dimming_awaiting_confirm: bool,

    // 6 个核心画质滑块（持久持有实体，杜绝每次 render 重建）
    pub backlight: SliderParamState,
    pub black_level: SliderParamState,
    pub contrast: SliderParamState,
    pub saturation: SliderParamState,
    pub hue: SliderParamState,
    pub sharpness: SliderParamState,
}

impl PicturePage {
    pub fn new(bus: Arc<MessageBus>, cx: &mut Context<Self>) -> Self {
        let advanced = cx.new(|cx| super::advanced_picture::AdvancedPicture::new(bus.clone(), cx));
        let page_weak = cx.entity().downgrade();

        let make_slider = |param: PictureSliderParam,
                           label: &'static str,
                           min: u32,
                           max: u32,
                           step: u32,
                           unit: &'static str,
                           page_weak: WeakEntity<Self>,
                           cx: &mut Context<Self>|
         -> SliderParamState {
            let entity = cx.new(|_| {
                ContinuousSlider::new_param(
                    label,
                    None,
                    min,
                    max,
                    step,
                    unit,
                    true,
                    Some("ADB 离线 / 未连接".to_string()),
                    move |val, _window, cx| {
                        if let Some(page_h) = page_weak.upgrade() {
                            page_h.update(cx, |this, cx| {
                                this.on_slider_user_change(param, val, cx);
                            });
                        }
                    },
                )
            });

            SliderParamState {
                param,
                label,
                confirmed: None,
                pending: None,
                revision: 0,
                awaiting_confirm: false,
                entity,
            }
        };

        let backlight = make_slider(
            PictureSliderParam::Backlight,
            "背光",
            1,
            100,
            1,
            "%",
            page_weak.clone(),
            cx,
        );
        let black_level = make_slider(
            PictureSliderParam::BlackLevel,
            "黑色级别",
            0,
            100,
            1,
            "",
            page_weak.clone(),
            cx,
        );
        let contrast = make_slider(
            PictureSliderParam::Contrast,
            "对比度",
            0,
            100,
            1,
            "",
            page_weak.clone(),
            cx,
        );
        let saturation = make_slider(
            PictureSliderParam::Saturation,
            "饱和度",
            0,
            100,
            1,
            "",
            page_weak.clone(),
            cx,
        );
        let hue = make_slider(
            PictureSliderParam::Hue,
            "色调",
            0,
            100,
            1,
            "",
            page_weak.clone(),
            cx,
        );
        let sharpness = make_slider(
            PictureSliderParam::Sharpness,
            "锐度",
            0,
            100,
            1,
            "",
            page_weak,
            cx,
        );

        Self {
            advanced,
            bus,
            generation: 0,
            is_connected: false,
            is_fetching: false,
            status_message: None,
            is_error: false,

            confirmed_mode: None,
            observed_mode: None,
            observed_mode_from_jni: false,
            confirmed_preset_scenario: None,
            confirmed_hdr_active: None,
            last_jni_synced: false,
            pending_mode: None,
            mode_revision: 0,
            mode_awaiting_confirm: false,

            confirmed_light_sensor: None,
            pending_light_sensor: None,
            light_sensor_revision: 0,
            light_sensor_awaiting_confirm: false,

            confirmed_local_dimming: None,
            pending_local_dimming: None,
            local_dimming_revision: 0,
            local_dimming_awaiting_confirm: false,

            backlight,
            black_level,
            contrast,
            saturation,
            hue,
            sharpness,
        }
    }

    /// 主动触发后台异步读取硬件画面参数
    pub fn fetch_parameters(&mut self, cx: &mut Context<Self>) {
        if !self.is_connected || self.is_fetching {
            return;
        }
        self.is_fetching = true;
        self.status_message = Some("正在读取硬件画面参数...".to_string());
        self.is_error = false;

        if self
            .bus
            .cmd_sender
            .send(AppCommand::FetchPictureParameters {
                generation: self.generation,
            })
            .is_err()
        {
            self.is_fetching = false;
            self.status_message = Some("后台队列繁忙，请稍后重试".to_string());
            self.is_error = true;
        }
        cx.notify();
    }

    /// 用户触发画面模式切换
    pub fn set_mode(&mut self, mode: i32, cx: &mut Context<Self>) {
        if !self.is_connected {
            return;
        }
        self.mode_revision += 1;
        let rev = self.mode_revision;
        self.pending_mode = Some(mode);
        self.mode_awaiting_confirm = false;
        self.status_message = None;
        self.is_error = false;

        let _ = self.bus.cmd_sender.send(AppCommand::SetPictureMode {
            mode,
            generation: self.generation,
            revision: rev,
        });
        cx.notify();
    }

    /// 用户触发自动光感切换
    pub fn set_light_sensor(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if !self.is_connected {
            return;
        }
        self.light_sensor_revision += 1;
        let rev = self.light_sensor_revision;
        self.pending_light_sensor = Some(enabled);
        self.light_sensor_awaiting_confirm = false;
        self.status_message = None;
        self.is_error = false;

        let _ = self.bus.cmd_sender.send(AppCommand::SetLightSensor {
            enabled,
            generation: self.generation,
            revision: rev,
        });
        cx.notify();
    }

    /// 用户触发精密控光档位切换
    pub fn set_local_dimming(&mut self, value: u32, cx: &mut Context<Self>) {
        if !self.is_connected {
            return;
        }
        self.local_dimming_revision += 1;
        let rev = self.local_dimming_revision;
        self.pending_local_dimming = Some(value);
        self.local_dimming_awaiting_confirm = false;
        self.status_message = None;
        self.is_error = false;

        let _ = self.bus.cmd_sender.send(AppCommand::SetLocalDimming {
            value,
            generation: self.generation,
            revision: rev,
        });
        cx.notify();
    }

    /// 用户拖拽或点击滑块事件
    pub fn on_slider_user_change(
        &mut self,
        param: PictureSliderParam,
        val: u32,
        cx: &mut Context<Self>,
    ) {
        if !self.is_connected {
            return;
        }
        let slider = self.get_slider_mut(param);
        slider.revision += 1;
        let rev = slider.revision;
        slider.pending = Some(val);
        slider.awaiting_confirm = false;

        self.status_message = None;
        self.is_error = false;

        let _ = self.bus.cmd_sender.send(AppCommand::SetPictureSlider {
            param,
            value: val,
            generation: self.generation,
            revision: rev,
        });
        cx.notify();
    }

    /// ADB 状态同步事件
    pub fn on_adb_state_changed(
        &mut self,
        state: &AdbDeviceState,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let was_connected = self.is_connected;
        let gen_changed = self.generation != generation;
        self.is_connected = state.is_connected();
        self.generation = generation;

        let (disabled, reason) = if !self.is_connected {
            (true, Some("ADB 离线 / 未连接".to_string()))
        } else {
            (false, None)
        };

        self.backlight
            .entity
            .update(cx, |s, cx| s.set_disabled(disabled, reason.clone(), cx));
        self.black_level
            .entity
            .update(cx, |s, cx| s.set_disabled(disabled, reason.clone(), cx));
        self.contrast
            .entity
            .update(cx, |s, cx| s.set_disabled(disabled, reason.clone(), cx));
        self.saturation
            .entity
            .update(cx, |s, cx| s.set_disabled(disabled, reason.clone(), cx));
        self.hue
            .entity
            .update(cx, |s, cx| s.set_disabled(disabled, reason.clone(), cx));
        self.sharpness
            .entity
            .update(cx, |s, cx| s.set_disabled(disabled, reason, cx));

        if !self.is_connected {
            self.clear_all_pending(cx);
            self.confirmed_mode = None;
            self.observed_mode = None;
            self.observed_mode_from_jni = false;
            self.confirmed_preset_scenario = None;
            self.confirmed_hdr_active = None;
            self.last_jni_synced = false;
            self.confirmed_light_sensor = None;
            self.confirmed_local_dimming = None;

            self.backlight.confirmed = None;
            self.backlight
                .entity
                .update(cx, |s, cx| s.set_value_opt(None, cx));
            self.black_level.confirmed = None;
            self.black_level
                .entity
                .update(cx, |s, cx| s.set_value_opt(None, cx));
            self.contrast.confirmed = None;
            self.contrast
                .entity
                .update(cx, |s, cx| s.set_value_opt(None, cx));
            self.saturation.confirmed = None;
            self.saturation
                .entity
                .update(cx, |s, cx| s.set_value_opt(None, cx));
            self.hue.confirmed = None;
            self.hue
                .entity
                .update(cx, |s, cx| s.set_value_opt(None, cx));
            self.sharpness.confirmed = None;
            self.sharpness
                .entity
                .update(cx, |s, cx| s.set_value_opt(None, cx));

            self.is_fetching = false;
            self.status_message = None;
            self.is_error = false;
        } else if !was_connected || gen_changed {
            // 连接建立后主动读取硬件参数
            self.fetch_parameters(cx);
        }
        cx.notify();
    }

    /// 后台整页读取成功事件 (严格遵循：旧整页读取绝不覆盖用户 pending 字段；匹配实际值才确认)
    pub fn on_parameters_fetched(
        &mut self,
        state: PictureParametersState,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        self.advanced
            .update(cx, |view, cx| view.update_state(state.clone(), cx));
        self.is_fetching = false;

        // 1. 画面模式确认逻辑（允许同一预设大类的硬件实际模式确认，避免 HDR/子预设下卡死在待确认）
        // 同步更新最新观测状态（与高级画面页严格一致），避免 pending_mode 遮蔽最新 SDR/HDR 上下文
        self.observed_mode = state.mode;
        self.observed_mode_from_jni = state.mode_from_jni;
        self.confirmed_preset_scenario = state.preset_scenario;
        self.confirmed_hdr_active = state.hdr_active;
        self.last_jni_synced = state.jni_synced;
        if let Some(target) = self.pending_mode {
            let matched = state.mode.is_some_and(|actual| {
                actual == target
                    || [
                        PictureModePreset::Standard,
                        PictureModePreset::Game,
                        PictureModePreset::Movie,
                    ]
                    .into_iter()
                    .any(|p| p.matches_mtk_mode(target) && p.matches_mtk_mode(actual))
            });
            if matched {
                self.confirmed_mode = state.mode;
                self.pending_mode = None;
                self.mode_awaiting_confirm = false;
            }
        } else {
            self.confirmed_mode = state.mode;
        }

        // 2. 自动光感确认逻辑
        if let Some(target) = self.pending_light_sensor {
            if state.light_sensor == Some(target) {
                self.confirmed_light_sensor = state.light_sensor;
                self.pending_light_sensor = None;
                self.light_sensor_awaiting_confirm = false;
            }
        } else {
            self.confirmed_light_sensor = state.light_sensor;
        }

        // 3. 精密控光确认逻辑
        if let Some(target) = self.pending_local_dimming {
            if state.local_dimming == Some(target) {
                self.confirmed_local_dimming = state.local_dimming;
                self.pending_local_dimming = None;
                self.local_dimming_awaiting_confirm = false;
            }
        } else {
            self.confirmed_local_dimming = state.local_dimming;
        }

        // 4. 6 个滑块确认逻辑
        Self::sync_slider_param(&mut self.backlight, state.backlight, cx);
        Self::sync_slider_param(&mut self.black_level, state.black_level, cx);
        Self::sync_slider_param(&mut self.contrast, state.contrast, cx);
        Self::sync_slider_param(&mut self.saturation, state.saturation, cx);
        Self::sync_slider_param(&mut self.hue, state.hue, cx);
        Self::sync_slider_param(&mut self.sharpness, state.sharpness, cx);

        // 5. 状态提示（JNI 读取失败退回系统缓存时禁止绿标假报“参数读取完成”）
        let has_pending = self.pending_mode.is_some()
            || self.pending_light_sensor.is_some()
            || self.pending_local_dimming.is_some()
            || self.backlight.pending.is_some()
            || self.black_level.pending.is_some()
            || self.contrast.pending.is_some()
            || self.saturation.pending.is_some()
            || self.hue.pending.is_some()
            || self.sharpness.pending.is_some();

        if !state.jni_synced {
            self.status_message = Some("JNI 读取异常（当前为系统缓存值）".to_string());
            self.is_error = true;
        } else if has_pending {
            self.status_message = Some("部分参数仍在待确认中 (回读值尚未匹配)".to_string());
            self.is_error = false;
        } else {
            self.status_message = Some("参数读取完成".to_string());
            self.is_error = false;
        }
        cx.notify();
    }

    /// 后台读取失败
    pub fn on_fetch_failed(&mut self, message: String, generation: u64, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        self.is_fetching = false;
        self.status_message = Some(message);
        self.is_error = true;
        cx.notify();
    }

    /// 收到 PictureModeUpdated (命令执行完毕，仅作为确认触发，非真实回读)
    pub fn on_mode_updated(
        &mut self,
        _mode: i32,
        generation: u64,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation || revision < self.mode_revision {
            return;
        }
        self.mode_awaiting_confirm = true;
        let _ = self
            .bus
            .cmd_sender
            .send(AppCommand::FetchPictureParameters {
                generation: self.generation,
            });
        cx.notify();
    }

    /// 收到 LightSensorUpdated
    pub fn on_light_sensor_updated(
        &mut self,
        _enabled: bool,
        generation: u64,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation || revision < self.light_sensor_revision {
            return;
        }
        self.light_sensor_awaiting_confirm = true;
        let _ = self
            .bus
            .cmd_sender
            .send(AppCommand::FetchPictureParameters {
                generation: self.generation,
            });
        cx.notify();
    }

    /// 收到 LocalDimmingUpdated
    pub fn on_local_dimming_updated(
        &mut self,
        _value: u32,
        generation: u64,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation || revision < self.local_dimming_revision {
            return;
        }
        self.local_dimming_awaiting_confirm = true;
        let _ = self
            .bus
            .cmd_sender
            .send(AppCommand::FetchPictureParameters {
                generation: self.generation,
            });
        cx.notify();
    }

    /// 收到 PictureSliderUpdated
    pub fn on_slider_updated(
        &mut self,
        param: PictureSliderParam,
        _value: u32,
        generation: u64,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        let slider = self.get_slider_mut(param);
        if revision < slider.revision {
            return;
        }
        slider.awaiting_confirm = true;
        let _ = self
            .bus
            .cmd_sender
            .send(AppCommand::FetchPictureParameters {
                generation: self.generation,
            });
        cx.notify();
    }

    /// 外部背光更新通知同步
    pub fn on_backlight_updated(
        &mut self,
        value: Option<u32>,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        if let Some(target) = self.backlight.pending {
            if value == Some(target) {
                self.backlight.confirmed = value;
                self.backlight.pending = None;
                self.backlight.awaiting_confirm = false;
                self.backlight
                    .entity
                    .update(cx, |s, cx| s.set_value_opt(value, cx));
            }
        } else {
            self.backlight.confirmed = value;
            self.backlight
                .entity
                .update(cx, |s, cx| s.set_value_opt(value, cx));
        }
        cx.notify();
    }

    /// ADB 操作失败 (清除 pending 并显示原因，拒绝假绿)
    pub fn on_adb_operation_failed(
        &mut self,
        message: &str,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        self.clear_all_pending(cx);
        self.status_message = Some(format!("操作失败: {}", message));
        self.is_error = true;
        self.is_fetching = false;
        cx.notify();
    }

    /// 清空所有未确认写状态并将滑块实体复位为真实已确认值
    fn clear_all_pending(&mut self, cx: &mut Context<Self>) {
        self.pending_mode = None;
        self.mode_awaiting_confirm = false;

        self.pending_light_sensor = None;
        self.light_sensor_awaiting_confirm = false;

        self.pending_local_dimming = None;
        self.local_dimming_awaiting_confirm = false;

        Self::reset_slider_pending(&mut self.backlight, cx);
        Self::reset_slider_pending(&mut self.black_level, cx);
        Self::reset_slider_pending(&mut self.contrast, cx);
        Self::reset_slider_pending(&mut self.saturation, cx);
        Self::reset_slider_pending(&mut self.hue, cx);
        Self::reset_slider_pending(&mut self.sharpness, cx);
    }

    fn reset_slider_pending(slider: &mut SliderParamState, cx: &mut Context<Self>) {
        slider.pending = None;
        slider.awaiting_confirm = false;
        let confirmed = slider.confirmed;
        slider
            .entity
            .update(cx, |s, cx| s.set_value_opt(confirmed, cx));
    }

    fn sync_slider_param(
        slider: &mut SliderParamState,
        read_val: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        if let Some(target) = slider.pending {
            if read_val == Some(target) {
                slider.confirmed = read_val;
                slider.pending = None;
                slider.awaiting_confirm = false;
                slider
                    .entity
                    .update(cx, |s, cx| s.set_value_opt(read_val, cx));
            }
        } else {
            slider.confirmed = read_val;
            slider
                .entity
                .update(cx, |s, cx| s.set_value_opt(read_val, cx));
        }
    }

    fn get_slider_mut(&mut self, param: PictureSliderParam) -> &mut SliderParamState {
        match param {
            PictureSliderParam::Backlight => &mut self.backlight,
            PictureSliderParam::BlackLevel => &mut self.black_level,
            PictureSliderParam::Contrast => &mut self.contrast,
            PictureSliderParam::Saturation => &mut self.saturation,
            PictureSliderParam::Hue => &mut self.hue,
            PictureSliderParam::Sharpness => &mut self.sharpness,
            _ => &mut self.backlight,
        }
    }
}

impl Render for PicturePage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let section = crate::ui::navigation::section(cx, crate::ui::navigation::PICTURE);
        let is_connected = self.is_connected;
        let is_fetching = self.is_fetching;

        // 真实场景名与 HDR 上下文统一使用同一份最新观测状态，避免出现“场景显示 HDR 但按钮显示 SDR”的矛盾
        let signal_ctx = PictureParametersState {
            mode: self.observed_mode.or(self.confirmed_mode),
            mode_from_jni: self.observed_mode_from_jni,
            preset_scenario: self.confirmed_preset_scenario,
            hdr_active: self.confirmed_hdr_active,
            ..Default::default()
        };
        let is_hdr = signal_ctx.is_hdr_context();
        let display_mode = signal_ctx.effective_display_mode();
        let scene_text = match display_mode {
            Some(m) => format!("{} ({})", get_picture_scene_name(m), m),
            None if self.observed_mode.is_some() || self.confirmed_mode.is_some() => {
                "待硬件确认".to_string()
            }
            None => "未知场景".to_string(),
        };
        let is_scene_known = display_mode.is_some();

        // 渲染顶部标题与刷新工具栏
        let header = div()
            .flex()
            .flex_row()
            .justify_between()
            .items_center()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(ThemeColors::TEXT_PRIMARY()))
                            .child(crate::ui::navigation::section_label(cx, crate::ui::navigation::PICTURE)),
                    )

            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .children(if let Some(msg) = &self.status_message {
                        Some(badge(
                            msg.clone(),
                            if self.is_error {
                                ThemeColors::STATUS_ERROR_BG()
                            } else {
                                ThemeColors::STATUS_SUCCESS_BG()
                            },
                            if self.is_error {
                                ThemeColors::STATUS_ERROR()
                            } else {
                                ThemeColors::STATUS_SUCCESS()
                            },
                        ))
                    } else {
                        None
                    })
                    .children(if is_fetching {
                        Some(badge(
                            "正在同步硬件...",
                            ThemeColors::BG_BUTTON(),
                            ThemeColors::ACCENT_CYAN(),
                        ))
                    } else {
                        None
                    })
                    .child(
                        div()
                            .id("btn_refresh_picture_parameters")
                            .child(action_button(
                                "刷新参数",
                                false,
                                !is_connected || is_fetching,
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fetch_parameters(cx);
                            })),
                    ),
            );

        // 1. 真实硬件场景状态卡片
        let scene_card = card_container().py_2().child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .items_center()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(rgb(ThemeColors::TEXT_PRIMARY()))
                                .child("当前硬件场景:"),
                        )
                        .child(badge(
                            scene_text,
                            if is_scene_known {
                                ThemeColors::ACCENT_BG_SUBTLE()
                            } else {
                                ThemeColors::BG_BUTTON()
                            },
                            if is_scene_known {
                                ThemeColors::ACCENT_CYAN()
                            } else {
                                ThemeColors::TEXT_MUTED()
                            },
                        ))
                        .children(if let Some(target_mode) = self.pending_mode {
                            Some(badge(
                                format!(
                                    "待确认: {}{}",
                                    get_picture_scene_name(target_mode),
                                    if self.mode_awaiting_confirm {
                                        " (等待回读匹配)"
                                    } else {
                                        " (命令在途)"
                                    }
                                ),
                                ThemeColors::STATUS_WARNING_BG(),
                                ThemeColors::STATUS_WARNING(),
                            ))
                        } else {
                            None
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(ThemeColors::TEXT_MUTED()))
                        .child(if !is_connected {
                            "设备未连接 · 页面控件已禁用"
                        } else if self.last_jni_synced {
                            "硬件寄存器已实时同步"
                        } else {
                            "仅系统缓存值（JNI 未就绪）"
                        }),
                ),
        );

        // 2. 画面模式三组按钮（按当前 SDR/HDR 状态自动对齐 MTK 底层编号：SDR 14/10/9，HDR 18/16/17）
        let active_mode_display = self.pending_mode.or(display_mode);
        let mode_presets = [
            PictureModePreset::Standard,
            PictureModePreset::Game,
            PictureModePreset::Movie,
        ];

        let mode_card = crate::ui::navigation::emphasis(card_container(), cx, "picture-mode")
            .child(
                div()
                    .flex()
                    .flex_row().flex_wrap().items_center()
                    .gap_2()
                    .child(div().text_sm().mr_2().child("画面模式"))
                    .children(mode_presets.into_iter().map(|preset| {
                        let target_val = preset.target_mtk_mode(is_hdr);
                        let is_selected =
                            active_mode_display.is_some_and(|m| preset.matches_mtk_mode(m));
                        let is_pending_this =
                            self.pending_mode.is_some_and(|m| preset.matches_mtk_mode(m));
                        let label_str =
                            format!("{} ({})", preset.display_label(is_hdr), target_val);
                        let full_label = if is_pending_this {
                            format!("{} [待确认]", label_str)
                        } else {
                            label_str
                        };

                        div()
                            .id(("btn_picture_mode", target_val as usize))
                            .child(option_button(full_label, is_selected, !is_connected))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_mode(target_val, cx);
                            }))
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(ThemeColors::TEXT_MUTED()))
                    .child(if let Some(m) = display_mode {
                        let matched_any = mode_presets.iter().any(|p| p.matches_mtk_mode(m));
                        if !matched_any {
                            format!(
                                "提示：当前显示器处于扩展模式 [{}]，未激活标准三档预设。",
                                get_picture_scene_name(m)
                            )
                        } else if is_hdr {
                            "当前处于 HDR 信号：快捷按钮将自动切换到对应的 HDR 标准 / HDR 游戏 / HDR 电影模式。".to_string()
                        } else {
                            "支持在日常办公标准、低延迟游戏与高动态电影预设间直接切换。".to_string()
                        }
                    } else {
                        "模式状态未知，请先刷新或连接设备。".to_string()
                    }),
            );

        // 3. 自动光感与精密控光卡片
        let cur_light_sensor = self.pending_light_sensor.or(self.confirmed_light_sensor);
        let cur_local_dimming = self.pending_local_dimming.or(self.confirmed_local_dimming);

        let dimming_levels = [(0, "0 关"), (1, "1 低"), (2, "2 中"), (3, "3 高")];

        let dimming_and_sensor_card = card_container()
            .child(crate::ui::navigation::emphasis(div(), cx, "sensor").flex().flex_wrap().items_center().justify_between().gap_2()
                .child(div().text_sm().child("自动光感 · 环境光自适应"))
                .child(div().flex().items_center().gap_2()
                    .when(self.pending_light_sensor.is_some(), |d| d.child(badge("待确认", ThemeColors::STATUS_WARNING_BG(), ThemeColors::STATUS_WARNING())))
                    .child(option_button(match cur_light_sensor { Some(true) => "光感：开启", Some(false) => "光感：关闭", None => "光感：未知" }, cur_light_sensor == Some(true), !is_connected)
                        .id("btn_picture_light_sensor")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let current = this.pending_light_sensor.or(this.confirmed_light_sensor).unwrap_or(false);
                            this.set_light_sensor(!current, cx);
                        })))))
            .child(crate::ui::navigation::emphasis(div(), cx, "dimming").flex().flex_wrap().items_center().justify_between().gap_2()
                .child(div().text_sm().child("精密控光 · 分区背光"))
                .child(div().flex().flex_wrap().items_center().gap_2()
                    .when(self.pending_local_dimming.is_some(), |d| d.child(badge("待确认", ThemeColors::STATUS_WARNING_BG(), ThemeColors::STATUS_WARNING())))
                    .children(dimming_levels.into_iter().map(|(level, label)| {
                        option_button(label, cur_local_dimming == Some(level), !is_connected)
                            .id(("btn_picture_local_dimming", level as usize))
                            .on_click(cx.listener(move |this, _, _, cx| this.set_local_dimming(level, cx)))
                    }))));

        // 4. 6 个核心滑块卡片 (背光 1..100, 黑色级别/对比度/饱和度/色调/锐度 0..100)
        let render_slider_row = |slider: &SliderParamState| -> Div {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(if slider.pending.is_some() {
                    Some(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .px_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(ThemeColors::TEXT_MUTED()))
                                    .child(format!("{} 参数写操作已发出", slider.label)),
                            )
                            .child(badge(
                                if slider.awaiting_confirm {
                                    "已下发 · 待硬件回读匹配"
                                } else {
                                    "命令在途 · 待确认"
                                },
                                ThemeColors::STATUS_WARNING_BG(),
                                ThemeColors::STATUS_WARNING(),
                            )),
                    )
                } else {
                    None
                })
                .child(slider.entity.clone())
        };

        let sliders_card = card_container()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(ThemeColors::TEXT_PRIMARY()))
                            .child("基础画面滑块调节"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(ThemeColors::TEXT_MUTED()))
                            .child("画面参数范围 0–100"),
                    ),
            )

            .child(render_slider_row(&self.black_level))
            .child(render_slider_row(&self.contrast))
            .child(render_slider_row(&self.saturation))
            .child(render_slider_row(&self.hue))
            .child(render_slider_row(&self.sharpness));

        // 5. 高级画质阶段说明（明确声明高级控件为另一阶段，拒绝虚假完整）
        // 主容器
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(header)
            .child(scene_card)
            .when(self.advanced.read(cx).is_busy() || self.pending_mode.is_some() || self.pending_light_sensor.is_some()
                || self.pending_local_dimming.is_some() || [&self.backlight, &self.black_level, &self.contrast,
                    &self.saturation, &self.hue, &self.sharpness].iter().any(|s| s.pending.is_some()), |d|
                d.child(badge("画面调整正在写入或等待硬件确认", ThemeColors::STATUS_WARNING_BG(), ThemeColors::STATUS_WARNING())))
            .when(section == "mode", |d| d.child(mode_card).child(dimming_and_sensor_card)
                .child(card_container().child(render_slider_row(&self.backlight))))
            .when(section == "parameters", |d| d.child(sliders_card))
            .when(section == "color" || section == "motion", |d| d.child(self.advanced.clone()))
    }
}

pub fn render_picture_page(picture_page: Entity<PicturePage>) -> Div {
    div().w_full().child(picture_page)
}
