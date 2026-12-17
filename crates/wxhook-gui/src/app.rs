//! wxhook GUI 的主窗口、原生控件与事件处理。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use native_windows_gui as nwg;
use wxhook::backend;
use wxhook::config::{self, AppConfig};
use wxhook::inject;

use crate::state::*;

#[derive(Default)]
pub struct App {
    window: nwg::Window,
    tabs: nwg::TabsContainer,
    tab_overview: nwg::Tab,
    tab_messages: nwg::Tab,
    tab_inject: nwg::Tab,
    tab_callbacks: nwg::Tab,
    tab_service: nwg::Tab,
    tab_log: nwg::Tab,

    top_status: nwg::Label,
    notice_label: nwg::Label,
    overview_text: nwg::Label,
    lbl_dll: nwg::Label,
    lbl_weixin: nwg::Label,
    lbl_inject_port: nwg::Label,
    lbl_callbacks_help: nwg::Label,
    lbl_host: nwg::Label,
    lbl_port: nwg::Label,
    lbl_token: nwg::Label,

    btn_start: nwg::Button,
    btn_stop: nwg::Button,
    btn_inject: nwg::Button,
    btn_unload: nwg::Button,
    btn_clear_messages: nwg::Button,

    messages_view: nwg::ListView,

    inject_dll: nwg::TextInput,
    inject_weixin: nwg::TextInput,
    inject_port: nwg::TextInput,
    chk_decrypt_img: nwg::CheckBox,
    chk_auto_login: nwg::CheckBox,
    chk_resend: nwg::CheckBox,
    chk_http_mode: nwg::CheckBox,
    chk_group_member_event: nwg::CheckBox,
    chk_revoke_msg_event: nwg::CheckBox,
    chk_hook_silk: nwg::CheckBox,
    chk_handle_quoted_msg: nwg::CheckBox,
    btn_save_inject: nwg::Button,
    btn_save_inject_and_inject: nwg::Button,

    callbacks_text: nwg::TextBox,
    btn_save_callbacks: nwg::Button,

    host_input: nwg::TextInput,
    port_input: nwg::TextInput,
    token_input: nwg::TextInput,
    btn_save_service: nwg::Button,

    log_box: nwg::TextBox,
    btn_clear_log: nwg::Button,

    timer: nwg::Timer,
    data: Arc<Mutex<Data>>,
}

fn set_check(cb: &nwg::CheckBox, value: bool) {
    cb.set_check_state(if value {
        nwg::CheckBoxState::Checked
    } else {
        nwg::CheckBoxState::Unchecked
    });
}

fn is_checked(cb: &nwg::CheckBox) -> bool {
    cb.check_state() == nwg::CheckBoxState::Checked
}

