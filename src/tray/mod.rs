pub mod catalog;
use parking_lot::Mutex;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{RedrawWindow, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, EnumThreadWindows, GetClassNameW, GetCursorPos, GetMessageW, IsWindow,
    IsWindowVisible, KillTimer, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, SetTimer, TrackPopupMenuEx, TranslateMessage,
    CW_USEDEFAULT, MF_SEPARATOR, MF_STRING, TPM_NOANIMATION, TPM_RETURNCMD, WM_CANCELMODE,
    WM_CLOSE, WM_DESTROY, WM_INITMENUPOPUP, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_TIMER,
    WM_USER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

/// 托盘后台线程向 GPUI 线程桥接分发的强类型事件
#[derive(Debug, Clone)]
pub enum TrayEvent {
    OpenMainWindow,
    ToggleBrightnessPanel,
    RefreshMonitors,
    Quit,
    Custom(catalog::Choice),
    OpenValueSlider(crate::hotkey::AdjustParam),
}

const WM_TRAY_CALLBACK: u32 = WM_USER + 101;
const CMD_OPEN_MAIN: usize = 1001;
const CMD_TOGGLE_BRIGHTNESS: usize = 1002;
const CMD_REFRESH_MONITORS: usize = 1003;
const CMD_QUIT: usize = 1004;

static MENU_CHOICES: Mutex<Vec<catalog::Choice>> = Mutex::new(Vec::new());
static EVENT_SENDER: Mutex<Option<Sender<TrayEvent>>> = Mutex::new(None);
/// Explorer 重启后 Windows 广播的托盘重建消息 ID
static WM_TASKBAR_CREATED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

unsafe fn add_tray_icon(hwnd: HWND) {
    let icon = app_icon();
    let mut tip = [0u16; 128];
    let tip_text = "Mimonitor 工具箱";
    for (i, ch) in tip_text.encode_utf16().take(127).enumerate() {
        tip[i] = ch;
    }
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: icon,
        szTip: tip,
        ..Default::default()
    };
    let _ = Shell_NotifyIconW(NIM_ADD, &mut nid);
}

