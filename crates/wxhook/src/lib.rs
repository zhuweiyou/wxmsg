//! wxhook SDK：Hook 注入、回调接收与配置驱动的授权补丁。
//!
//! 这是一个可被 Rust 项目直接依赖的库；GUI 程序通过它使用同一套能力。

pub mod backend;
pub mod config;
pub mod inject;
pub mod session;

pub use session::Session;
