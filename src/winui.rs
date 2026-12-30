//! Win32 UI: 左下角常驻弹窗(--popup 模式) + 托盘 + 通用工具
//! 弹窗: 无边框/置顶/点×退出, 定时自校正到任务栏上方 12px(DPI 无关算法)
#![cfg(windows)]

use winapi::shared::minwindef::{FALSE, LOWORD, LPARAM, LRESULT, UINT, WPARAM};
use winapi::shared::windef::{COLORREF, HDC, HWND, POINT, RECT};
use winapi::um::errhandlingapi::GetLastError;
use winapi::um::libloaderapi::GetModuleHandleW;
use winapi::um::shellapi::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW,
};
use winapi::um::synchapi::CreateMutexW;
use winapi::um::wingdi::*;
use winapi::um::winuser::*;

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn bootdiag(line: &str) {
    let base = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let _ = std::fs::create_dir_all(base.join("logs"));
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(base.join("logs").join("boot.log"))
    {
        use std::io::Write;
        let _ = writeln!(
            f,
            "[{}] {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            line
        );
    }
}

pub fn message_box(text: &str) {
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            to_wide(text).as_ptr(),
            to_wide("提示").as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

pub fn dpi_scale() -> f32 {
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        let dpi = GetDeviceCaps(dc, LOGPIXELSX);
        ReleaseDC(std::ptr::null_mut(), dc);
        if dpi > 0 {
            dpi as f32 / 96.0
        } else {
            1.0
        }
    }
}

/// 任务栏顶边(物理像素)
fn taskbar_top() -> i32 {
    unsafe {
        let h = FindWindowW(to_wide("Shell_TrayWnd").as_ptr(), std::ptr::null_mut());
        if !h.is_null() {
            let mut r = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(h, &mut r) != 0 && r.top > 0 {
                return r.top;
            }
        }
        GetSystemMetrics(SM_CYSCREEN) - 48
    }
}

// ---------------------------------------------------------------- 弹窗
const WIN_W: i32 = 420;
const WIN_H: i32 = 200;
const ID_CLOSE: usize = 1;
const TIMER_REPOS: usize = 1;

struct PopupText {
    title: String,
    text: String,
}
static mut POPUP_TEXT: Option<PopupText> = None;

unsafe fn draw_text_dtf(
    dc: HDC,
    s: *const u16,
    rect: &mut RECT,
    color: COLORREF,
    height: i32,
    bold: bool,
    flags: UINT,
) {
    SetTextColor(dc, color);
    SetBkMode(dc, TRANSPARENT as i32);
    let hfont = CreateFontW(
        -(height as i32),
        0,
        0,
        0,
        if bold { FW_BOLD } else { FW_NORMAL },
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        DEFAULT_PITCH,
        to_wide("Microsoft YaHei").as_ptr(),
    );
    let old = SelectObject(dc, hfont as *mut _);
    DrawTextW(dc, s, -1, rect, flags);
    SelectObject(dc, old);
    DeleteObject(hfont as *mut _);
}

