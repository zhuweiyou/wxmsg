//! SDK 入口：一条调用把「本机回调服务 + 注入」完整跑起来。

use std::path::Path;

use crate::config::{self, AppConfig};
use crate::{backend, inject};

/// 组装 wxhook 的 callBackUrl：本机接收端点 + config.toml 中启用的额外地址。
pub fn build_callback_url(cfg: &AppConfig) -> String {
    let host = if cfg.host.trim().is_empty() {
        "127.0.0.1"
    } else {
        cfg.host.trim()
    };
    let mut urls = vec![format!("http://{host}:{}/wxhook/callback", cfg.port)];
    for url in cfg.effective_callback_urls() {
        let trimmed = url.trim().to_string();
        if !trimmed.is_empty() && !urls.iter().any(|item| item == &trimmed) {
            urls.push(trimmed);
        }
    }
    urls.join(",")
}

/// 组装 wxhook 启动参数 JSON（字段全为字符串）。
pub fn build_wxhook_config(cfg: &AppConfig) -> String {
    let inj = &cfg.inject;
    let flag = |b: bool| if b { "1" } else { "0" };
    let map = serde_json::json!({
        "port": inj.port.to_string(),
        "callBackUrl": build_callback_url(cfg),
        "cacheData": "",
        "timeOut": "5000",
        "flag": "",
        "ver": "",
        "decryptImg": flag(inj.decrypt_img),
        "autoLogin": flag(inj.auto_login),
        "resend": flag(inj.resend),
        "httpMode": flag(inj.http_mode),
        "groupMemberEvent": flag(inj.group_member_event),
        "revokeMsgEvent": flag(inj.revoke_msg_event),
        "hookSilk": flag(inj.hook_silk),
        "handleQuotedMsg": flag(inj.handle_quoted_msg),
    });
    map.to_string()
}

/// 一个正在运行的 wxhook 会话：本机回调服务 + 已注入的微信进程。
pub struct Session {
    pub pid: u32,
    pub module_base: u64,
    pub log: String,
    server: Option<backend::HttpServer>,
}

impl Session {
    /// 读取 config.toml 并启动会话。
    pub fn start(config_path: &Path) -> Result<Self, String> {
        let cfg = AppConfig::load(config_path)?;
        Self::start_with_config(&cfg, config_path)
    }

    /// 用给定配置启动：起本机回调服务，并对微信注入（已有微信则原地附加）。
    pub fn start_with_config(cfg: &AppConfig, config_path: &Path) -> Result<Self, String> {
        if cfg.inject.port < 1024 {
            return Err("HTTP 端口必须 >= 1024".to_string());
        }
        if cfg.inject.weixin_path.trim().is_empty() {
            return Err("请先填写微信 exe 路径".to_string());
        }
        if !Path::new(cfg.inject.weixin_path.trim()).exists() {
            return Err(format!("微信 exe 不存在: {}", cfg.inject.weixin_path));
        }
        let dll_path = config::resolve_dll_path(config_path, &cfg.inject.dll);
        if !dll_path.exists() {
            return Err(format!("DLL 不存在: {}", dll_path.display()));
        }

        let server = backend::HttpServer::start(cfg.to_http_config())?;
        let payload = build_wxhook_config(cfg);
        let params = inject::InjectParams {
            dll_path: dll_path.display().to_string(),
            exe_path: cfg.inject.weixin_path.clone(),
            config_json: payload,
            patch: true,
        };
        let result = if inject::weixin_pids().is_empty() {
            inject::run_inject(&params)?
        } else {
            let pid = inject::main_weixin_pid()
                .ok_or_else(|| "检测到 Weixin.exe 但找不到主进程".to_string())?;
            inject::attach(pid, &params)?
        };
        Ok(Self {
            pid: result.pid,
            module_base: result.module_base,
            log: result.log,
            server: Some(server),
        })
    }

    /// 本机回调服务的监听地址。
    pub fn server_addr(&self) -> Option<std::net::SocketAddr> {
        self.server.as_ref().map(|server| server.addr())
    }

    /// 回调服务控制句柄（事件日志、最近消息）。
    pub fn service(&self) -> Option<backend::Service> {
        self.server.as_ref().map(|server| server.service())
    }

    /// 停止本机回调服务并卸载 Hook（不结束微信）。
    pub fn shutdown(mut self) -> Result<(), String> {
        if let Some(mut server) = self.server.take() {
            let _ = server.stop();
        }
        if self.module_base != 0 {
            inject::detach(self.pid, self.module_base)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, CallbackConfig};

    #[test]
    fn callback_url_includes_enabled_callbacks_once() {
        let mut cfg = AppConfig::default();
        cfg.callbacks = vec![
            CallbackConfig {
                url: "http://127.0.0.1:8080/msg".into(),
                enabled: true,
            },
            CallbackConfig {
                url: "http://127.0.0.1:8081/msg".into(),
                enabled: false,
            },
            CallbackConfig {
                url: "http://127.0.0.1:8080/msg".into(),
                enabled: true,
            },
        ];
        assert_eq!(
            build_callback_url(&cfg),
            "http://127.0.0.1:9999/wxhook/callback,http://127.0.0.1:8080/msg"
        );
    }

    #[test]
    fn wxhook_config_has_expected_string_fields() {
        let cfg = AppConfig::default();
        let value: serde_json::Value = serde_json::from_str(&build_wxhook_config(&cfg)).unwrap();
        assert_eq!(value["port"], "8888");
        assert_eq!(value["decryptImg"], "0");
        assert_eq!(
            value["callBackUrl"],
            "http://127.0.0.1:9999/wxhook/callback"
        );
        assert_eq!(value.as_object().unwrap().len(), 14);
    }
}
