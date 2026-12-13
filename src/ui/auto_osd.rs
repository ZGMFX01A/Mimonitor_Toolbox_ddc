//! 自动切换配置后的屏幕中下侧半透明轻量 OSD 提示窗口。
//!
//! 设计要点：
//! - 采用 Win32 原生分层无焦点穿透窗口（`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`），
//!   无需冷启动 GPUI / Direct3D 子进程，在主窗口关闭（后台常驻）、普通桌面或无边框全屏窗口下均可不抢焦点、鼠标穿透地展示；
//!   在独占全屏（Exclusive Fullscreen）或安全桌面等系统受限会话下不会强行切出前台窗口。
//! - 优先定位到目标显示器工作区的水平居中、底部偏上位置（中下侧），自动适配多屏不同 DPI 与负坐标副屏。
//! - 窗口过程内所有状态访问均通过极短锁作用域提取值快照，绝不持有任何可变引用跨越可能同步派发消息的 Win32 API。

#[cfg(windows)]
mod imp {
    use parking_lot::{Condvar, Mutex};
    use std::collections::VecDeque;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};
    use windows::core::{w, BOOL, PCWSTR};
    use windows::Win32::Foundation::{
        COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
        CreateRoundRectRgn, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse,
        EndPaint, EnumDisplayMonitors, FillRect, GetDC, GetMonitorInfoW, GetTextExtentPoint32W,
        InvalidateRect, MonitorFromPoint, ReleaseDC, RoundRect, SelectObject, SetBkMode,
        SetTextColor, SetWindowRgn, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
        DEFAULT_PITCH, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_SWISS,
        FW_NORMAL, FW_SEMIBOLD, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
        MONITOR_DEFAULTTOPRIMARY, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetMessageW, GetWindowLongPtrW, IsWindow, KillTimer, PostMessageW, PostQuitMessage,
        RegisterClassW, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, TranslateMessage, GWLP_USERDATA, HWND_TOPMOST, LWA_ALPHA, MSG, SWP_NOACTIVATE,
        SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WM_APP, WM_DESTROY, WM_DPICHANGED,
        WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    /// 触发消费队列并展示/更新自动切换提示的自定义消息
    const WM_APP_SHOW: u32 = WM_APP + 0x31;
    /// 请求安全销毁窗口并退出 OSD 线程的自定义消息
    const WM_APP_SHUTDOWN: u32 = WM_APP + 0x32;
    /// 收到 `WM_DPICHANGED` 后异步重排窗口布局的自定义消息（避免在 Win32 同步回调内递归重排）
    const WM_APP_RELAYOUT: u32 = WM_APP + 0x33;
    /// 淡入/停留/淡出动画定时器编号
    const ANIM_TIMER_ID: usize = 1;
    /// 定时器刷新周期（约 50 FPS）
    const ANIM_TICK_MS: u32 = 20;

    /// 最高不透明度（222 / 255 ≈ 87%，呈柔和半透明磨砂胶囊效果）
    const MAX_ALPHA: u8 = 222;
    /// 淡入阶段时长
    const FADE_IN_DURATION: Duration = Duration::from_millis(140);
    /// 稳态停留展示时长
    const HOLD_DURATION: Duration = Duration::from_millis(2600);
    /// 队列中存在下一条待播提示时，当前条的最短可读停留时长
    const QUEUED_SWITCH_HOLD: Duration = Duration::from_millis(1100);
    /// 淡出阶段时长
    const FADE_OUT_DURATION: Duration = Duration::from_millis(300);
    /// 待播提示有界队列上限（既防止连续联动互相吞掉，又防止高频触发无限堆积）
    pub(super) const MAX_QUEUE_LEN: usize = 4;
    /// 退出时最多等待 800ms 的线程退出信号，避免异常场景卡死主进程退出
    const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_millis(800);

    /// 构造 Win32 COLORREF（内部字节序为 0x00BBGGRR）
    const fn rgb_colorref(r: u8, g: u8, b: u8) -> COLORREF {
        COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct AutoOsdPayload {
        pub title: String,
        pub detail: String,
        pub target_device_name: Option<String>,
        pub generation: u64,
    }

    /// 小型有界去重提示队列（支持结合当前正在展示内容去重与按代次淘汰旧设备提示）
    #[derive(Debug, Default)]
    pub(super) struct PayloadQueue {
        items: VecDeque<AutoOsdPayload>,
        /// 记录当前正在屏幕上展示的内容（隐藏时为 None），用于对正在展示的相同提醒去重
        active_showing: Option<(String, String, u64)>,
    }

    impl PayloadQueue {
        pub(super) fn push(&mut self, payload: AutoOsdPayload) -> bool {
            // 若当前队列为空且与屏幕上正在展示的内容完全相同，直接去重，不重复排队
            if self.items.is_empty() {
                if let Some((ref cur_t, ref cur_d, cur_gen)) = self.active_showing {
                    if cur_t == &payload.title
                        && cur_d == &payload.detail
                        && (payload.generation == 0 || cur_gen == payload.generation)
                    {
                        return false;
                    }
                }
            }
            // 相邻重复提示直接去重
            if let Some(last) = self.items.back_mut() {
                if last.title == payload.title && last.detail == payload.detail {
                    last.target_device_name = payload.target_device_name;
                    last.generation = payload.generation;
                    return false;
                }
            }
            while self.items.len() >= MAX_QUEUE_LEN {
                self.items.pop_front();
            }
            self.items.push_back(payload);
            true
        }

        pub(super) fn pop_for_generation(&mut self, active_generation: u64) -> Option<AutoOsdPayload> {
            while let Some(item) = self.items.pop_front() {
                if item.generation == 0
                    || active_generation == 0
                    || item.generation == active_generation
                {
                    self.active_showing =
                        Some((item.title.clone(), item.detail.clone(), item.generation));
                    return Some(item);
                }
            }
            None
        }

        pub(super) fn clear_stale_generation(&mut self, active_generation: u64) {
            self.items
                .retain(|item| item.generation == 0 || item.generation == active_generation);
            if self
                .active_showing
                .as_ref()
                .is_some_and(|(_, _, g)| *g != 0 && *g != active_generation)
            {
                self.active_showing = None;
            }
        }

        pub(super) fn clear_active_showing(&mut self) {
            self.active_showing = None;
        }

        pub(super) fn has_valid_pending(&self, active_generation: u64) -> bool {
            self.items.iter().any(|item| {
                item.generation == 0
                    || active_generation == 0
                    || item.generation == active_generation
            })
        }
    }

    struct OsdController {
        hwnd: isize,
        queue: Arc<Mutex<PayloadQueue>>,
        alive: Arc<AtomicBool>,
        exit_signal: Arc<(Mutex<bool>, Condvar)>,
        thread: Option<JoinHandle<()>>,
    }

    /// 仅保护当前活动控制器指针（短临界区，不跨线程启动握手持锁，避免拖慢 `shutdown()`）
    static CONTROLLER: Mutex<Option<OsdController>> = Mutex::new(None);
    /// 串行化初始化流程，避免并发 `show()` 重复创建多个窗口
    static INIT_LOCK: Mutex<()> = Mutex::new(());
    /// 进程进入退出阶段后置为 true，禁止新建 OSD 线程
    static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
    /// 当前有效设备会话代次（0 表示不限代次；切设备/断连时推进以丢弃旧设备队列项）
    static ACTIVE_GENERATION: AtomicU64 = AtomicU64::new(0);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum AnimPhase {
        Hidden,
        FadingIn,
        Holding,
        FadingOut,
    }

    struct WindowState {
        queue: Arc<Mutex<PayloadQueue>>,
        title: String,
        detail: String,
        target_device_name: Option<String>,
        scale: f32,
        pending_dpi: Option<u32>,
        phase: AnimPhase,
        phase_started: Instant,
        alpha: u8,
    }

    impl WindowState {
        fn new(queue: Arc<Mutex<PayloadQueue>>) -> Self {
            Self {
                queue,
                title: String::new(),
                detail: String::new(),
                target_device_name: None,
                scale: 1.0,
                pending_dpi: None,
                phase: AnimPhase::Hidden,
                phase_started: Instant::now(),
                alpha: 0,
            }
        }
    }

    /// 纯值快照：在释放 `WindowState` 锁后再传递给 Win32 布局/显示 API，杜绝 FFI 重入借用别名
    struct LayoutPlan {
        x: i32,
        y: i32,
        win_w: i32,
        win_h: i32,
        corner_diameter: i32,
        alpha: u8,
        start_timer: bool,
    }

    /// 纯值快照：在释放 `WindowState` 锁后再用于 `WM_PAINT` 绘制
    struct PaintSnapshot {
        title: String,
        detail: String,
        scale: f32,
    }

    /// 定时器步进后需在锁外执行的 Win32 动作
    enum StepAction {
        None,
        KillTimer,
        SetAlpha(u8),
        HideWindow,
        ShowNext(AutoOsdPayload),
    }

    /// 根据可用工作区宽度与缩放倍率计算安全的最小/最大窗口宽度，防止极窄工作区溢出
    pub(super) fn compute_width_bounds(work_w: i32, scale: f32) -> (i32, i32) {
        let side_margin = (48.0 * scale).round() as i32;
        let avail_w = (work_w - side_margin).max(work_w.min(80).max(1));
        let min_w = ((240.0 * scale).round() as i32).min(avail_w);
        let max_w = avail_w.clamp(min_w, (540.0 * scale).round() as i32);
        (min_w, max_w)
    }

    /// 根据工作区矩形、窗口像素尺寸与缩放比例，计算屏幕中下侧居中位置
    pub(super) fn compute_bottom_center_origin(
        work_left: i32,
        work_top: i32,
        work_right: i32,
        work_bottom: i32,
        win_w: i32,
        win_h: i32,
        scale: f32,
    ) -> (i32, i32) {
        let work_w = (work_right - work_left).max(win_w);
        let work_h = (work_bottom - work_top).max(win_h);
        let x = work_left + (work_w - win_w) / 2;
        let margin = ((work_h as f32) * 0.085)
            .clamp(56.0 * scale, 110.0 * scale)
            .round() as i32;
        let min_y = work_top + (16.0 * scale).round() as i32;
        let y = (work_bottom - margin - win_h).max(min_y);
        (x, y)
    }

    struct MonitorMatch {
        target_name: String,
        found: Option<(HMONITOR, RECT)>,
    }

    unsafe extern "system" fn enum_monitor_proc(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut MonitorMatch);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(monitor, &mut info.monitorInfo as *mut MONITORINFO).as_bool() {
            let len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let name = String::from_utf16_lossy(&info.szDevice[..len]);
            if name.eq_ignore_ascii_case(&ctx.target_name) {
                ctx.found = Some((monitor, info.monitorInfo.rcWork));
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    /// 查找目标显示器（若未指定或未找到，则回退到主显示器）的工作区与 DPI 缩放比例
    unsafe fn resolve_monitor_work_area(target_device_name: Option<&str>) -> (RECT, f32) {
        let mut matched: Option<(HMONITOR, RECT)> = None;
        if let Some(target_name) = target_device_name.filter(|s| !s.trim().is_empty()) {
            let mut ctx = MonitorMatch {
                target_name: target_name.to_string(),
                found: None,
            };
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(enum_monitor_proc),
                LPARAM(&mut ctx as *mut MonitorMatch as isize),
            );
            matched = ctx.found;
        }

        let (monitor, work_rect) = if let Some(pair) = matched {
            pair
        } else {
            let primary = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let rect = if GetMonitorInfoW(primary, &mut info).as_bool() {
                info.rcWork
            } else {
                RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1040,
                }
            };
            (primary, rect)
        };

        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let scale = (dx.max(96) as f32) / 96.0;
        (work_rect, scale)
    }

    unsafe fn create_ui_font(pixel_height: i32, bold: bool) -> windows::Win32::Graphics::Gdi::HFONT {
        CreateFontW(
            -pixel_height,
            0,
            0,
            0,
            if bold {
                FW_SEMIBOLD.0 as i32
            } else {
                FW_NORMAL.0 as i32
            },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            w!("Microsoft YaHei UI"),
        )
    }

    /// 将文本编码为带尾随 NUL 哨兵的 UTF-16 缓冲区，并返回 `(buffer, valid_len)`。
    ///
    /// - 过滤嵌入式 `\0` 字符，避免提前截断；
    /// - 空文本直接返回 `None`，绝不向 `DrawTextW` / `GetTextExtentPoint32W` 传入 Rust 空切片的悬垂非空指针（如 `0x2`）。
    pub(super) fn encode_win32_text(text: &str) -> Option<(Vec<u16>, usize)> {
        let mut wide = Vec::with_capacity(text.len() + 1);
        for c in text.chars() {
            if c != '\0' {
                let mut buf = [0u16; 2];
                wide.extend_from_slice(c.encode_utf16(&mut buf));
            }
        }
        let valid_len = wide.len();
        if valid_len == 0 {
            return None;
        }
        // 追加尾随 NUL 哨兵，防止部分 Win32 文本 API 越过 cchText 探查终止符时越界读取
        wide.push(0);
        Some((wide, valid_len))
    }

    /// 安全调用 Win32 `DrawTextW`：空文本直接跳过，避免空切片悬垂指针触发 `USER32!DrawTextExW` 访问违例。
    pub(super) unsafe fn draw_text_line(
        hdc: HDC,
        text: &str,
        rect: &mut RECT,
        flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
    ) {
        let Some((mut buf, valid_len)) = encode_win32_text(text) else {
            return;
        };
        let _ = DrawTextW(hdc, &mut buf[..valid_len], rect, flags);
    }

    unsafe fn measure_text_width(
        hdc: HDC,
        font: windows::Win32::Graphics::Gdi::HFONT,
        text: &str,
    ) -> i32 {
        let Some((wide, valid_len)) = encode_win32_text(text) else {
            return 0;
        };
        let old = SelectObject(hdc, font.into());
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(hdc, &wide[..valid_len], &mut sz);
        SelectObject(hdc, old);
        sz.cx
    }

    /// 依据纯值参数计算窗口几何快照（不持有 WindowState 锁）
    unsafe fn build_layout_plan(
        title: &str,
        detail: &str,
        work_rect: RECT,
        scale: f32,
        alpha: u8,
        start_timer: bool,
    ) -> LayoutPlan {
        let scale = scale.max(1.0);
        let title_px = (14.0 * scale).round() as i32;
        let detail_px = (12.5 * scale).round() as i32;
        let pad_x = (18.0 * scale).round() as i32;
        let dot_block = (18.0 * scale).round() as i32;
        let work_w = (work_rect.right - work_rect.left).max(1);
        let (min_w, max_w) = compute_width_bounds(work_w, scale);

        let screen_dc = GetDC(None);
        let (title_w, detail_w) = if !screen_dc.is_invalid() {
            let f_title = create_ui_font(title_px, true);
            let f_detail = create_ui_font(detail_px, false);
            let tw = measure_text_width(screen_dc, f_title, title);
            let dw = measure_text_width(screen_dc, f_detail, detail);
            let _ = DeleteObject(f_title.into());
            let _ = DeleteObject(f_detail.into());
            let _ = ReleaseDC(None, screen_dc);
            (tw, dw)
        } else {
            ((220.0 * scale) as i32, (260.0 * scale) as i32)
        };

        let content_w =
            title_w.max(detail_w) + dot_block + pad_x * 2 + (8.0 * scale).round() as i32;
        let win_w = content_w.clamp(min_w, max_w);
        let has_two_lines = !title.trim().is_empty() && !detail.trim().is_empty();
        let win_h = if has_two_lines {
            (64.0 * scale).round() as i32
        } else {
            (44.0 * scale).round() as i32
        };

        let (x, y) = compute_bottom_center_origin(
            work_rect.left,
            work_rect.top,
            work_rect.right,
            work_rect.bottom,
            win_w,
            win_h,
            scale,
        );
        let corner_diameter = (22.0 * scale).round() as i32;
        LayoutPlan {
            x,
            y,
            win_w,
            win_h,
            corner_diameter,
            alpha,
            start_timer,
        }
    }

    /// 在锁外执行 Win32 布局与显示调用，绝不持有 WindowState 锁跨越可能重入的 Win32 API
    unsafe fn commit_layout_plan(hwnd: HWND, state_mtx: &Mutex<WindowState>, plan: LayoutPlan) {
        let rgn = CreateRoundRectRgn(
            0,
            0,
            plan.win_w + 1,
            plan.win_h + 1,
            plan.corner_diameter,
            plan.corner_diameter,
        );
        if !rgn.is_invalid() {
            // SetWindowRgn 成功后系统接管区域所有权，不再手动释放；仅失败时手动释放防泄漏
            if SetWindowRgn(hwnd, Some(rgn), true) == 0 {
                let _ = DeleteObject(rgn.into());
            }
        }

        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), plan.alpha, LWA_ALPHA);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            plan.x,
            plan.y,
            plan.win_w,
            plan.win_h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = InvalidateRect(Some(hwnd), None, false);

        if plan.start_timer && SetTimer(Some(hwnd), ANIM_TIMER_ID, ANIM_TICK_MS, None) == 0 {
            crate::logger::log_info("自动切换 OSD 动画定时器创建失败，已跳过本次显示");
            {
                let mut state = state_mtx.lock();
                state.alpha = 0;
                state.phase = AnimPhase::Hidden;
                state.queue.lock().clear_active_showing();
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }

    unsafe fn show_payload(hwnd: HWND, state_mtx: &Mutex<WindowState>, payload: AutoOsdPayload) {
        let (work_rect, scale) = resolve_monitor_work_area(payload.target_device_name.as_deref());
        let (title, detail, alpha) = {
            let mut state = state_mtx.lock();
            state.title = payload.title;
            state.detail = payload.detail;
            state.target_device_name = payload.target_device_name;
            state.scale = scale.max(1.0);
            state.pending_dpi = None;
            if state.phase == AnimPhase::Hidden {
                state.alpha = 0;
                state.phase = AnimPhase::FadingIn;
            } else if state.alpha >= MAX_ALPHA {
                state.alpha = MAX_ALPHA;
                state.phase = AnimPhase::Holding;
            } else {
                state.phase = AnimPhase::FadingIn;
            }
            state.phase_started = Instant::now();
            (state.title.clone(), state.detail.clone(), state.alpha)
        };
        let plan = build_layout_plan(&title, &detail, work_rect, scale, alpha, true);
        commit_layout_plan(hwnd, state_mtx, plan);
    }

    unsafe fn paint_osd(hwnd: HWND, snapshot: &PaintSnapshot) {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_invalid() {
            return;
        }

        let mut client = RECT::default();
        if GetClientRect(hwnd, &mut client).is_err() {
            let _ = EndPaint(hwnd, &ps);
            return;
        }
        let w = (client.right - client.left).max(1);
        let h = (client.bottom - client.top).max(1);
        let scale = snapshot.scale.max(1.0);

        let mem_dc = CreateCompatibleDC(Some(hdc));
        if mem_dc.is_invalid() {
            let _ = EndPaint(hwnd, &ps);
            return;
        }
        let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
        if mem_bmp.is_invalid() {
            let _ = DeleteDC(mem_dc);
            let _ = EndPaint(hwnd, &ps);
            return;
        }
        let old_bmp = SelectObject(mem_dc, mem_bmp.into());

        let bg_color = rgb_colorref(20, 24, 32);
        let border_color = rgb_colorref(72, 92, 118);
        let accent_color = rgb_colorref(0, 198, 224);
        let title_color = rgb_colorref(245, 248, 252);
        let detail_color = rgb_colorref(196, 208, 224);

        let full_rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let bg_brush = CreateSolidBrush(bg_color);
        let _ = FillRect(mem_dc, &full_rect, bg_brush);

        let pen_w = (1.0 * scale).round().max(1.0) as i32;
        let inset = pen_w / 2;
        let corner_diameter = (22.0 * scale).round() as i32;
        let border_pen = CreatePen(PS_SOLID, pen_w, border_color);
        let old_pen = SelectObject(mem_dc, border_pen.into());
        let old_brush = SelectObject(mem_dc, bg_brush.into());
        let _ = RoundRect(
            mem_dc,
            inset,
            inset,
            (w - inset).max(inset + 1),
            (h - inset).max(inset + 1),
            corner_diameter,
            corner_diameter,
        );
        SelectObject(mem_dc, old_brush);
        SelectObject(mem_dc, old_pen);
        let _ = DeleteObject(border_pen.into());
        let _ = DeleteObject(bg_brush.into());

        let pad_x = (18.0 * scale).round() as i32;
        let dot_size = (8.0 * scale).round().max(6.0) as i32;
        let dot_x = pad_x;
        let dot_y = (h - dot_size) / 2;
        let dot_brush = CreateSolidBrush(accent_color);
        let dot_pen = CreatePen(PS_SOLID, 1, accent_color);
        let old_dot_pen = SelectObject(mem_dc, dot_pen.into());
        let old_dot_brush = SelectObject(mem_dc, dot_brush.into());
        let _ = Ellipse(mem_dc, dot_x, dot_y, dot_x + dot_size, dot_y + dot_size);
        SelectObject(mem_dc, old_dot_brush);
        SelectObject(mem_dc, old_dot_pen);
        let _ = DeleteObject(dot_pen.into());
        let _ = DeleteObject(dot_brush.into());

        let text_left = dot_x + dot_size + (10.0 * scale).round() as i32;
        let text_right = (w - pad_x).max(text_left + 10);
        let _ = SetBkMode(mem_dc, TRANSPARENT);

        let title_px = (14.0 * scale).round() as i32;
        let detail_px = (12.5 * scale).round() as i32;
        let f_title = create_ui_font(title_px, true);
        let f_detail = create_ui_font(detail_px, false);
        let text_flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS;

        let has_title = !snapshot.title.trim().is_empty();
        let has_detail = !snapshot.detail.trim().is_empty();
        if has_title && has_detail {
            let mut title_rect = RECT {
                left: text_left,
                top: (10.0 * scale).round() as i32,
                right: text_right,
                bottom: (33.0 * scale).round() as i32,
            };
            let mut detail_rect = RECT {
                left: text_left,
                top: (33.0 * scale).round() as i32,
                right: text_right,
                bottom: h - (9.0 * scale).round() as i32,
            };

            let old_font = SelectObject(mem_dc, f_title.into());
            let _ = SetTextColor(mem_dc, title_color);
            draw_text_line(mem_dc, &snapshot.title, &mut title_rect, text_flags);

            SelectObject(mem_dc, f_detail.into());
            let _ = SetTextColor(mem_dc, detail_color);
            draw_text_line(mem_dc, &snapshot.detail, &mut detail_rect, text_flags);
            SelectObject(mem_dc, old_font);
        } else if has_title || has_detail {
            let mut line_rect = RECT {
                left: text_left,
                top: 0,
                right: text_right,
                bottom: h,
            };
            let (font, color, text) = if has_title {
                (f_title, title_color, snapshot.title.as_str())
            } else {
                (f_detail, detail_color, snapshot.detail.as_str())
            };
            let old_font = SelectObject(mem_dc, font.into());
            let _ = SetTextColor(mem_dc, color);
            draw_text_line(mem_dc, text, &mut line_rect, text_flags);
            SelectObject(mem_dc, old_font);
        }

        let _ = DeleteObject(f_title.into());
        let _ = DeleteObject(f_detail.into());

        let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(mem_bmp.into());
        let _ = DeleteDC(mem_dc);
        let _ = EndPaint(hwnd, &ps);
    }

    unsafe fn step_animation(hwnd: HWND, state_mtx: &Mutex<WindowState>) {
        let active_gen = ACTIVE_GENERATION.load(Ordering::Acquire);
        let action = {
            let mut state = state_mtx.lock();
            let elapsed = state.phase_started.elapsed();
            match state.phase {
                AnimPhase::Hidden => {
                    let next = state.queue.lock().pop_for_generation(active_gen);
                    match next {
                        Some(payload) => StepAction::ShowNext(payload),
                        None => StepAction::KillTimer,
                    }
                }
                AnimPhase::FadingIn => {
                    if elapsed >= FADE_IN_DURATION {
                        state.alpha = MAX_ALPHA;
                        state.phase = AnimPhase::Holding;
                        state.phase_started = Instant::now();
                    } else {
                        let ratio = elapsed.as_secs_f32() / FADE_IN_DURATION.as_secs_f32();
                        let next = (ratio * (MAX_ALPHA as f32)).round() as u8;
                        state.alpha = state.alpha.max(next).min(MAX_ALPHA);
                    }
                    StepAction::SetAlpha(state.alpha)
                }
                AnimPhase::Holding => {
                    let has_queued = state.queue.lock().has_valid_pending(active_gen);
                    if has_queued && elapsed >= QUEUED_SWITCH_HOLD {
                        if let Some(next) = state.queue.lock().pop_for_generation(active_gen) {
                            StepAction::ShowNext(next)
                        } else {
                            StepAction::None
                        }
                    } else if elapsed >= HOLD_DURATION {
                        state.phase = AnimPhase::FadingOut;
                        state.phase_started = Instant::now();
                        StepAction::None
                    } else {
                        StepAction::None
                    }
                }
                AnimPhase::FadingOut => {
                    let next = state.queue.lock().pop_for_generation(active_gen);
                    if let Some(next) = next {
                        StepAction::ShowNext(next)
                    } else if elapsed >= FADE_OUT_DURATION {
                        state.alpha = 0;
                        state.phase = AnimPhase::Hidden;
                        state.queue.lock().clear_active_showing();
                        StepAction::HideWindow
                    } else {
                        let remain =
                            1.0 - (elapsed.as_secs_f32() / FADE_OUT_DURATION.as_secs_f32());
                        state.alpha =
                            (remain.clamp(0.0, 1.0) * (MAX_ALPHA as f32)).round() as u8;
                        StepAction::SetAlpha(state.alpha)
                    }
                }
            }
        };

        match action {
            StepAction::None => {}
            StepAction::KillTimer => {
                let _ = KillTimer(Some(hwnd), ANIM_TIMER_ID);
            }
            StepAction::SetAlpha(alpha) => {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
            }
            StepAction::HideWindow => {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
                let _ = KillTimer(Some(hwnd), ANIM_TIMER_ID);
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            StepAction::ShowNext(payload) => {
                show_payload(hwnd, state_mtx, payload);
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Mutex<WindowState>;
        match msg {
            WM_NCHITTEST => LRESULT(-1),
            WM_ERASEBKGND => LRESULT(1),
            WM_APP_SHOW => {
                if !state_ptr.is_null() {
                    let state_mtx = &*state_ptr;
                    let active_gen = ACTIVE_GENERATION.load(Ordering::Acquire);
                    let next = {
                        let state = state_mtx.lock();
                        let should_show_now =
                            matches!(state.phase, AnimPhase::Hidden | AnimPhase::FadingOut);
                        if should_show_now {
                            state.queue.lock().pop_for_generation(active_gen)
                        } else {
                            None
                        }
                    };
                    if let Some(payload) = next {
                        show_payload(hwnd, state_mtx, payload);
                    }
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                // 仅记录目标 DPI 并投递异步重排消息，绝不在 Win32 同步回调栈内递归调用 SetWindowPos
                if !state_ptr.is_null() {
                    let state_mtx = &*state_ptr;
                    let dpi = (wparam.0 & 0xFFFF) as u32;
                    let need_relayout = {
                        let mut state = state_mtx.lock();
                        if state.phase != AnimPhase::Hidden {
                            state.pending_dpi = Some(dpi.max(96));
                            true
                        } else {
                            false
                        }
                    };
                    if need_relayout {
                        let _ = PostMessageW(Some(hwnd), WM_APP_RELAYOUT, WPARAM(0), LPARAM(0));
                    }
                }
                LRESULT(0)
            }
            WM_APP_RELAYOUT => {
                if !state_ptr.is_null() {
                    let state_mtx = &*state_ptr;
                    let relayout = {
                        let mut state = state_mtx.lock();
                        if state.phase != AnimPhase::Hidden {
                            state.pending_dpi.take().map(|dpi| {
                                let new_scale = (dpi.max(96) as f32) / 96.0;
                                state.scale = new_scale;
                                (
                                    state.title.clone(),
                                    state.detail.clone(),
                                    state.target_device_name.clone(),
                                    new_scale,
                                    state.alpha,
                                )
                            })
                        } else {
                            state.pending_dpi = None;
                            None
                        }
                    };
                    if let Some((title, detail, target, new_scale, alpha)) = relayout {
                        let (work_rect, _) = resolve_monitor_work_area(target.as_deref());
                        let plan =
                            build_layout_plan(&title, &detail, work_rect, new_scale, alpha, false);
                        commit_layout_plan(hwnd, state_mtx, plan);
                    }
                }
                LRESULT(0)
            }
            WM_TIMER => {
                if !state_ptr.is_null() && wparam.0 == ANIM_TIMER_ID {
                    step_animation(hwnd, &*state_ptr);
                }
                LRESULT(0)
            }
            WM_PAINT => {
                // 隐藏态或文本为空时仅验证更新区域后直接返回，避免新建 1x1 分层窗口首帧空绘
                let snapshot = if !state_ptr.is_null() {
                    let state = (*state_ptr).lock();
                    if state.phase == AnimPhase::Hidden
                        || (state.title.trim().is_empty() && state.detail.trim().is_empty())
                    {
                        None
                    } else {
                        Some(PaintSnapshot {
                            title: state.title.clone(),
                            detail: state.detail.clone(),
                            scale: state.scale,
                        })
                    }
                } else {
                    None
                };
                if let Some(snapshot) = snapshot {
                    paint_osd(hwnd, &snapshot);
                } else {
                    let mut ps = PAINTSTRUCT::default();
                    let _ = BeginPaint(hwnd, &mut ps);
                    let _ = EndPaint(hwnd, &ps);
                }
                LRESULT(0)
            }
            WM_APP_SHUTDOWN => {
                let _ = KillTimer(Some(hwnd), ANIM_TIMER_ID);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), ANIM_TIMER_ID);
                if !state_ptr.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(state_ptr as *mut Mutex<WindowState>));
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn ensure_controller() -> Option<(isize, Arc<Mutex<PayloadQueue>>)> {
        if SHUTTING_DOWN.load(Ordering::Acquire) {
            return None;
        }
        // 快路径：短临界区复用已有健康控制器，不持 INIT_LOCK
        {
            let mut guard = CONTROLLER.lock();
            if let Some(ctrl) = guard.as_ref() {
                let valid_window = unsafe {
                    let hwnd = HWND(ctrl.hwnd as *mut std::ffi::c_void);
                    ctrl.alive.load(Ordering::Acquire) && IsWindow(Some(hwnd)).as_bool()
                };
                if valid_window {
                    return Some((ctrl.hwnd, ctrl.queue.clone()));
                }
                let _ = guard.take();
            }
        }

        // 慢路径：仅由 INIT_LOCK 串行化初始化，绝不持 CONTROLLER 锁等待线程创建（避免阻塞 shutdown）
        let _init_guard = INIT_LOCK.lock();
        if SHUTTING_DOWN.load(Ordering::Acquire) {
            return None;
        }
        {
            let guard = CONTROLLER.lock();
            if let Some(ctrl) = guard.as_ref() {
                let valid_window = unsafe {
                    let hwnd = HWND(ctrl.hwnd as *mut std::ffi::c_void);
                    ctrl.alive.load(Ordering::Acquire) && IsWindow(Some(hwnd)).as_bool()
                };
                if valid_window {
                    return Some((ctrl.hwnd, ctrl.queue.clone()));
                }
            }
        }

        let queue = Arc::new(Mutex::new(PayloadQueue::default()));
        let queue_thread = queue.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_thread = alive.clone();
        let exit_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let exit_signal_thread = exit_signal.clone();
        // 使用零容量同步通道做 rendezvous 握手：仅当调用方在超时内成功接走 HWND 时 send 才返回 Ok，
        // 彻底消除初始化超时后的孤儿线程竞争窗口。
        let (tx, rx) = mpsc::sync_channel::<Option<isize>>(0);

        let handle = thread::Builder::new()
            .name("mimonitor-auto-osd".into())
            .spawn(move || unsafe {
                struct ExitGuard {
                    alive: Arc<AtomicBool>,
                    signal: Arc<(Mutex<bool>, Condvar)>,
                }
                impl Drop for ExitGuard {
                    fn drop(&mut self) {
                        self.alive.store(false, Ordering::Release);
                        let mut done = self.signal.0.lock();
                        *done = true;
                        self.signal.1.notify_all();
                    }
                }
                let _exit_guard = ExitGuard {
                    alive: alive_thread,
                    signal: exit_signal_thread,
                };

                let class_name = w!("MimonitorAutoSwitchOsdWindow");
                let instance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: instance,
                    lpszClassName: class_name,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let ex_style = WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE;

                let Ok(hwnd) = CreateWindowExW(
                    ex_style,
                    class_name,
                    PCWSTR::null(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    Some(instance),
                    None,
                ) else {
                    let _ = tx.send(None);
                    return;
                };

                let state_ptr = Box::into_raw(Box::new(Mutex::new(WindowState::new(queue_thread))));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);

                if SHUTTING_DOWN.load(Ordering::Acquire) || tx.send(Some(hwnd.0 as isize)).is_err()
                {
                    let _ = DestroyWindow(hwnd);
                    return;
                }

                let mut msg = MSG::default();
                loop {
                    let ret = GetMessageW(&mut msg, None, 0, 0).0;
                    if ret > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    } else if ret == 0 {
                        break;
                    } else {
                        crate::logger::log_info("自动切换 OSD 消息循环遇到系统错误，已安全退出");
                        let _ = DestroyWindow(hwnd);
                        break;
                    }
                }
            })
            .ok()?;

        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Some(hwnd)) => {
                // 在同一 CONTROLLER 锁临界区内再次检查 SHUTTING_DOWN，彻底消除与 shutdown() 登记竞争
                let registered = {
                    let mut guard = CONTROLLER.lock();
                    if SHUTTING_DOWN.load(Ordering::Acquire) {
                        false
                    } else {
                        *guard = Some(OsdController {
                            hwnd,
                            queue: queue.clone(),
                            alive,
                            exit_signal,
                            thread: Some(handle),
                        });
                        true
                    }
                };
                if !registered {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd as *mut std::ffi::c_void)),
                            WM_APP_SHUTDOWN,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                    return None;
                }
                Some((hwnd, queue))
            }
            _ => None,
        }
    }

    pub fn show(
        title: String,
        detail: String,
        target_device_name: Option<String>,
        generation: u64,
    ) {
        if SHUTTING_DOWN.load(Ordering::Acquire)
            || (title.trim().is_empty() && detail.trim().is_empty())
        {
            return;
        }
        if generation != 0 {
            let current = ACTIVE_GENERATION.load(Ordering::Acquire);
            if current != 0 && generation < current {
                return;
            }
            ACTIVE_GENERATION.fetch_max(generation, Ordering::AcqRel);
        }
        let Some((hwnd_raw, queue)) = ensure_controller() else {
            return;
        };
        let pushed = queue.lock().push(AutoOsdPayload {
            title,
            detail,
            target_device_name,
            generation,
        });
        if !pushed {
            return;
        }
        unsafe {
            let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
            if PostMessageW(Some(hwnd), WM_APP_SHOW, WPARAM(0), LPARAM(0)).is_err() {
                // 仅在确认窗口或线程确实已失效时才移除控制器；普通消息队列拥挤仅记录日志，不丢失线程控制权
                let mut guard = CONTROLLER.lock();
                if let Some(ctrl) = guard.as_ref() {
                    if ctrl.hwnd == hwnd_raw
                        && (!ctrl.alive.load(Ordering::Acquire) || !IsWindow(Some(hwnd)).as_bool())
                    {
                        let _ = guard.take();
                    } else {
                        crate::logger::log_info("自动切换 OSD 消息投递失败（窗口仍存活），已保留控制器");
                    }
                }
            }
        }
    }

    pub fn clear_for_generation(active_generation: u64) {
        ACTIVE_GENERATION.fetch_max(active_generation, Ordering::AcqRel);
        let guard = CONTROLLER.lock();
        if let Some(ctrl) = guard.as_ref() {
            ctrl.queue.lock().clear_stale_generation(active_generation);
        }
    }

    pub fn shutdown() {
        SHUTTING_DOWN.store(true, Ordering::Release);
        let controller = CONTROLLER.lock().take();
        if let Some(mut ctrl) = controller {
            let posted = unsafe {
                let hwnd = HWND(ctrl.hwnd as *mut std::ffi::c_void);
                PostMessageW(Some(hwnd), WM_APP_SHUTDOWN, WPARAM(0), LPARAM(0)).is_ok()
            };
            if posted {
                // 最多等待 800ms 的线程退出信号；仅在收到退出信号后 join，避免异常场景卡死主进程退出
                let (lock, cv) = &*ctrl.exit_signal;
                let mut done = lock.lock();
                if !*done {
                    let _ = cv.wait_for(&mut done, SHUTDOWN_WAIT_TIMEOUT);
                }
                if *done {
                    if let Some(handle) = ctrl.thread.take() {
                        let _ = handle.join();
                    }
                }
            }
        }
    }
}

