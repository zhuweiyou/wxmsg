//! wxhook 桌面程序入口。

#![windows_subsystem = "windows"]
#![allow(deprecated)]

mod app;
mod state;

use native_windows_gui as nwg;

fn main() {
    nwg::init().expect("Failed to init Native Windows GUI");
    let mut font = nwg::Font::default();
    nwg::Font::builder()
        .family("Microsoft YaHei UI")
        .size(15)
        .build(&mut font)
        .expect("font");
    let _ = nwg::Font::set_global_default(Some(font));

    let app = app::App::new();
    app.borrow().start_heartbeat();
    app.borrow_mut().start_server();
    // 启动不自动注入：由用户在界面上点击“注入”按钮触发。

    nwg::dispatch_thread_events();
    app.borrow_mut().shutdown();
}
