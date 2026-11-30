//! GUI 平台后端：使用真实的 wxmsg-http/wxmsg 注入实现。

pub use wxmsg_http::{validate_callback_url, Config, HttpServer, Service, ServiceStatus};
