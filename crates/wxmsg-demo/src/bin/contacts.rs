fn main() {
    if let Err(error) = wxmsg::inject() {
        eprintln!("inject failed: {error}");
        std::process::exit(1);
    }
    for attempt in 1..=30 {
        match wxmsg::query_contact("wxid_58ih7lysn0611") {
            Ok(json) => {
                println!(
                    "QUERY_OK attempt={attempt} len={} head={}",
                    json.len(),
                    &json[..json.len().min(120)]
                );
                std::thread::sleep(std::time::Duration::from_secs(60));
                let _ = wxmsg::unload();
                return;
            }
            Err(error) => {
                eprintln!("QUERY_ERR attempt={attempt}: {error}");
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
    }
    let _ = wxmsg::unload();
}