unsafe fn paint_popup(hwnd: HWND, text: &PopupText) {
    let mut ps = std::mem::zeroed();
    let dc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    GetClientRect(hwnd, &mut rc);
    // 黑底: PatBlt BLACKNESS 直接置黑(不依赖画刷/笔, 绝不出错)
    PatBlt(dc, 0, 0, rc.right, rc.bottom, BLACKNESS);
    // 卡片边框 #324160: 直接画 4 条边线(不经过任何画刷, 不可能填充内部)
    let pen = CreatePen(PS_SOLID as i32, 1, RGB(0x32, 0x41, 0x60));
    let old_pen = SelectObject(dc, pen as *mut _);
    MoveToEx(dc, 0, rc.bottom - 1, std::ptr::null_mut());
    LineTo(dc, 0, 0); // 左
    LineTo(dc, rc.right - 1, 0); // 上
    LineTo(dc, rc.right - 1, rc.bottom - 1); // 右
    LineTo(dc, 0, rc.bottom - 1); // 下
    SelectObject(dc, old_pen);
    DeleteObject(pen as *mut _);
    // ×  #8b96ab
    let s = dpi_scale();
    let x_rect = RECT {
        left: rc.right - (34.0 * s) as i32,
        top: (6.0 * s) as i32,
        right: rc.right - (10.0 * s) as i32,
        bottom: (30.0 * s) as i32,
    };
    draw_text_dtf(
        dc,
        to_wide("×").as_ptr(),
        &mut (x_rect.clone()),
        RGB(0x8b, 0x96, 0xab),
        (22.0 * s) as i32,
        false,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    // 标题 #ffb300 (琥珀金, 高饱和)
    let mut t_rect = RECT {
        left: (20.0 * s) as i32,
        top: (14.0 * s) as i32,
        right: x_rect.left - 1,
        bottom: (46.0 * s) as i32,
    };
    draw_text_dtf(
        dc,
        to_wide(&text.title).as_ptr(),
        &mut t_rect,
        RGB(0xff, 0xb3, 0x00),
        (17.0 * s) as i32,
        true,
        DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    // 正文 #f2f6fc (近白, 提高对比)
    let mut b_rect = RECT {
        left: (20.0 * s) as i32,
        top: (46.0 * s) as i32,
        right: rc.right - (16.0 * s) as i32,
        bottom: rc.bottom - (10.0 * s) as i32,
    };
    let body = text.text.replace('\n', "\r\n");
    draw_text_dtf(
        dc,
        to_wide(&body).as_ptr(),
        &mut b_rect,
        RGB(0xf2, 0xf6, 0xfc),
        (14.0 * s) as i32,
        false,
        DT_LEFT | DT_WORDBREAK,
    );
    EndPaint(hwnd, &ps);
}

unsafe fn reposition(hwnd: HWND) {
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if GetWindowRect(hwnd, &mut r) == 0 {
        return;
    }
    let want_bottom = taskbar_top() - 12;
    let want_y = std::cmp::max(8, want_bottom - (r.bottom - r.top));
    if r.top != want_y || r.left != 24 {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            24,
            want_y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

pub unsafe extern "system" fn popup_proc(hwnd: HWND, msg: UINT, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let text_ptr = &*(&raw const POPUP_TEXT);
            if let Some(t) = text_ptr.as_ref() {
                paint_popup(hwnd, t);
            } else {
                let mut ps = std::mem::zeroed();
                BeginPaint(hwnd, &mut ps);
                EndPaint(hwnd, &ps);
            }
            0
        }
        WM_TIMER => {
            reposition(hwnd);
            0
        }
        WM_LBUTTONDOWN => {
            let x = LOWORD(lp as u32) as i32;
            let y = (lp >> 16) as u16 as i32;
            let s = dpi_scale();
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetClientRect(hwnd, &mut rc);
            // × 热区
            if x >= rc.right - (34.0 * s) as i32
                && x <= rc.right - (10.0 * s) as i32
                && y >= (6.0 * s) as i32
                && y <= (30.0 * s) as i32
            {
                PostQuitMessage(0);
            }
            0
        }
        WM_RBUTTONDOWN => 0,
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// --popup 模式: 只建一个弹窗窗口, 消息循环结束即退出进程
pub fn run_popup(title: &str, text: &str) {
    unsafe {
        bootdiag(&format!(
            "popup mode enter, title={}B text={}B",
            title.len(),
            text.len()
        ));
        // 物理像素坐标系(自校正以同坐标系实测, 不受 DPI 换算影响)
        SetProcessDPIAware();
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls_name = to_wide("AutoDLPopup");
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(popup_proc);
        wc.hInstance = hinst;
        wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
        wc.hbrBackground = CreateSolidBrush(RGB(0x00, 0x00, 0x00)); // 黑底
        wc.lpszClassName = cls_name.as_ptr();
        let cls_ok = RegisterClassW(&wc);
        bootdiag(&format!("RegisterClassW atom={}", cls_ok));

        POPUP_TEXT = Some(PopupText {
            title: title.to_string(),
            text: text.to_string(),
        });
        let s = dpi_scale();
        let w = (WIN_W as f32 * s) as i32;
        let h = (WIN_H as f32 * s) as i32;
        let y = std::cmp::max(8, taskbar_top() - 12 - h);
        let hwnd = (0..5).find_map(|attempt| {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                cls_name.as_ptr(),
                to_wide("autodl-grab-popup").as_ptr(),
                WS_POPUP,
                24,
                y,
                w,
                h,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            );
            if hwnd.is_null() {
                bootdiag(&format!(
                    "CreateWindowExW attempt={} FAILED gle={}",
                    attempt,
                    GetLastError()
                ));
                std::thread::sleep(std::time::Duration::from_millis(300));
                None
            } else {
                Some(hwnd)
            }
        });
        let hwnd = match hwnd {
            Some(h) => h,
            None => {
                bootdiag("popup: create window finally failed, exit");
                return;
            }
        };
        bootdiag("popup window created");
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        SetTimer(hwnd, TIMER_REPOS, 500, None);
        let mut msg: MSG = std::mem::zeroed();
        loop {
            let r = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
            if r <= 0 {
                bootdiag(&format!(
                    "popup message loop ended, GetMessage={} gle={}",
                    r,
                    GetLastError()
                ));
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        std::process::exit(0);
    }
}

// ---------------------------------------------------------------- 托盘
const TRAY_MSG: u32 = WM_APP + 7;
const ID_TRAY_OPEN: u32 = 3001;
const ID_TRAY_QUIT: u32 = 3002;

/// 主窗口句柄(由 run_ui_window 创建后写入; 0=回退浏览器模式)
pub static MAIN_HWND: std::sync::Mutex<isize> = std::sync::Mutex::new(0);

/// 唤起主界面窗口; 没有窗口(WebView2 回退)时打开浏览器
pub fn show_main_window() {
    let h = *MAIN_HWND.lock().unwrap();
    if h == 0 {
        open_ui();
        return;
    }
    unsafe {
        ShowWindow(h as HWND, SW_SHOW);
        if IsIconic(h as HWND) != 0 {
            ShowWindow(h as HWND, SW_RESTORE);
        }
        SetForegroundWindow(h as HWND);
    }
}

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: UINT, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == TRAY_MSG {
        let ev = (lp & 0xffff) as u32;
        if ev == WM_LBUTTONUP {
            show_main_window();
            return 0;
        }
        if ev == WM_RBUTTONUP {
            let menu = CreatePopupMenu();
            AppendMenuW(
                menu,
                MF_STRING,
                ID_TRAY_OPEN as usize,
                to_wide("打开界面").as_ptr(),
            );
            AppendMenuW(
                menu,
                MF_STRING,
                ID_TRAY_QUIT as usize,
                to_wide("退出").as_ptr(),
            );
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                std::ptr::null_mut(),
            ) as u32;
            DestroyMenu(menu);
            if cmd == ID_TRAY_QUIT {
                PostQuitMessage(0);
            }
            if cmd == ID_TRAY_OPEN {
                show_main_window();
            }
            return 0;
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

pub static OPEN_URL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub fn open_ui() {
    let url = OPEN_URL.lock().unwrap().clone();
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            to_wide("open").as_ptr(),
            to_wide(&url).as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// 建托盘图标(内部仅注册+添加图标, 不开消息循环)
unsafe fn tray_setup(base: &std::path::Path) -> NOTIFYICONDATAW {
    let hinst = GetModuleHandleW(std::ptr::null());
    let cls_name = to_wide("AutoDLGuardTray");
    let mut wc: WNDCLASSW = std::mem::zeroed();
    wc.lpfnWndProc = Some(tray_proc);
    wc.hInstance = hinst;
    wc.lpszClassName = cls_name.as_ptr();
    RegisterClassW(&wc);
    let hwnd = CreateWindowExW(
        0,
        cls_name.as_ptr(),
        to_wide("AutoDLGuardRust").as_ptr(),
        0,
        0,
        0,
        0,
        0,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        hinst,
        std::ptr::null_mut(),
    );

    // 图标: 优先 exe 旁的 autodl.ico, 缺失则从嵌入资源落盘再加载(exe 自包含)
    let icon_path = base.join("autodl.ico");
    if !icon_path.exists() {
        let bytes = include_bytes!("../assets/autodl.ico");
        let _ = std::fs::write(&icon_path, bytes);
    }
    let icon = LoadImageW(
        std::ptr::null_mut(),
        to_wide(icon_path.to_str().unwrap_or("")).as_ptr(),
        IMAGE_ICON,
        0,
        0,
        LR_DEFAULTSIZE | LR_LOADFROMFILE,
    );
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.uID = 1;
    nid.hWnd = hwnd;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = TRAY_MSG;
    if !icon.is_null() {
        nid.hIcon = icon as *mut _;
    } else {
        nid.hIcon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
    }
    let tip = to_wide("AutoDL 抢卡守护台");
    for (i, c) in tip.iter().take(127).enumerate() {
        nid.szTip[i] = *c;
    }
    Shell_NotifyIconW(NIM_ADD, &mut nid);
    nid
}

/// 托盘在独立线程运行(主线程跑 WebView2 事件循环), 退出 -> 整个进程退出
pub fn start_tray(base: &std::path::Path) {
    let base = base.to_path_buf();
    std::thread::spawn(move || unsafe {
        let mut nid = tray_setup(&base);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Shell_NotifyIconW(NIM_DELETE, &mut nid);
        std::process::exit(0);
    });
}

/// 回退模式: 主线程托盘 + 自动开浏览器(WebView2 不可用时)
pub fn run_tray_loop(base: &std::path::Path) {
    unsafe {
        let mut nid = tray_setup(base);
        open_ui();
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Shell_NotifyIconW(NIM_DELETE, &mut nid);
        std::process::exit(0);
    }
}

// ---------------------------------------------------------------- 主窗口(WebView2)
/// 原生应用窗口: tao 窗口 + WebView2 渲染界面 HTML(地址为本地服务)。
/// 返回 false 表示 WebView2 不可用(回退浏览器+托盘)。点 × 隐藏到托盘, 不退出。
pub fn run_ui_window(base: &std::path::Path, url: &str) -> bool {
    use tao::dpi::LogicalSize;
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoop};
    use tao::platform::windows::WindowExtWindows;
    use tao::window::WindowBuilder;
    use wry::WebViewBuilder;

    let el = EventLoop::new();
    let win = WindowBuilder::new()
        .with_title("AutoDL 算力守护台")
        .with_inner_size(LogicalSize::new(1340.0f64, 860.0f64))
        .with_min_inner_size(LogicalSize::new(920.0f64, 620.0f64))
        .build(&el)
        .expect("创建主窗口失败");
    let webview = match WebViewBuilder::new().with_url(url).build(&win) {
        Ok(w) => w,
        Err(e) => {
            bootdiag(&format!("WebView2 创建失败, 回退浏览器: {}", e));
            return false;
        }
    };
    let hwnd = win.hwnd();
    *MAIN_HWND.lock().unwrap() = hwnd;

    // 标题栏图标(与 exe 资源一致)
    unsafe {
        let icon_path = base.join("autodl.ico");
        if !icon_path.exists() {
            let _ = std::fs::write(&icon_path, include_bytes!("../assets/autodl.ico"));
        }
        let hicon = LoadImageW(
            std::ptr::null_mut(),
            to_wide(icon_path.to_str().unwrap_or("")).as_ptr(),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_LOADFROMFILE,
        );
        if !hicon.is_null() {
            SendMessageW(
                hwnd as HWND,
                WM_SETICON,
                ICON_BIG as WPARAM,
                hicon as LPARAM,
            );
            SendMessageW(
                hwnd as HWND,
                WM_SETICON,
                ICON_SMALL as WPARAM,
                hicon as LPARAM,
            );
        }
    }
    bootdiag("main window + webview2 created");

    el.run(move |event, _, control| {
        *control = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                win.set_visible(false); // 关闭 = 隐藏到托盘
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(_),
                ..
            } => {
                let w = win.inner_size();
                let _ = webview.set_bounds(wry::Rect {
                    position: tao::dpi::LogicalPosition::new(0, 0).into(),
                    size: tao::dpi::LogicalSize::new(
                        w.width as f64 / win.scale_factor(),
                        w.height as f64 / win.scale_factor(),
                    )
                    .into(),
                });
            }
            _ => {}
        }
    });
    true // run 永不返回
}

// ---------------------------------------------------------------- 单实例
pub fn single_instance_check() -> bool {
    // 返回 true 表示已有实例在运行
    unsafe {
        let m = CreateMutexW(
            std::ptr::null_mut(),
            FALSE,
            to_wide("AutoDLGuardRustSingle").as_ptr(),
        );
        GetLastError() == 183 // ERROR_ALREADY_EXISTS
    }
}