/// 在目标显示器（默认主显示器）的中下侧展示半透明自动切换提示，不抢焦点且鼠标穿透。
pub fn show(
    title: impl Into<String>,
    detail: impl Into<String>,
    target_device_name: Option<String>,
    generation: u64,
) {
    #[cfg(windows)]
    imp::show(title.into(), detail.into(), target_device_name, generation);
    #[cfg(not(windows))]
    {
        let _ = (title.into(), detail.into(), target_device_name, generation);
    }
}

/// 切换设备或断连时推进当前代次，并立即丢弃队列中属于旧设备的待播提示。
pub fn clear_for_generation(active_generation: u64) {
    #[cfg(windows)]
    imp::clear_for_generation(active_generation);
    #[cfg(not(windows))]
    {
        let _ = active_generation;
    }
}

/// 在应用退出时安全关闭自动切换提示窗口线程（最多等待 800ms 的线程退出信号）。
pub fn shutdown() {
    #[cfg(windows)]
    imp::shutdown();
}

#[cfg(all(test, windows))]
mod tests {
    use super::imp::{
        compute_bottom_center_origin, compute_width_bounds, draw_text_line, encode_win32_text,
        AutoOsdPayload, PayloadQueue, MAX_QUEUE_LEN,
    };

    fn mk(t: &str, d: &str, generation: u64) -> AutoOsdPayload {
        AutoOsdPayload {
            title: t.into(),
            detail: d.into(),
            target_device_name: None,
            generation,
        }
    }

