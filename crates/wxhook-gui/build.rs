//! 把窗口图标嵌进 exe，避免运行时依赖外部文件。

fn main() {
    println!("cargo:rerun-if-changed=assets/wxhook.ico");
    println!("cargo:rerun-if-changed=assets/wxhook.manifest");

    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/wxhook.ico");
    res.set_manifest_file("assets/wxhook.manifest");
    res.set("ProductName", "wxhook");
    res.set("FileDescription", "微信消息网关");
    if let Err(error) = res.compile() {
        println!("cargo:warning=嵌入图标失败: {error}");
    }
}
