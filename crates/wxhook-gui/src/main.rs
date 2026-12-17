//! wxhook 桌面程序入口。

#![windows_subsystem = "windows"]
#![allow(deprecated)]

mod app;
mod state;

use native_windows_gui as nwg;

/// 使用系统自己的 UI 消息字体（和 Windows 属性页/对话框一致，而不是写死字号）。
fn use_system_message_font() {
    use std::mem;
    use winapi::um::wingdi::CreateFontIndirectW;
    use winapi::um::winuser::{SystemParametersInfoW, NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS};

    unsafe {
        let mut metrics: NONCLIENTMETRICSW = mem::zeroed();
        metrics.cbSize = mem::size_of::<NONCLIENTMETRICSW>() as u32;
        if SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            metrics.cbSize,
            &mut metrics as *mut _ as *mut _,
            0,
        ) != 0
        {
            let handle = CreateFontIndirectW(&metrics.lfMessageFont);
            if !handle.is_null() {
                let _ = nwg::Font::set_global_default(Some(nwg::Font { handle }));
                return;
            }
        }
    }

    let mut font = nwg::Font::default();
    nwg::Font::builder()
        .family("Microsoft YaHei UI")
        .size(15)
        .build(&mut font)
        .expect("font");
    let _ = nwg::Font::set_global_default(Some(font));
}

fn main() {
    nwg::init().expect("Failed to init Native Windows GUI");
    use_system_message_font();

    let app = app::App::new();
    app.borrow().start_heartbeat();
    app.borrow_mut().start_server();
    // 启动不自动注入：由用户在界面上点击“注入”按钮触发。

    nwg::dispatch_thread_events();
    app.borrow_mut().shutdown();
}
