//! 把窗口图标嵌进 exe，避免运行时依赖外部文件。

fn main() {
    println!("cargo:rerun-if-changed=assets/wxmsg.ico");

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/wxmsg.ico");
        res.set("ProductName", "wxmsg");
        res.set("FileDescription", "微信消息网关");
        if let Err(error) = res.compile() {
            println!("cargo:warning=嵌入图标失败: {error}");
        }
    }
}
