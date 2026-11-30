//! 一次性发送 appmsg XML 的示例：注入 -> 发送 -> 等待 ACK -> 卸载。

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

fn main() {
    let mut args = std::env::args().skip(1);
    let xml_path = match args.next() {
        Some(path) => PathBuf::from(path),
        None => {
            eprintln!("用法: wxmsg-xml <xml文件> [to_wxid=filehelper] [from_wxid]");
            std::process::exit(1);
        }
    };
    let to_wxid = args.next().unwrap_or_else(|| "filehelper".to_string());
    let from_wxid = args.next();

    let xml = match fs::read_to_string(&xml_path) {
        Ok(xml) => xml,
        Err(error) => {
            eprintln!("读取 XML 失败 {}: {error}", xml_path.display());
            std::process::exit(1);
        }
    };

    if let Err(error) = wxmsg::inject() {
        eprintln!("inject 失败: {error}");
        std::process::exit(1);
    }

    let send_result = match from_wxid {
        Some(from) => wxmsg::send_xml_with_from(&to_wxid, &from, &xml),
        None => wxmsg::send_xml(&to_wxid, &xml),
    };
    let exit_code = match send_result {
        Ok(ticket) => match ticket.wait() {
            Ok(status0) => {
                println!("发送成功: to={to_wxid} status0=0x{status0:02X}");
                0
            }
            Err(error) => {
                eprintln!("发送失败: {error}");
                1
            }
        },
        Err(error) => {
            eprintln!("send_xml 失败: {error}");
            1
        }
    };

    // XML 任务在微信网络线程里异步完成；保留 Hook 可避免任务回调撞上
    // DLL 卸载。正式常驻服务本身也不会在发送后立刻卸载 Hook。
    if std::env::var_os("WXMSG_KEEP_HOOK").is_some() {
        println!("[wxmsg-xml] WXMSG_KEEP_HOOK 已设置，保留 hook 不卸载");
    } else {
        std::thread::sleep(Duration::from_secs(2));
        if let Err(error) = wxmsg::unload() {
            eprintln!("unload 失败: {error}");
            std::process::exit(1);
        }
    }
    std::process::exit(exit_code);
}
