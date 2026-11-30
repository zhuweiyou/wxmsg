//! GUI 配置文件读写。
//!
//! 配置格式与旧版配置字段兼容；GUI 修改后立即写回，
//! 用户也可以直接编辑文件，下次启动会重新读取。

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// 一个插件回调地址。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallbackConfig {
    pub url: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

impl CallbackConfig {
    pub fn new_enabled(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            enabled: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub token: String,
    /// 旧版单回调字段；读取时自动迁移到 `callbacks`，写回时保持为空。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub callback_url: String,
    pub callbacks: Vec<CallbackConfig>,
    pub auto_inject: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 9999,
            token: String::new(),
            callback_url: String::new(),
            callbacks: Vec::new(),
            auto_inject: false,
        }
    }
}

impl AppConfig {
    /// 读取配置文件；文件不存在或为空时返回默认配置。
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut config = match fs::read_to_string(path) {
            Ok(text) if text.trim().is_empty() => Self::default(),
            Ok(text) => toml::from_str(&text)
                .map_err(|error| format!("配置文件 {} 解析失败: {error}", path.display()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(format!("读取配置文件 {} 失败: {error}", path.display())),
        };
        config.migrate_legacy_callback();
        Ok(config)
    }

    /// 写回配置文件，保持 JSON 可读性。
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text =
            toml::to_string_pretty(self).map_err(|error| format!("序列化配置失败: {error}"))?;
        fs::write(path, format!("{text}\n"))
            .map_err(|error| format!("写入配置文件 {} 失败: {error}", path.display()))
    }

    /// 把旧版 `callback_url` 字符串迁移成回调列表。
    pub fn migrate_legacy_callback(&mut self) {
        if self.callbacks.is_empty() && !self.callback_url.trim().is_empty() {
            self.callbacks
                .push(CallbackConfig::new_enabled(self.callback_url.trim()));
            self.callback_url.clear();
        }
    }

    /// 转换为 wxmsg-http 的运行参数，不在这里做文件 I/O。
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

    pub fn to_http_config(&self) -> crate::backend::Config {
        let host = if self.host.trim().is_empty() {
            "127.0.0.1".to_string()
        } else {
            self.host.trim().to_string()
        };
        let token = self.token.trim();
        let mut callback_urls = Vec::new();
        for callback in &self.callbacks {
            let url = callback.url.trim();
            if callback.enabled && !url.is_empty() && !callback_urls.iter().any(|item| item == url)
            {
                callback_urls.push(url.to_string());
            }
        }
        crate::backend::Config {
            host,
            port: self.port,
            token: (!token.is_empty()).then(|| token.to_string()),
            callback_urls,
        }
    }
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
        assert!(!config.auto_inject);
    }

    #[test]
    fn missing_file_uses_defaults() {
        let path = std::env::temp_dir().join(format!(
            "wxmsg-gui-missing-{}-{}.json",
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
    fn old_single_callback_is_migrated() {
        let mut config: AppConfig = toml::from_str(
            r#"host = "127.0.0.1"
port = 9999
callback_url = "http://127.0.0.1:8080/msg"
"#,
        )
        .expect("旧配置应解析成功");
        config.migrate_legacy_callback();
        assert_eq!(config.callbacks.len(), 1);
        assert_eq!(config.callbacks[0].url, "http://127.0.0.1:8080/msg");
        assert!(config.callbacks[0].enabled);
        assert!(config.callback_url.is_empty());
    }

    #[test]
    fn config_roundtrip_persists_callbacks() {
        let path = std::env::temp_dir().join(format!(
            "wxmsg-gui-roundtrip-{}-{}.json",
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
            callback_url: String::new(),
            callbacks: vec![
                CallbackConfig::new_enabled("http://127.0.0.1:8080/msg"),
                CallbackConfig {
                    url: "http://127.0.0.1:8081/msg".to_string(),
                    enabled: false,
                },
            ],
            auto_inject: true,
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