thread_local! {
    static MENU_PAINT_TIMER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MENU_PAINT_SERIAL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

unsafe fn cancel_menu_paint(hwnd: HWND) {
    let timer = MENU_PAINT_TIMER.replace(0);
    if timer != 0 {
        let _ = KillTimer(Some(hwnd), timer);
    }
}

unsafe extern "system" fn paint_visible_menu(hwnd: HWND, _: LPARAM) -> BOOL {
    let mut class_name = [0u16; 32];
    let length = GetClassNameW(hwnd, &mut class_name) as usize;
    if IsWindowVisible(hwnd).as_bool() && &class_name[..length] == w!("#32768").as_wide() {
        let _ = RedrawWindow(
            Some(hwnd), None, None, RDW_INVALIDATE | RDW_UPDATENOW | RDW_FRAME,
        );
    }
    BOOL(1)
}

/// 系统托盘管理器
pub struct SystemTrayManager {
    event_receiver: Arc<Mutex<Receiver<TrayEvent>>>,
    hwnd_raw: Arc<Mutex<Option<isize>>>,
    worker_thread: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
}

impl Default for SystemTrayManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemTrayManager {
    pub fn new() -> Self {
        let (tx, rx) = channel::<TrayEvent>();
        *EVENT_SENDER.lock() = Some(tx);
        Self {
            event_receiver: Arc::new(Mutex::new(rx)),
            hwnd_raw: Arc::new(Mutex::new(None)),
            worker_thread: Arc::new(Mutex::new(None)),
        }
    }

    /// 启动 Win32 托盘图标及后台专属消息循环（同步等待窗口就绪，防止 start/shutdown 竞态死锁）
    pub fn start(&self) {
        let mut worker_slot = self.worker_thread.lock();
        if worker_slot.is_some() {
            return;
        }
        let hwnd_holder = self.hwnd_raw.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let handle = thread::spawn(move || unsafe {
            let taskbar_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
            WM_TASKBAR_CREATED.store(taskbar_msg, std::sync::atomic::Ordering::Release);
            let class_name = w!("MimonitorTrayWindowClass");

            unsafe extern "system" fn wnd_proc(
                hwnd: HWND,
                msg: u32,
                wparam: WPARAM,
                lparam: LPARAM,
            ) -> LRESULT {
                match msg {
                    WM_TRAY_CALLBACK => {
                        let event = lparam.0 as u32;
                        if event == NIN_BALLOONUSERCLICK {
                            if let Some(ref tx) = *EVENT_SENDER.lock() {
                                let _ = tx.send(TrayEvent::OpenMainWindow);
                            }
                        } else if event == WM_LBUTTONUP {
                            if let Some(ref tx) = *EVENT_SENDER.lock() {
                                let _ = tx.send(TrayEvent::ToggleBrightnessPanel);
                            }
                        } else if event == WM_RBUTTONUP {
                            let mut pt = POINT { x: 0, y: 0 };
                            let _ = GetCursorPos(&mut pt);
                            let _ = SetForegroundWindow(hwnd);

                            if let Ok(h_menu) = CreatePopupMenu() {
                                let _ =
                                    AppendMenuW(h_menu, MF_STRING, CMD_OPEN_MAIN, w!("打开主窗口"));
                                let _ = AppendMenuW(
                                    h_menu,
                                    MF_STRING,
                                    CMD_TOGGLE_BRIGHTNESS,
                                    w!("统一亮度面板"),
                                );
                                let _ = AppendMenuW(
                                    h_menu,
                                    MF_STRING,
                                    CMD_REFRESH_MONITORS,
                                    w!("刷新显示器列表"),
                                );
                                MENU_CHOICES.lock().clear();
                                let config = crate::config::load_settings();
                                let catalog = catalog::catalog();
                                for key in &config.tray_items {
                                    if let Some(entry) =
                                        catalog.iter().find(|entry| entry.id == key)
                                    {
                                        if let Ok(submenu) = CreatePopupMenu() {
                                            if let Some(idx) = crate::hotkey::AdjustParam::ALL
                                                .iter()
                                                .position(|p| p.as_str() == entry.id)
                                            {
                                                let id = 3000 + idx;
                                                let label: Vec<u16> =
                                                    "滑杆调节…".encode_utf16().chain(Some(0)).collect();
                                                let _ = AppendMenuW(
                                                    submenu,
                                                    MF_STRING,
                                                    id,
                                                    PCWSTR(label.as_ptr()),
                                                );
                                            }
                                            for (label, choice) in &entry.choices {
                                                let mut choices = MENU_CHOICES.lock();
                                                let id = 2000 + choices.len();
                                                choices.push(choice.clone());
                                                let label: Vec<u16> =
                                                    label.encode_utf16().chain(Some(0)).collect();
                                                let _ = AppendMenuW(
                                                    submenu,
                                                    MF_STRING,
                                                    id,
                                                    PCWSTR(label.as_ptr()),
                                                );
                                            }
                                            let label: Vec<u16> =
                                                entry.label.encode_utf16().chain(Some(0)).collect();
                                            if AppendMenuW(
                                                h_menu,
                                                windows::Win32::UI::WindowsAndMessaging::MF_POPUP,
                                                submenu.0 as usize,
                                                PCWSTR(label.as_ptr()),
                                            )
                                            .is_err()
                                            {
                                                let _ = DestroyMenu(submenu);
                                            }
                                        }
                                    }
                                }
                                let _ = AppendMenuW(h_menu, MF_SEPARATOR, 0, PCWSTR::null());
                                let _ = AppendMenuW(h_menu, MF_STRING, CMD_QUIT, w!("退出"));

                                let cmd = TrackPopupMenuEx(
                                    h_menu,
                                    // Avoid the Windows menu fade path, which
                                    // can leave a blank surface until hover.
                                    (TPM_RETURNCMD | TPM_NOANIMATION).0,
                                    pt.x,
                                    pt.y,
                                    hwnd,
                                    None,
                                );
                                if IsWindow(Some(hwnd)).as_bool() {
                                    cancel_menu_paint(hwnd);
                                    // Complete notification-area menu dismissal
                                    // before a subsequent click starts another menu.
                                    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
                                }
                                let _ = DestroyMenu(h_menu);

                                if let Some(ref tx) = *EVENT_SENDER.lock() {
                                    match cmd.0 as usize {
                                        CMD_OPEN_MAIN => {
                                            let _ = tx.send(TrayEvent::OpenMainWindow);
                                        }
                                        CMD_TOGGLE_BRIGHTNESS => {
                                            let _ = tx.send(TrayEvent::ToggleBrightnessPanel);
                                        }
                                        CMD_REFRESH_MONITORS => {
                                            let _ = tx.send(TrayEvent::RefreshMonitors);
                                        }
                                        CMD_QUIT => {
                                            let _ = tx.send(TrayEvent::Quit);
                                        }
                                        id @ 3000..3010 => {
                                            let idx = id - 3000;
                                            if let Some(&param) = crate::hotkey::AdjustParam::ALL.get(idx) {
                                                let _ = tx.send(TrayEvent::OpenValueSlider(param));
                                            }
                                        }
                                        id if id >= 2000 => {
                                            if let Some(choice) =
                                                MENU_CHOICES.lock().get(id - 2000).cloned()
                                            {
                                                let _ = tx.send(TrayEvent::Custom(choice));
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        LRESULT(0)
                    }
                    WM_INITMENUPOPUP => {
                        // Native submenus may validate their first paint before
                        // their surface is ready. Defer one repaint past menu
                        // initialization; this also covers each newly opened submenu.
                        cancel_menu_paint(hwnd);
                        // KillTimer leaves already queued WM_TIMER messages in
                        // the queue. A new ID prevents an old popup's message
                        // from canceling a newly opened popup's repaint.
                        let timer = MENU_PAINT_SERIAL.get().wrapping_add(1).max(1);
                        MENU_PAINT_SERIAL.set(timer);
                        MENU_PAINT_TIMER.set(SetTimer(Some(hwnd), timer, 250, None));
                        DefWindowProcW(hwnd, msg, wparam, lparam)
                    }
                    WM_TIMER if wparam.0 != 0 && wparam.0 == MENU_PAINT_TIMER.get() => {
                        cancel_menu_paint(hwnd);
                        let _ = EnumThreadWindows(
                            windows::Win32::System::Threading::GetCurrentThreadId(),
                            Some(paint_visible_menu),
                            LPARAM(0),
                        );
                        LRESULT(0)
                    }
                    WM_CLOSE => {
                        let mut nid = NOTIFYICONDATAW {
                            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                            hWnd: hwnd,
                            uID: 1,
                            ..Default::default()
                        };
                        let _ = Shell_NotifyIconW(NIM_DELETE, &mut nid);
                        let _ = DestroyWindow(hwnd);
                        LRESULT(0)
                    }
                    WM_DESTROY => {
                        cancel_menu_paint(hwnd);
                        PostQuitMessage(0);
                        LRESULT(0)
                    }
                    _ => {
                        let taskbar_msg = WM_TASKBAR_CREATED.load(std::sync::atomic::Ordering::Acquire);
                        if taskbar_msg != 0 && msg == taskbar_msg {
                            // Explorer 重启后重新注册系统托盘图标，避免常驻进程失去交互入口
                            add_tray_icon(hwnd);
                            return LRESULT(0);
                        }
                        DefWindowProcW(hwnd, msg, wparam, lparam)
                    }
                }
            }

            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassW(&wc);

            let hwnd_res = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name,
                w!("MimonitorTrayWindow"),
                WS_OVERLAPPED,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                None,
                None,
                None,
                None,
            );

            let hwnd = match hwnd_res {
                Ok(h) => h,
                Err(_) => {
                    let _ = ready_tx.send(());
                    return;
                }
            };

            // 初始化托盘图标
            add_tray_icon(hwnd);
            *hwnd_holder.lock() = Some(hwnd.0 as isize);
            let _ = ready_tx.send(());

            // 保持 Win32 消息循环（GetMessageW 返回 0 表示 WM_QUIT，-1 表示出错，均必须退出防死循环）
            let mut msg = std::mem::zeroed();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            // 退出清理（WM_CLOSE 已销毁句柄，仅在仍有效时兜底清理避免双重 DestroyWindow）
            *hwnd_holder.lock() = None;
            let mut nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &mut nid);
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = DestroyWindow(hwnd);
            }
        });

        *worker_slot = Some(handle);
        drop(worker_slot);
        let _ = ready_rx.recv_timeout(std::time::Duration::from_secs(3));
    }

    /// 关闭托盘管理器，先取消模态菜单再发送 WM_CLOSE 并等待线程有界退出
    pub fn shutdown(&self) {
        let raw_opt = self.hwnd_raw.lock().take();
        if let Some(raw) = raw_opt {
            unsafe {
                let hwnd = HWND(raw as *mut _);
                let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.worker_thread.lock().take() {
            let _ = h.join();
        }
    }

    /// Submit a native notification from the resident, without launching GPUI.
    pub fn show_warning(&self, title: &str, message: &str) -> bool {
        // 取出句柄后立即释放锁，避免持锁期间发起同步跨进程 Shell_NotifyIconW RPC
        let Some(raw) = *self.hwnd_raw.lock() else {
            return false;
        };
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: HWND(raw as *mut _),
            uID: 1,
            uFlags: NIF_INFO,
            dwInfoFlags: NIIF_WARNING,
            ..Default::default()
        };
        copy_notification_text(&mut nid.szInfoTitle, title);
        copy_notification_text(&mut nid.szInfo, message);
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut nid).as_bool() }
    }

    /// UI 线程非阻塞提取托盘消息
    pub fn try_recv_event(&self) -> Option<TrayEvent> {
        let rx = self.event_receiver.lock();
        rx.try_recv().ok()
    }

    /// The UI process uses the same dispatcher without creating a second tray.
    pub fn dispatch(&self, event: TrayEvent) {
        if let Some(sender) = EVENT_SENDER.lock().as_ref() {
            let _ = sender.send(event);
        }
    }
}

fn copy_notification_text(buffer: &mut [u16], text: &str) {
    buffer.fill(0);
    let mut length = 0;
    for ch in text.chars().take_while(|&ch| ch != '\0') {
        let mut units = [0u16; 2];
        let encoded = ch.encode_utf16(&mut units);
        if length + encoded.len() >= buffer.len() {
            break;
        }
        buffer[length..length + encoded.len()].copy_from_slice(encoded);
        length += encoded.len();
    }
}

impl Drop for SystemTrayManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Use the same embedded icon for Explorer, taskbar, windows and tray.
fn app_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    unsafe {
        let module =
            windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();
        LoadIconW(Some(module.into()), PCWSTR(1usize as *const u16)).unwrap_or_default()
    }
}

pub fn set_window_icon(hwnd: HWND) {
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_SETICON};
        let icon = app_icon();
        if icon.is_invalid() {
            return;
        }
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(0)),
            Some(LPARAM(icon.0 as isize)),
        );
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(1)),
            Some(LPARAM(icon.0 as isize)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_text_preserves_unicode_and_terminator() {
        let mut buffer = [0u16; 5];
        copy_notification_text(&mut buffer, "中文😀末尾");
        assert_eq!(String::from_utf16(&buffer[..4]).unwrap(), "中文😀");
        assert_eq!(buffer[4], 0);
        copy_notification_text(&mut buffer, "中😀😀");
        assert_eq!(String::from_utf16(&buffer[..3]).unwrap(), "中😀");
        assert_eq!(&buffer[3..], &[0, 0]);
    }

    #[test]
    #[ignore = "requires Windows notification area and displays one test notification"]
    fn native_warning_is_submitted_and_click_opens_main_window() {
        use std::time::{Duration, Instant};
        let tray = SystemTrayManager::new();
        tray.start();
        let deadline = Instant::now() + Duration::from_secs(5);
        while tray.hwnd_raw.lock().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(tray.show_warning("Mimonitor 通知测试", "ADB 重连告警通知验证。"));
        let raw = tray.hwnd_raw.lock().unwrap();
        unsafe {
            PostMessageW(Some(HWND(raw as *mut _)), WM_TRAY_CALLBACK,
                WPARAM(1), LPARAM(NIN_BALLOONUSERCLICK as isize)).unwrap();
        }
        loop {
            if matches!(tray.try_recv_event(), Some(TrayEvent::OpenMainWindow)) {
                break;
            }
            assert!(Instant::now() < deadline, "notification click was not dispatched");
            thread::sleep(Duration::from_millis(10));
        }
        tray.shutdown();
    }
}
