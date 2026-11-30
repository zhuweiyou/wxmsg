fn main() {
    if let Err(error) = wxmsg::inject() {
        eprintln!("inject failed: {error}");
        std::process::exit(1);
    }
    let sql = "SELECT ext_buffer FROM chat_room WHERE username='50346611094@chatroom' LIMIT 1";
    match wxmsg::query_db("contact.db", sql) {
        Ok(json) => {
            println!("QUERY_OK len={} head={}", json.len(), &json[..json.len().min(120)]);
        }
        Err(error) => eprintln!("QUERY_ERR: {error}"),
    }
    let _ = wxmsg::unload();
}
