//! GUI 配置文件读写。
//!
//! GUI 修改后立即写回，用户也可以直接编辑文件，下次启动会重新读取。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 一个回调地址。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallbackConfig {
    pub url: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub callbacks: Vec<CallbackConfig>,
    /// 注入参数（wxhook）
    pub inject: InjectConfig,
}

/// 注入参数（对应「注入参数」面板）
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct InjectConfig {
    /// Hook DLL 文件名（相对 hooks\ 目录）
    pub dll: String,
    /// 微信 exe 路径
    pub weixin_path: String,
    /// Hook HTTP 端口（必填）
    pub port: u16,
    pub decrypt_img: bool,
    pub auto_login: bool,
    pub resend: bool,
    pub http_mode: bool,
    pub group_member_event: bool,
    pub revoke_msg_event: bool,
    pub hook_silk: bool,
    pub handle_quoted_msg: bool,
}

impl Default for InjectConfig {
    fn default() -> Self {
        Self {
            dll: String::new(),
            weixin_path: String::new(),
            port: 8888,
            decrypt_img: false,
            auto_login: false,
            resend: false,
            http_mode: false,
            group_member_event: false,
            revoke_msg_event: false,
            hook_silk: false,
            handle_quoted_msg: false,
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 9999,
            token: String::new(),
            callbacks: Vec::new(),
            inject: InjectConfig::default(),
        }
    }
}

impl AppConfig {
    /// 读取配置文件；文件不存在或为空时返回默认配置。
    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) if text.trim().is_empty() => Ok(Self::default()),
            Ok(text) => toml::from_str(&text)
                .map_err(|error| format!("配置文件 {} 解析失败: {error}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(format!("读取配置文件 {} 失败: {error}", path.display())),
        }
    }

    /// 写回配置文件，保持 JSON 可读性。
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text =
            toml::to_string_pretty(self).map_err(|error| format!("序列化配置失败: {error}"))?;
        fs::write(path, format!("{text}\n"))
            .map_err(|error| format!("写入配置文件 {} 失败: {error}", path.display()))
    }

    /// 有效回调地址（启用 + 非空 + 去重）。
    pub fn effective_callback_urls(&self) -> Vec<String> {
        let mut urls = Vec::new();
        for callback in &self.callbacks {
            let url = callback.url.trim();
            if callback.enabled && !url.is_empty() && !urls.iter().any(|item| item == url) {
                urls.push(url.to_string());
            }
        }
        urls
    }

    /// 有效 token（空串视为无鉴权）。
    pub fn effective_token(&self) -> Option<String> {
        let token = self.token.trim();
        (!token.is_empty()).then(|| token.to_string())
    }

    /// 转换为 wxhook-http 的运行参数，不在这里做文件 I/O。
    pub fn to_http_config(&self) -> crate::backend::Config {
        let host = if self.host.trim().is_empty() {
            "127.0.0.1".to_string()
        } else {
            self.host.trim().to_string()
        };
        crate::backend::Config {
            host,
            port: self.port,
            token: self.effective_token(),
            callback_urls: self.effective_callback_urls(),
        }
    }
}

/// 数据根目录：WXHOOK_HOME → 当前目录 data/ → exe 同级 data/ → exe 同级。
pub fn data_root() -> PathBuf {
    if let Some(home) = std::env::var_os("WXHOOK_HOME") {
        return PathBuf::from(home);
    }
    if let Ok(cwd) = std::env::current_dir() {
        let data = cwd.join("data");
        if data.is_dir() {
            return data;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let data = dir.join("data");
            if data.is_dir() {
                return data;
            }
            return dir.to_path_buf();
        }
    }
    PathBuf::from(".")
}

/// 默认配置路径：WXHOOK_CONFIG → DataRoot/config.toml。
pub fn default_path() -> PathBuf {
    if let Some(path) = std::env::var_os("WXHOOK_CONFIG") {
        return PathBuf::from(path);
    }
    data_root().join("config.toml")
}

/// 把 [inject].dll 的相对文件名解析成实际路径。
pub fn resolve_dll_path(config_path: &Path, dll: &str) -> PathBuf {
    let path = Path::new(dll);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let base = config_path.parent().unwrap_or(Path::new("."));
    for candidate in [
        base.join(dll),
        base.join("hooks").join(dll),
        base.join("data").join("hooks").join(dll),
        data_root().join("hooks").join(dll),
        data_root().join(dll),
    ] {
        if candidate.is_file() {
            return candidate;
        }
    }
    base.join(dll)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_file_defaults() {
        let config = AppConfig::default();
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.port, 9999);
        assert!(config.token.is_empty());
        assert!(config.callbacks.is_empty());
        assert_eq!(config.inject.port, 8888);
    }

    #[test]
    fn missing_file_uses_defaults() {
        let path = std::env::temp_dir().join(format!(
            "wxhook-missing-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let config = AppConfig::load(&path).expect("缺失文件应使用默认值");
        assert_eq!(config.port, 9999);
    }

    #[test]
    fn config_roundtrip_persists_callbacks() {
        let path = std::env::temp_dir().join(format!(
            "wxhook-roundtrip-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let config = AppConfig {
            host: "0.0.0.0".to_string(),
            port: 10086,
            token: "secret".to_string(),
            callbacks: vec![
                CallbackConfig {
                    url: "http://127.0.0.1:8080/msg".to_string(),
                    enabled: true,
                },
                CallbackConfig {
                    url: "http://127.0.0.1:8081/msg".to_string(),
                    enabled: false,
                },
            ],
            inject: InjectConfig::default(),
        };
        config.save(&path).expect("配置应写入成功");
        let loaded = AppConfig::load(&path).expect("配置应读取成功");
        assert_eq!(loaded.host, "0.0.0.0");
        assert_eq!(loaded.port, 10086);
        assert_eq!(loaded.token, "secret");
        assert_eq!(loaded.callbacks.len(), 2);
        assert!(loaded.callbacks[0].enabled);
        assert!(!loaded.callbacks[1].enabled);
        let http_config = loaded.to_http_config();
        assert_eq!(
            http_config.callback_urls,
            vec!["http://127.0.0.1:8080/msg".to_string()]
        );
        let _ = fs::remove_file(path);
    }
}
