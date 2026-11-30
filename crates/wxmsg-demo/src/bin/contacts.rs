fn main() {
    if let Err(error) = wxmsg::inject() {
        eprintln!("inject failed: {error}");
        std::process::exit(1);
    }
    let sql = "SELECT ext_buffer FROM chat_room WHERE username='50346611094@chatroom' LIMIT 1";
    for attempt in 1..=30 {
        match wxmsg::query_db("contact.db", sql) {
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
