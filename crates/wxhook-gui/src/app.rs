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

const WINDOW_BG: [u8; 3] = [255, 255, 255];

fn label_builder<'a>() -> nwg::LabelBuilder<'a> {
    nwg::Label::builder().background_color(Some(WINDOW_BG))
}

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

    status_bar: nwg::StatusBar,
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
    messages_menu: nwg::Menu,
    messages_menu_copy: nwg::MenuItem,
    message_menu_row: Option<usize>,
    message_rows: Vec<backend::MessageRecord>,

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
            .size((760, 420))
            .position((200, 120))
            .center(true)
            .title("wxhook")
            .build(&mut app.window)
            .expect("build window");

        label_builder()
            .parent(&app.window)
            .position((16, 360))
            .size((728, 22))
            .text("")
            .build(&mut app.notice_label)
            .expect("label");
        nwg::StatusBar::builder()
            .parent(&app.window)
            .text("")
            .build(&mut app.status_bar)
            .expect("status bar");

        nwg::TabsContainer::builder()
            .parent(&app.window)
            .position((12, 12))
            .size((736, 338))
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
        label_builder()
            .parent(&app.tab_overview)
            .position((20, 16))
            .size((700, 110))
            .text("")
            .build(&mut app.overview_text)
            .expect("label");
        for (btn, text, x, w) in [
            (&mut app.btn_start, "启动服务", 20, 84),
            (&mut app.btn_stop, "停止服务", 110, 84),
            (&mut app.btn_inject, "注入", 200, 52),
            (&mut app.btn_unload, "卸载", 258, 52),
            (&mut app.btn_clear_messages, "清空消息", 316, 84),
        ] {
            nwg::Button::builder()
                .parent(&app.tab_overview)
                .position((x, 150))
                .size((w, 26))
                .text(text)
                .build(btn)
                .expect("button");
        }

        // ---------------- 消息 ----------------
        nwg::ListView::builder()
            .parent(&app.tab_messages)
            .position((12, 10))
            .size((700, 290))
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
        app.messages_view.set_column_width(0, 110);
        app.messages_view.set_column_width(1, 70);
        app.messages_view.set_column_width(2, 90);
        app.messages_view.set_column_width(3, 70);
        app.messages_view.set_column_width(4, 50);
        app.messages_view.set_column_width(5, 310);
        nwg::Menu::builder()
            .popup(true)
            .parent(&app.window)
            .build(&mut app.messages_menu)
            .expect("messages menu");
        nwg::MenuItem::builder()
            .text("复制文本")
            .parent(&app.messages_menu)
            .build(&mut app.messages_menu_copy)
            .expect("messages menu copy");

        // ---------------- 注入参数 ----------------
        label_builder()
            .parent(&app.tab_inject)
            .position((20, 18))
            .size((90, 20))
            .text("Hook DLL")
            .build(&mut app.lbl_dll)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_inject)
            .position((20, 38))
            .size((300, 24))
            .text(&cfg.inject.dll)
            .build(&mut app.inject_dll)
            .expect("inject_dll");
        label_builder()
            .parent(&app.tab_inject)
            .position((20, 70))
            .size((110, 20))
            .text("Weixin.exe 路径")
            .build(&mut app.lbl_weixin)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_inject)
            .position((20, 90))
            .size((480, 24))
            .text(&cfg.inject.weixin_path)
            .build(&mut app.inject_weixin)
            .expect("inject_weixin");
        label_builder()
            .parent(&app.tab_inject)
            .position((520, 70))
            .size((100, 20))
            .text("Hook HTTP 端口")
            .build(&mut app.lbl_inject_port)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_inject)
            .position((520, 90))
            .size((80, 24))
            .text(&cfg.inject.port.to_string())
            .build(&mut app.inject_port)
            .expect("inject_port");
        for (cb, text, x, y) in [
            (&mut app.chk_decrypt_img, "decrypt_img", 20, 128),
            (&mut app.chk_auto_login, "auto_login", 200, 128),
            (&mut app.chk_resend, "resend", 380, 128),
            (&mut app.chk_http_mode, "http_mode", 560, 128),
            (
                &mut app.chk_group_member_event,
                "group_member_event",
                20,
                152,
            ),
            (&mut app.chk_revoke_msg_event, "revoke_msg_event", 200, 152),
        ] {
            nwg::CheckBox::builder()
                .background_color(Some(WINDOW_BG))
                .parent(&app.tab_inject)
                .position((x, y))
                .size((170, 24))
                .text(text)
                .build(cb)
                .expect("checkbox");
        }
        nwg::CheckBox::builder()
            .background_color(Some(WINDOW_BG))
            .parent(&app.tab_inject)
            .position((380, 152))
            .size((170, 24))
            .text("hook_silk")
            .build(&mut app.chk_hook_silk)
            .expect("checkbox");
        nwg::CheckBox::builder()
            .background_color(Some(WINDOW_BG))
            .parent(&app.tab_inject)
            .position((560, 152))
            .size((170, 24))
            .text("handle_quoted_msg")
            .build(&mut app.chk_handle_quoted_msg)
            .expect("checkbox");
        nwg::Button::builder()
            .parent(&app.tab_inject)
            .position((20, 190))
            .size((84, 26))
            .text("保存配置")
            .build(&mut app.btn_save_inject)
            .expect("button");
        nwg::Button::builder()
            .parent(&app.tab_inject)
            .position((112, 190))
            .size((100, 26))
            .text("保存并注入")
            .build(&mut app.btn_save_inject_and_inject)
            .expect("button");

        // ---------------- 消息回调 ----------------
        label_builder()
            .parent(&app.tab_callbacks)
            .position((20, 16))
            .size((700, 22))
            .text("每行一个回调地址；行首加 # 表示停用。")
            .build(&mut app.lbl_callbacks_help)
            .expect("label");
        nwg::TextBox::builder()
            .parent(&app.tab_callbacks)
            .position((20, 40))
            .size((700, 260))
            .text(&callback_text(&cfg.callbacks))
            .build(&mut app.callbacks_text)
            .expect("callbacks text");
        nwg::Button::builder()
            .parent(&app.tab_callbacks)
            .position((20, 312))
            .size((84, 26))
            .text("保存配置")
            .build(&mut app.btn_save_callbacks)
            .expect("button");

        // ---------------- 服务配置 ----------------
        label_builder()
            .parent(&app.tab_service)
            .position((20, 20))
            .size((60, 20))
            .text("host")
            .build(&mut app.lbl_host)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_service)
            .position((84, 17))
            .size((300, 24))
            .text(&cfg.host)
            .build(&mut app.host_input)
            .expect("host");
        label_builder()
            .parent(&app.tab_service)
            .position((20, 52))
            .size((60, 20))
            .text("port")
            .build(&mut app.lbl_port)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_service)
            .position((84, 49))
            .size((120, 24))
            .text(&cfg.port.to_string())
            .build(&mut app.port_input)
            .expect("port");
        label_builder()
            .parent(&app.tab_service)
            .position((20, 84))
            .size((60, 20))
            .text("token")
            .build(&mut app.lbl_token)
            .expect("label");
        nwg::TextInput::builder()
            .parent(&app.tab_service)
            .position((84, 81))
            .size((300, 24))
            .text(&cfg.token)
            .build(&mut app.token_input)
            .expect("token");
        nwg::Button::builder()
            .parent(&app.tab_service)
            .position((84, 118))
            .size((84, 26))
            .text("保存配置")
            .build(&mut app.btn_save_service)
            .expect("button");

        // ---------------- 运行日志 ----------------
        nwg::TextBox::builder()
            .parent(&app.tab_log)
            .position((12, 10))
            .size((700, 260))
            .text("")
            .readonly(true)
            .build(&mut app.log_box)
            .expect("log box");
        nwg::Button::builder()
            .parent(&app.tab_log)
            .position((12, 278))
            .size((84, 26))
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
            .stopped(false)
            .build(&mut app.timer)
            .expect("timer");

        app.tabs.set_selected_tab(0);
        app.tick();

        let rc = Rc::new(RefCell::new(app));
        let weak = Rc::downgrade(&rc);
        let window_handle = rc.borrow().window.handle.clone();
        let handler = nwg::full_bind_event_handler(&window_handle, move |event, data, handle| {
            if let Some(app) = weak.upgrade() {
                if let Ok(mut app) = app.try_borrow_mut() {
                    app.on_event(event, data, handle);
                }
            }
        });
        std::mem::forget(handler); // 程序生命周期内有效
        rc
    }

    fn on_event(&mut self, event: nwg::Event, data: nwg::EventData, handle: nwg::ControlHandle) {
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
            nwg::Event::OnListViewRightClick => {
                if handle == self.messages_view.handle {
                    let row = match data {
                        nwg::EventData::OnListViewItemIndex { row_index, .. }
                            if row_index != usize::MAX =>
                        {
                            Some(row_index)
                        }
                        _ => None,
                    };
                    self.show_message_menu(row);
                }
            }
            nwg::Event::OnMenuItemSelected => {
                if handle == self.messages_menu_copy.handle {
                    self.copy_message_text();
                }
            }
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
                self.data.lock().unwrap_or_else(|e| e.into_inner()).service = Some(service);
                self.data.lock().unwrap_or_else(|e| e.into_inner()).server = Some(server);
                self.data
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .probe_port
                    .store(cfg.inject.port as usize, Ordering::Relaxed);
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
        } else {
            drop(data);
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
                "服务地址：{}    服务状态：{}    注入中：{}\nHook 状态：{}    登录状态：{}\nwxid：{}    微信 PID：{}\n\n点击「注入」按钮：已有微信原地附加，不重启微信；没有微信则自动启动并注入。关闭窗口时自动卸载 Hook，微信保持运行。",
                addr,
                if running { "运行中" } else { "未启动" },
                data.injecting.load(Ordering::Relaxed),
                if wx.reachable { "已连接" } else { "未连接" },
                login_text(&wx),
                if wx.wxid.is_empty() { "—" } else { &wx.wxid },
                wx.pid.map(|p| p.to_string()).unwrap_or_else(|| "—".to_string()),
            );
            (top, overview, data.log.clone())
        };
        self.status_bar.set_text(0, &top);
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
        let mut message_rows = messages;
        message_rows.reverse();
        self.message_rows = message_rows;
        for m in self.message_rows.iter() {
            let time = format_time(m.timestamp);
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

    fn show_message_menu(&mut self, row: Option<usize>) {
        self.message_menu_row = row.filter(|&i| i < self.message_rows.len());
        self.messages_menu_copy
            .set_enabled(self.message_menu_row.is_some());
        let mut point = winapi::shared::windef::POINT { x: 0, y: 0 };
        unsafe {
            winapi::um::winuser::GetCursorPos(&mut point);
        }
        self.messages_menu.popup(point.x, point.y);
    }

    fn copy_message_text(&mut self) {
        let Some(index) = self.message_menu_row else {
            return;
        };
        let Some(record) = self.message_rows.get(index) else {
            return;
        };
        let text = record.content.clone();
        nwg::Clipboard::set_data_text(&self.window, &text);
        self.set_notice("已复制消息文本");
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