impl App {
    pub fn new() -> Rc<RefCell<App>> {
        let mut app = App::default();

        let config_path = config::default_path();
        let mut initial_log = String::new();
        let cfg = match AppConfig::load(&config_path) {
            Ok(cfg) => cfg,
            Err(error) => {
                initial_log.push_str(&format!("[配置] {error}\n"));
                AppConfig::default()
            }
        };
        {
            let mut data = app.data.lock().unwrap_or_else(|e| e.into_inner());
            data.config_path = config_path.clone();
            data.config = cfg.clone();
            data.log = initial_log;
            data.probe_port
                .store(cfg.inject.port as usize, Ordering::Relaxed);
        }

        nwg::Window::builder()
            .size((1120, 760))
            .position((200, 120))
            .center(true)
            .title("wxhook")
            .build(&mut app.window)
            .expect("build window");

        nwg::Label::builder()
            .parent(&app.window)
            .position((16, 12))
            .size((80, 24))
            .text("wxhook")
            .build(&mut app.notice_label)
            .expect("label");
        nwg::Label::builder()
            .parent(&app.window)
            .position((16, 38))
            .size((1080, 22))
            .text("")
            .build(&mut app.top_status)
            .expect("label");

        nwg::TabsContainer::builder()
            .parent(&app.window)
            .position((16, 66))
            .size((1088, 660))
            .build(&mut app.tabs)
            .expect("tabs");
        for (tab, text) in [
            (&mut app.tab_overview, "概览"),
            (&mut app.tab_messages, "消息"),
            (&mut app.tab_inject, "注入参数"),
            (&mut app.tab_callbacks, "消息回调"),
            (&mut app.tab_service, "服务配置"),
            (&mut app.tab_log, "运行日志"),
        ] {
            nwg::Tab::builder()
                .text(text)
                .parent(&app.tabs)
                .build(tab)
                .expect("tab");
        }

        // ---------------- 概览 ----------------
        nwg::Label::builder()
            .parent(&app.tab_overview)
            .position((20, 20))
            .size((1020, 150))
            .text("")
            .build(&mut app.overview_text)
            .expect("label");
        for (btn, text, x) in [
            (&mut app.btn_start, "启动服务", 20),
            (&mut app.btn_stop, "停止服务", 140),
            (&mut app.btn_inject, "注入", 260),
            (&mut app.btn_unload, "卸载", 380),
            (&mut app.btn_clear_messages, "清空消息", 500),
        ] {
            nwg::Button::builder()
                .parent(&app.tab_overview)
                .position((x, 190))
                .size((110, 32))
                .text(text)
                .build(btn)
                .expect("button");
        }

        // ---------------- 消息 ----------------
        nwg::ListView::builder()
            .parent(&app.tab_messages)
            .position((12, 12))
            .size((1040, 540))
            .list_style(nwg::ListViewStyle::Detailed)
            .ex_flags(nwg::ListViewExFlags::FULL_ROW_SELECT | nwg::ListViewExFlags::GRID)
            .item_count(0)
            .build(&mut app.messages_view)
            .expect("listview");
        app.messages_view.set_headers_enabled(true);
        app.messages_view.insert_column("时间");
        app.messages_view.insert_column("事件");
        app.messages_view.insert_column("来源");
        app.messages_view.insert_column("发送者");
        app.messages_view.insert_column("类型");
        app.messages_view.insert_column("内容");
        app.messages_view.set_column_width(0, 130);
        app.messages_view.set_column_width(1, 90);
        app.messages_view.set_column_width(2, 120);
        app.messages_view.set_column_width(3, 100);
        app.messages_view.set_column_width(4, 60);
        app.messages_view.set_column_width(5, 490);

        // ---------------- 注入参数 ----------------
        nwg::Label::builder()
            .parent(&app.tab_inject)
            .position((20, 20))
            .size((120, 22))
            .text("Hook DLL")
            .build(&mut app.lbl_dll)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_inject)
            .position((20, 44))
            .size((360, 26))
            .text(&cfg.inject.dll)
            .build(&mut app.inject_dll)
            .expect("inject_dll");
        nwg::Label::builder()
            .parent(&app.tab_inject)
            .position((20, 80))
            .size((160, 22))
            .text("Weixin.exe 路径")
            .build(&mut app.lbl_weixin)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_inject)
            .position((20, 104))
            .size((760, 26))
            .text(&cfg.inject.weixin_path)
            .build(&mut app.inject_weixin)
            .expect("inject_weixin");
        nwg::Label::builder()
            .parent(&app.tab_inject)
            .position((800, 80))
            .size((120, 22))
            .text("Hook HTTP 端口")
            .build(&mut app.lbl_inject_port)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_inject)
            .position((800, 104))
            .size((150, 26))
            .text(&cfg.inject.port.to_string())
            .build(&mut app.inject_port)
            .expect("inject_port");
        let y = 150;
        for (cb, text, x) in [
            (&mut app.chk_decrypt_img, "decrypt_img", 20),
            (&mut app.chk_auto_login, "auto_login", 200),
            (&mut app.chk_resend, "resend", 380),
            (&mut app.chk_http_mode, "http_mode", 560),
            (&mut app.chk_group_member_event, "group_member_event", 740),
            (&mut app.chk_revoke_msg_event, "revoke_msg_event", 920),
        ] {
            nwg::CheckBox::builder()
                .parent(&app.tab_inject)
                .position((x, y))
                .size((170, 24))
                .text(text)
                .build(cb)
                .expect("checkbox");
        }
        nwg::CheckBox::builder()
            .parent(&app.tab_inject)
            .position((20, 184))
            .size((170, 24))
            .text("hook_silk")
            .build(&mut app.chk_hook_silk)
            .expect("checkbox");
        nwg::CheckBox::builder()
            .parent(&app.tab_inject)
            .position((200, 184))
            .size((170, 24))
            .text("handle_quoted_msg")
            .build(&mut app.chk_handle_quoted_msg)
            .expect("checkbox");
        nwg::Button::builder()
            .parent(&app.tab_inject)
            .position((20, 230))
            .size((110, 32))
            .text("保存配置")
            .build(&mut app.btn_save_inject)
            .expect("button");
        nwg::Button::builder()
            .parent(&app.tab_inject)
            .position((140, 230))
            .size((140, 32))
            .text("保存并注入")
            .build(&mut app.btn_save_inject_and_inject)
            .expect("button");

        // ---------------- 消息回调 ----------------
        nwg::Label::builder()
            .parent(&app.tab_callbacks)
            .position((20, 16))
            .size((1000, 22))
            .text("每行一个回调地址；行首加 # 表示停用。")
            .build(&mut app.lbl_callbacks_help)
            .expect("label");
        nwg::TextBox::builder()
            .parent(&app.tab_callbacks)
            .position((20, 44))
            .size((1000, 480))
            .text(&callback_text(&cfg.callbacks))
            .build(&mut app.callbacks_text)
            .expect("callbacks text");
        nwg::Button::builder()
            .parent(&app.tab_callbacks)
            .position((20, 540))
            .size((110, 32))
            .text("保存配置")
            .build(&mut app.btn_save_callbacks)
            .expect("button");

        // ---------------- 服务配置 ----------------
        nwg::Label::builder()
            .parent(&app.tab_service)
            .position((20, 20))
            .size((60, 22))
            .text("host")
            .build(&mut app.lbl_host)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_service)
            .position((20, 44))
            .size((300, 26))
            .text(&cfg.host)
            .build(&mut app.host_input)
            .expect("host");
        nwg::Label::builder()
            .parent(&app.tab_service)
            .position((340, 20))
            .size((60, 22))
            .text("port")
            .build(&mut app.lbl_port)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_service)
            .position((340, 44))
            .size((120, 26))
            .text(&cfg.port.to_string())
            .build(&mut app.port_input)
            .expect("port");
        nwg::Label::builder()
            .parent(&app.tab_service)
            .position((480, 20))
            .size((60, 22))
            .text("token")
            .build(&mut app.lbl_token)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_service)
            .position((480, 44))
            .size((300, 26))
            .text(&cfg.token)
            .build(&mut app.token_input)
            .expect("token");
        nwg::Button::builder()
            .parent(&app.tab_service)
            .position((20, 90))
            .size((110, 32))
            .text("保存配置")
            .build(&mut app.btn_save_service)
            .expect("button");

        // ---------------- 运行日志 ----------------
        nwg::TextBox::builder()
            .parent(&app.tab_log)
            .position((12, 12))
            .size((1040, 540))
            .text("")
            .readonly(true)
            .build(&mut app.log_box)
            .expect("log box");
        nwg::Button::builder()
            .parent(&app.tab_log)
            .position((12, 560))
            .size((110, 32))
            .text("清空日志")
            .build(&mut app.btn_clear_log)
            .expect("button");

        // 应用初始值到各输入控件
        {
            set_check(&app.chk_decrypt_img, cfg.inject.decrypt_img);
            set_check(&app.chk_auto_login, cfg.inject.auto_login);
            set_check(&app.chk_resend, cfg.inject.resend);
            set_check(&app.chk_http_mode, cfg.inject.http_mode);
            set_check(&app.chk_group_member_event, cfg.inject.group_member_event);
            set_check(&app.chk_revoke_msg_event, cfg.inject.revoke_msg_event);
            set_check(&app.chk_hook_silk, cfg.inject.hook_silk);
            set_check(&app.chk_handle_quoted_msg, cfg.inject.handle_quoted_msg);
        }

        nwg::Timer::builder()
            .parent(&app.window)
            .interval(500)
            .build(&mut app.timer)
            .expect("timer");

        app.tabs.set_selected_tab(0);

        let rc = Rc::new(RefCell::new(app));
        let weak = Rc::downgrade(&rc);
        let window_handle = rc.borrow().window.handle.clone();
        let handler = nwg::full_bind_event_handler(&window_handle, move |event, _data, handle| {
            if let Some(app) = weak.upgrade() {
                if let Ok(mut app) = app.try_borrow_mut() {
                    app.on_event(event, handle);
                }
            }
        });
        std::mem::forget(handler); // 程序生命周期内有效
        rc
    }

    fn on_event(&mut self, event: nwg::Event, handle: nwg::ControlHandle) {
        match event {
            nwg::Event::OnButtonClick => {
                if handle == self.btn_start.handle {
                    self.start_server();
                } else if handle == self.btn_stop.handle {
                    self.stop_server();
                } else if handle == self.btn_inject.handle
                    || handle == self.btn_save_inject_and_inject.handle
                {
                    if handle == self.btn_save_inject_and_inject.handle {
                        self.save_config_from_ui(true);
                    }
                    self.do_inject();
                } else if handle == self.btn_unload.handle {
                    self.do_unload();
                } else if handle == self.btn_save_inject.handle
                    || handle == self.btn_save_callbacks.handle
                    || handle == self.btn_save_service.handle
                {
                    self.save_config_from_ui(false);
                } else if handle == self.btn_clear_messages.handle {
                    if let Some(service) = self
                        .data
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .service
                        .as_ref()
                    {
                        service.clear_messages();
                    }
                } else if handle == self.btn_clear_log.handle {
                    self.data
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .log
                        .clear();
                }
            }
            nwg::Event::OnTimerTick => self.tick(),
            nwg::Event::OnWindowClose => {
                self.shutdown();
                nwg::stop_thread_dispatch();
            }
            _ => {}
        }
    }

    fn collect_config_from_ui(&self) -> AppConfig {
        let mut cfg = self
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .clone();
        cfg.host = self.host_input.text().trim().to_string();
        if let Ok(port) = self.port_input.text().trim().parse::<u16>() {
            cfg.port = port;
        }
        cfg.token = self.token_input.text();
        cfg.inject.dll = self.inject_dll.text().trim().to_string();
        cfg.inject.weixin_path = self.inject_weixin.text().trim().to_string();
        if let Ok(port) = self.inject_port.text().trim().parse::<u16>() {
            cfg.inject.port = port;
        }
        cfg.inject.decrypt_img = is_checked(&self.chk_decrypt_img);
        cfg.inject.auto_login = is_checked(&self.chk_auto_login);
        cfg.inject.resend = is_checked(&self.chk_resend);
        cfg.inject.http_mode = is_checked(&self.chk_http_mode);
        cfg.inject.group_member_event = is_checked(&self.chk_group_member_event);
        cfg.inject.revoke_msg_event = is_checked(&self.chk_revoke_msg_event);
        cfg.inject.hook_silk = is_checked(&self.chk_hook_silk);
        cfg.inject.handle_quoted_msg = is_checked(&self.chk_handle_quoted_msg);
        cfg.callbacks = parse_callbacks(&self.callbacks_text.text());
        cfg
    }

    fn set_notice(&mut self, text: &str) {
        self.notice_label.set_text(text);
    }

    fn save_config_from_ui(&mut self, silent: bool) -> bool {
        let cfg = self.collect_config_from_ui();
        for url in cfg.effective_callback_urls() {
            if let Err(error) = backend::validate_callback_url(&url) {
                self.set_notice(&format!("回调地址无效: {error}"));
                return false;
            }
        }
        let config_path = self
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config_path
            .clone();
        if let Err(error) = cfg.save(&config_path) {
            self.set_notice(&error);
            return false;
        }
        let service = self
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .service
            .clone();
        if let Some(service) = service {
            let _ = service.update_callbacks(cfg.effective_callback_urls());
            service.update_token(cfg.effective_token());
        }
        self.data.lock().unwrap_or_else(|e| e.into_inner()).config = cfg;
        if !silent {
            self.set_notice("配置已保存");
        }
        true
    }

    pub fn start_server(&mut self) {
        if self
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .server
            .is_some()
        {
            self.set_notice("服务已在运行");
            return;
        }
        let cfg = self
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .clone();
        match backend::HttpServer::start(cfg.to_http_config()) {
            Ok(server) => {
                let service = server.service();
                let addr = server.addr();
                self.data.lock().unwrap_or_else(|e| e.into_inner()).service = Some(service);
                self.data.lock().unwrap_or_else(|e| e.into_inner()).server = Some(server);
                self.data
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .probe_port
                    .store(cfg.inject.port as usize, Ordering::Relaxed);
                self.set_notice(&format!("服务已启动: {addr}"));
            }
            Err(error) => self.set_notice(&format!("HTTP 启动失败: {error}")),
        }
    }

    fn stop_server(&mut self) {
        let mut data = self.data.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut server) = data.server.take() {
            let _ = server.stop();
            data.service = None;
            drop(data);
            self.set_notice("服务已停止");
        } else {
            drop(data);
            self.set_notice("服务未运行");
        }
    }

    fn do_inject(&mut self) {
        if self
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .injecting
            .load(Ordering::Relaxed)
        {
            self.set_notice("正在注入中，请稍候");
            return;
        }
        let cfg = self.collect_config_from_ui();
        if cfg.inject.dll.trim().is_empty() {
            self.set_notice("请先填写 Hook DLL 文件名");
            return;
        }
        if cfg.inject.port < 1024 {
            self.set_notice("HTTP 端口必须 >= 1024");
            return;
        }
        if cfg.inject.weixin_path.trim().is_empty() {
            self.set_notice("请先填写微信 exe 路径");
            return;
        }
        if !std::path::Path::new(cfg.inject.weixin_path.trim()).exists() {
            self.set_notice(&format!("微信 exe 不存在: {}", cfg.inject.weixin_path));
            return;
        }
        let dll_path = config::resolve_dll_path(
            &self
                .data
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .config_path,
            &cfg.inject.dll,
        );
        if !dll_path.exists() {
            self.set_notice(&format!("DLL 不存在: {}", dll_path.display()));
            return;
        }
        let payload = wxhook::session::build_wxhook_config(&cfg);
        let params = inject::InjectParams {
            dll_path: dll_path.display().to_string(),
            exe_path: cfg.inject.weixin_path.clone(),
            config_json: payload,
            patch: true,
        };
        {
            let mut data = self.data.lock().unwrap_or_else(|e| e.into_inner());
            data.config = cfg;
            data.injecting.store(true, Ordering::Relaxed);
            data.probe_port
                .store(data.config.inject.port as usize, Ordering::Relaxed);
        }
        let data = self.data.clone();
        std::thread::spawn(move || {
            let result = if inject::weixin_pids().is_empty() {
                inject::run_inject(&params)
            } else {
                match inject::main_weixin_pid() {
                    Some(pid) => inject::attach(pid, &params),
                    None => Err("检测到 Weixin.exe 但找不到主进程".to_string()),
                }
            };
            let mut data = data.lock().unwrap_or_else(|e| e.into_inner());
            match result {
                Ok(r) => {
                    let mut w = data.wx.lock().unwrap_or_else(|e| e.into_inner());
                    w.reachable = true;
                    w.pid = Some(r.pid);
                    w.module_base = r.module_base;
                    drop(w);
                    push_log(
                        &mut data,
                        &format!("[注入] 成功 pid={} module=0x{:X}", r.pid, r.module_base),
                    );
                    if !r.log.is_empty() {
                        push_log(&mut data, r.log.trim_end());
                    }
                }
                Err(error) => push_log(&mut data, &format!("[注入失败] {error}")),
            }
            data.injecting.store(false, Ordering::Relaxed);
        });
    }

    fn do_unload(&mut self) {
        let (pid, module_base) = {
            let data = self.data.lock().unwrap_or_else(|e| e.into_inner());
            let w = data.wx.lock().unwrap_or_else(|e| e.into_inner());
            (w.pid, w.module_base)
        };
        let Some(pid) = pid else {
            self.set_notice("未注入，无需卸载");
            return;
        };
        if module_base == 0 {
            self.set_notice("未找到 Hook 模块，跳过卸载（微信保持运行）");
            return;
        }
        match inject::detach(pid, module_base) {
            Ok(()) => {
                let data = self.data.lock().unwrap_or_else(|e| e.into_inner());
                let mut w = data.wx.lock().unwrap_or_else(|e| e.into_inner());
                *w = WxStatus::default();
                drop(w);
                drop(data);
                self.set_notice("Hook 已卸载（微信保持运行）");
            }
            Err(error) => self.set_notice(&format!("卸载 Hook 失败（微信保持运行）: {error}")),
        }
    }

    fn tick(&mut self) {
        let (top, overview, log_text) = {
            let mut data = self.data.lock().unwrap_or_else(|e| e.into_inner());
            drain_logs(&mut data);
            let wx = data.wx.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let running = data.server.is_some();
            let addr = data
                .server
                .as_ref()
                .map(|s| s.addr().to_string())
                .unwrap_or_else(|| "—".to_string());
            let msg_count = data
                .service
                .as_ref()
                .map(|s| s.recent_messages(100).len())
                .unwrap_or(0);
            let cb_count = data.config.effective_callback_urls().len();
            let top = format!(
                "服务: {} {} | Hook: {} | wxid: {} | PID: {} | 消息: {} | 回调: {}",
                if running { "运行中" } else { "未启动" },
                addr,
                login_text(&wx),
                if wx.wxid.is_empty() { "—" } else { &wx.wxid },
                wx.pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "—".to_string()),
                msg_count,
                cb_count,
            );
            let overview = format!(
                "服务地址: {}\n服务状态: {}\nHook 状态: {}\n登录状态: {}\nwxid: {}\n微信 PID: {}\n注入中: {}\n\n启动时自动注入：已有微信原地附加，不重启微信；关闭窗口时卸载 Hook，微信保持运行。",
                addr,
                if running { "运行中" } else { "未启动" },
                if wx.reachable { "已连接" } else { "未连接" },
                login_text(&wx),
                if wx.wxid.is_empty() { "—" } else { &wx.wxid },
                wx.pid.map(|p| p.to_string()).unwrap_or_else(|| "—".to_string()),
                data.injecting.load(Ordering::Relaxed),
            );
            (top, overview, data.log.clone())
        };
        self.top_status.set_text(&top);
        self.overview_text.set_text(&overview);
        if self.log_box.text() != log_text {
            self.log_box.set_text(&log_text);
            self.log_box.scroll_lastline();
        }

        let messages = {
            let data = self.data.lock().unwrap_or_else(|e| e.into_inner());
            data.service
                .as_ref()
                .map(|s| s.recent_messages(100))
                .unwrap_or_default()
        };
        self.messages_view.clear();
        for m in messages.iter().rev() {
            let time = m.timestamp.to_string();
            let event = m.event_label.as_str();
            let from = m.from.as_str();
            let sender = if m.sender.is_empty() {
                "—"
            } else {
                m.sender.as_str()
            };
            let kind = msg_type_label(m.msg_type);
            let content = m.content.replace(['\n', '\r'], " ");
            let content = content.as_str();
            let row = [time.as_str(), event, from, sender, kind, content];
            self.messages_view.insert_items_row(None, &row);
        }
    }

    pub fn start_heartbeat(&self) {
        let data = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let wx = data.wx.clone();
        let probe_port = data.probe_port.clone();
        let injecting = data.injecting.clone();
        drop(data);
        spawn_heartbeat(wx, probe_port, injecting);
    }

    pub fn shutdown(&mut self) {
        let (pid, module_base) = {
            let data = self.data.lock().unwrap_or_else(|e| e.into_inner());
            let w = data.wx.lock().unwrap_or_else(|e| e.into_inner());
            (w.pid, w.module_base)
        };
        if let Some(pid) = pid {
            if module_base != 0 {
                let _ = inject::detach(pid, module_base);
            }
        }
        let mut data = self.data.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut server) = data.server.take() {
            let _ = server.stop();
            data.service = None;
        }
    }
}