    #[test]
    fn positions_osd_at_bottom_center_across_primary_negative_and_mixed_dpi_monitors() {
        // 1. 主屏 1920x1040，100% 缩放，窗口 320x64
        let (x, y) = compute_bottom_center_origin(0, 0, 1920, 1040, 320, 64, 1.0);
        assert_eq!(x, 800);
        assert_eq!(y, 888);

        // 2. 右侧扩展 4K 副屏，150% 缩放
        let (x_right, y_right) = compute_bottom_center_origin(1920, 0, 5760, 2100, 480, 96, 1.5);
        assert_eq!(x_right, 1920 + (3840 - 480) / 2);
        assert_eq!(y_right, 2100 - 165 - 96);

        // 3. 左侧负坐标副屏（-2560..0），125% 缩放
        let (x_left, y_left) = compute_bottom_center_origin(-2560, 0, 0, 1440, 400, 80, 1.25);
        assert_eq!(x_left, -2560 + (2560 - 400) / 2);
        assert_eq!(y_left, 1440 - 122 - 80);

        // 4. 上方负坐标副屏（0..-2160），200% 缩放
        let (x_top, y_top) = compute_bottom_center_origin(0, -2160, 3840, 0, 640, 128, 2.0);
        assert_eq!(x_top, (3840 - 640) / 2);
        assert_eq!(y_top, -184 - 128);
    }

