//! AutoDL 抢卡守护台 —— Rust 版入口
//! 模式:
//!   AutoDLGuardRust.exe              主程序(HTTP 服务 + 后台线程 + 托盘)
//!   AutoDLGuardRust.exe --popup <title> <text>   独立弹窗进程
//! 环境变量 PORT 可覆盖默认端口 8765; AUTO_GUARD_TEST=1 时跳过抢机/看护线程(测试用)
#![windows_subsystem = "windows"]
#![recursion_limit = "512"]

mod api;
mod httpd;
mod loops;
mod ssh;
mod state;
mod winui;

use serde_json::Value;
use std::sync::{mpsc, Arc};

fn bootlog(line: &str) {
    let base = state::base_dir();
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let is_popup = args.get(1).is_some_and(|arg| arg == "--popup");
    bootlog(&format!(
        "main enter, argc={}, popup={}",
        args.len(),
        is_popup
    ));
    // --popup 模式: 独立弹窗进程, 不初始化任何服务
    if is_popup {
        winui::run_popup(
            args.get(2).map(|s| s.as_str()).unwrap_or_default(),
            args.get(3).map(|s| s.as_str()).unwrap_or_default(),
        );
        return;
    }

    // 单实例
    if winui::single_instance_check() {
        bootlog("single_instance=EXISTS, exit");
        winui::message_box(
            "AutoDL 抢卡守护台(Rust 版)已在运行。\n请从右下角托盘图标打开界面, 不要重复启动。",
        );
        return;
    }
    bootlog("single_instance=OK, continue");

    let base = state::base_dir();
    let ctx = Arc::new(state::Ctx::new(base.clone()));
    let sess = Arc::new(api::Sessions::new());
    let config = match api::load_config(&base) {
        Ok(config) => config,
        Err(_) => {
            winui::message_box("无法读取或加密 config.json。请检查目录写入权限和 Windows 用户身份，旧文件可能仍含明文密码。");
            None
        }
    };
    let cfg = Arc::new(config.unwrap_or_default());
    let test_mode = (std::env::var("AUTO_GUARD_TEST")
        .map(|v| v == "1")
        .unwrap_or(false))
        || base.join("test_mode.txt").exists();

    // 后台线程(refresher/market/images/wallet/grabber/watchdog); 未配置账号时保持待命直至用户在界面登录
    httpd::start_background(ctx.clone(), sess.clone(), cfg.clone(), test_mode);

    // HTTP 服务线程
    let port = httpd::port();
    {
        let (ctx, sess, cfg) = (ctx.clone(), sess.clone(), cfg.clone());
        std::thread::spawn(move || {
            httpd::serve(ctx, sess, cfg, port);
        });
    }
    std::thread::sleep(std::time::Duration::from_millis(500));

    // 抢到提醒 watcher: NOTIFY -> 独立弹窗子进程
    let (tx, rx) = mpsc::channel::<Value>();
    *state::NOTIFY_TX.lock().unwrap() = Some(tx);
    std::thread::spawn(move || {
        for n in rx {
            let title = n
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            let text = n
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            let exe = std::env::current_exe().unwrap_or_default();
            let _ = std::process::Command::new(exe)
                .arg("--popup")
                .arg(&title)
                .arg(&text)
                .spawn();
        }
    });

    // 主线程: 原生应用窗口(WebView2 渲染界面); 托盘在独立线程
    *winui::OPEN_URL.lock().unwrap() = format!("http://127.0.0.1:{}", port);
    winui::start_tray(&base);
    if !winui::run_ui_window(&base, &format!("http://127.0.0.1:{}", port)) {
        // WebView2 不可用: 回退浏览器 + 主线程托盘
        winui::run_tray_loop(&base);
    }
}
