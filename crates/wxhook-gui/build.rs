//! 把窗口图标嵌进 exe，避免运行时依赖外部文件。

fn main() {
    println!("cargo:rerun-if-changed=assets/wxhook.ico");

    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/wxhook.ico");
    res.set_manifest(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
    <description>wxhook</description>
    <dependency>
        <dependentAssembly>
            <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*" />
        </dependentAssembly>
    </dependency>
</assembly>
"#,
    );
    res.set("ProductName", "wxhook");
    res.set("FileDescription", "微信消息网关");
    if let Err(error) = res.compile() {
        println!("cargo:warning=嵌入图标失败: {error}");
    }
}