    #[test]
    fn width_bounds_never_exceed_narrow_work_area() {
        let (min_w, max_w) = compute_width_bounds(200, 1.5);
        assert!(min_w <= max_w);
        assert!(max_w <= 200);
    }

    #[test]
    fn payload_queue_deduplicates_adjacent_and_currently_showing() {
        let mut q = PayloadQueue::default();
        assert!(q.push(mk("A", "1", 1)));
        // 相邻完全相同去重
        assert!(!q.push(mk("A", "1", 1)));
        // 弹出 A 进入“正在展示”态，此时再提交相同的 A 也应去重
        let active = q.pop_for_generation(1).unwrap();
        assert_eq!(active.title, "A");
        assert!(!q.push(mk("A", "1", 1)));
        // 隐藏后再次提交 A 则允许展示
        q.clear_active_showing();
        assert!(q.push(mk("A", "1", 1)));
    }

    #[test]
    fn payload_queue_caps_backlog_to_max_len() {
        let mut q = PayloadQueue::default();
        for (t, d) in [("A", "1"), ("B", "2"), ("C", "3"), ("D", "4"), ("E", "5")] {
            assert!(q.push(mk(t, d, 1)));
        }
        let mut drained = Vec::new();
        while let Some(item) = q.pop_for_generation(1) {
            drained.push(item.title);
        }
        assert_eq!(drained.len(), MAX_QUEUE_LEN);
        assert_eq!(drained, vec!["B", "C", "D", "E"]);
    }

    #[test]
    fn payload_queue_drops_stale_device_generation_items() {
        let mut q = PayloadQueue::default();
        assert!(q.push(mk("旧设备1", "1", 1)));
        assert!(q.push(mk("旧设备2", "2", 1)));
        assert!(q.push(mk("新设备1", "3", 2)));

        q.clear_stale_generation(2);
        let first = q.pop_for_generation(2).unwrap();
        assert_eq!(first.title, "新设备1");
        assert!(q.pop_for_generation(2).is_none());
    }

    #[test]
    fn encode_win32_text_skips_empty_and_appends_nul_sentinel() {
        assert!(encode_win32_text("").is_none());
        assert!(encode_win32_text("\0\0").is_none());

        let (buf, valid_len) = encode_win32_text("HDR\0模式").expect("non-empty text");
        assert_eq!(valid_len, 5);
        assert_eq!(buf.len(), 6);
        assert_eq!(buf[valid_len], 0);
        assert_eq!(String::from_utf16_lossy(&buf[..valid_len]), "HDR模式");
    }

    #[test]
    fn draw_text_line_handles_empty_and_truncated_text_without_crashing() {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, ReleaseDC,
            SelectObject, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
        };

        let flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS;
        unsafe {
            let screen_dc = GetDC(None);
            assert!(!screen_dc.is_invalid());
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            assert!(!mem_dc.is_invalid());
            let bmp = CreateCompatibleBitmap(screen_dc, 120, 40);
            assert!(!bmp.is_invalid());
            let old = SelectObject(mem_dc, bmp.into());

            // 关键回归场景：空字符串与纯 NUL 不得向 DrawTextW 传入悬垂空切片指针（0x2）
            let mut r_empty = RECT {
                left: 36,
                top: 0,
                right: 46,
                bottom: 1,
            };
            draw_text_line(mem_dc, "", &mut r_empty, flags);
            draw_text_line(mem_dc, "\0", &mut r_empty, flags);

            // 正常中文与超长省略号绘制回归
            let mut r_normal = RECT {
                left: 8,
                top: 0,
                right: 112,
                bottom: 40,
            };
            draw_text_line(
                mem_dc,
                "已切换至 HDR 模式，精密控光已自动调至 高 (3) — 超长文本省略测试",
                &mut r_normal,
                flags,
            );

            SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
        }
    }
}
