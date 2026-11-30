//! wxmsg 宿主与注入 DLL 之间的命名管道帧协议。
//!
//! 帧格式：`u32 body_len` + `u8 kind` + payload（小端）。
//! 两个单向管道：宿主 -> DLL 为 `_send`，DLL -> 宿主为 `_recv`。

pub const KIND_SEND: u8 = 1;
pub const KIND_STOP: u8 = 2;
pub const KIND_SEND_IMAGE: u8 = 3;
pub const KIND_SEND_VIDEO: u8 = 4;
pub const KIND_SEND_XML: u8 = 5;
pub const KIND_READY: u8 = 10;
pub const KIND_ERROR: u8 = 11;
pub const KIND_RECV: u8 = 12;
pub const KIND_ACK: u8 = 13;
pub const KIND_STOPPED: u8 = 14;

pub const MAX_FRAME: usize = 8 * 1024 * 1024;

pub fn encode_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let body_len = 1 + payload.len();
    let mut frame = Vec::with_capacity(4 + body_len);
    frame.extend_from_slice(&(body_len as u32).to_le_bytes());
    frame.push(kind);
    frame.extend_from_slice(payload);
    frame
}

/// 从缓冲区取出一个完整帧；数据不足返回 None，帧非法时清空缓冲区。
pub fn parse_frame(buffer: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    if buffer.len() < 4 {
        return None;
    }
    let length = u32::from_le_bytes(buffer[..4].try_into().ok()?) as usize;
    if length == 0 || length > MAX_FRAME {
        buffer.clear();
        return None;
    }
    if buffer.len() < 4 + length {
        return None;
    }
    let kind = buffer[4];
    let payload = buffer[5..4 + length].to_vec();
    buffer.drain(..4 + length);
    Some((kind, payload))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendMessage {
    pub id: u64,
    pub wxid: Vec<u8>,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendImageMessage {
    pub id: u64,
    pub wxid: Vec<u8>,
    pub path: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendVideoMessage {
    pub id: u64,
    pub wxid: Vec<u8>,
    pub path: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendXmlMessage {
    pub id: u64,
    pub wxid: Vec<u8>,
    pub from_wxid: Vec<u8>,
    pub xml: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecvMessage {
    pub msg_type: i32,
    pub timestamp: u64,
    pub msg_id: u64,
    pub from: Vec<u8>,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AckMessage {
    pub id: u64,
    pub ok: bool,
    pub status0: u8,
}

pub fn encode_send(message: &SendMessage) -> Vec<u8> {
    let mut payload = Vec::with_capacity(8 + 4 + 4 + message.wxid.len() + message.content.len());
    put_u64(&mut payload, message.id);
    put_u32(&mut payload, message.wxid.len() as u32);
    put_u32(&mut payload, message.content.len() as u32);
    payload.extend_from_slice(&message.wxid);
    payload.extend_from_slice(&message.content);
    encode_frame(KIND_SEND, &payload)
}

pub fn decode_send(payload: &[u8]) -> Option<SendMessage> {
    let mut reader = Reader::new(payload);
    let id = reader.u64()?;
    let wxid_len = reader.u32()? as usize;
    let content_len = reader.u32()? as usize;
    if wxid_len == 0 || wxid_len > 1024 || content_len > 1_000_000 {
        return None;
    }
    let wxid = reader.bytes(wxid_len)?.to_vec();
    let content = reader.bytes(content_len)?.to_vec();
    Some(SendMessage { id, wxid, content })
}

pub fn encode_send_image(message: &SendImageMessage) -> Vec<u8> {
    let mut payload = Vec::with_capacity(8 + 4 + 4 + message.wxid.len() + message.path.len());
    put_u64(&mut payload, message.id);
    put_u32(&mut payload, message.wxid.len() as u32);
    put_u32(&mut payload, message.path.len() as u32);
    payload.extend_from_slice(&message.wxid);
    payload.extend_from_slice(&message.path);
    encode_frame(KIND_SEND_IMAGE, &payload)
}

pub fn decode_send_image(payload: &[u8]) -> Option<SendImageMessage> {
    let mut reader = Reader::new(payload);
    let id = reader.u64()?;
    let wxid_len = reader.u32()? as usize;
    let path_len = reader.u32()? as usize;
    if wxid_len == 0 || wxid_len > 1024 || path_len == 0 || path_len > 32 * 1024 {
        return None;
    }
    let wxid = reader.bytes(wxid_len)?.to_vec();
    let path = reader.bytes(path_len)?.to_vec();
    Some(SendImageMessage { id, wxid, path })
}

pub fn encode_send_video(message: &SendVideoMessage) -> Vec<u8> {
    let mut payload = Vec::with_capacity(8 + 4 + 4 + message.wxid.len() + message.path.len());
    put_u64(&mut payload, message.id);
    put_u32(&mut payload, message.wxid.len() as u32);
    put_u32(&mut payload, message.path.len() as u32);
    payload.extend_from_slice(&message.wxid);
    payload.extend_from_slice(&message.path);
    encode_frame(KIND_SEND_VIDEO, &payload)
}

pub fn decode_send_video(payload: &[u8]) -> Option<SendVideoMessage> {
    let mut reader = Reader::new(payload);
    let id = reader.u64()?;
    let wxid_len = reader.u32()? as usize;
    let path_len = reader.u32()? as usize;
    if wxid_len == 0 || wxid_len > 1024 || path_len == 0 || path_len > 32 * 1024 {
        return None;
    }
    let wxid = reader.bytes(wxid_len)?.to_vec();
    let path = reader.bytes(path_len)?.to_vec();
    Some(SendVideoMessage { id, wxid, path })
}

pub fn encode_send_xml(message: &SendXmlMessage) -> Vec<u8> {
    let mut payload = Vec::with_capacity(
        8 + 4 + 4 + 4 + message.wxid.len() + message.from_wxid.len() + message.xml.len(),
    );
    put_u64(&mut payload, message.id);
    put_u32(&mut payload, message.wxid.len() as u32);
    put_u32(&mut payload, message.from_wxid.len() as u32);
    put_u32(&mut payload, message.xml.len() as u32);
    payload.extend_from_slice(&message.wxid);
    payload.extend_from_slice(&message.from_wxid);
    payload.extend_from_slice(&message.xml);
    encode_frame(KIND_SEND_XML, &payload)
}

pub fn decode_send_xml(payload: &[u8]) -> Option<SendXmlMessage> {
    let mut reader = Reader::new(payload);
    let id = reader.u64()?;
    let wxid_len = reader.u32()? as usize;
    let from_len = reader.u32()? as usize;
    let xml_len = reader.u32()? as usize;
    if wxid_len == 0
        || wxid_len > 1024
        || from_len == 0
        || from_len > 1024
        || xml_len == 0
        || xml_len > 1_000_000
    {
        return None;
    }
    let wxid = reader.bytes(wxid_len)?.to_vec();
    let from_wxid = reader.bytes(from_len)?.to_vec();
    let xml = reader.bytes(xml_len)?.to_vec();
    Some(SendXmlMessage {
        id,
        wxid,
        from_wxid,
        xml,
    })
}

pub fn encode_recv(message: &RecvMessage) -> Vec<u8> {
    let mut payload =
        Vec::with_capacity(4 + 8 + 8 + 4 + 4 + message.from.len() + message.content.len());
    put_u32(&mut payload, message.msg_type as u32);
    put_u64(&mut payload, message.timestamp);
    put_u64(&mut payload, message.msg_id);
    put_u32(&mut payload, message.from.len() as u32);
    put_u32(&mut payload, message.content.len() as u32);
    payload.extend_from_slice(&message.from);
    payload.extend_from_slice(&message.content);
    encode_frame(KIND_RECV, &payload)
}

pub fn decode_recv(payload: &[u8]) -> Option<RecvMessage> {
    let mut reader = Reader::new(payload);
    let msg_type = reader.u32()? as i32;
    let timestamp = reader.u64()?;
    let msg_id = reader.u64()?;
    let from_len = reader.u32()? as usize;
    let content_len = reader.u32()? as usize;
    if from_len > 1_000_000 || content_len > 1_000_000 {
        return None;
    }
    let from = reader.bytes(from_len)?.to_vec();
    let content = reader.bytes(content_len)?.to_vec();
    Some(RecvMessage {
        msg_type,
        timestamp,
        msg_id,
        from,
        content,
    })
}

pub fn encode_ack(ack: &AckMessage) -> Vec<u8> {
    let mut payload = Vec::with_capacity(10);
    put_u64(&mut payload, ack.id);
    payload.push(ack.ok as u8);
    payload.push(ack.status0);
    encode_frame(KIND_ACK, &payload)
}

pub fn decode_ack(payload: &[u8]) -> Option<AckMessage> {
    let mut reader = Reader::new(payload);
    let id = reader.u64()?;
    let ok = reader.u8()? != 0;
    let status0 = reader.u8()?;
    Some(AckMessage { id, ok, status0 })
}

pub fn encode_error(message: &str) -> Vec<u8> {
    encode_frame(KIND_ERROR, message.as_bytes())
}

pub fn decode_error(payload: &[u8]) -> String {
    String::from_utf8_lossy(payload).into_owned()
}

pub fn encode_ready() -> Vec<u8> {
    encode_frame(KIND_READY, &[])
}

pub fn encode_stopped() -> Vec<u8> {
    encode_frame(KIND_STOPPED, &[])
}

pub fn encode_stop() -> Vec<u8> {
    encode_frame(KIND_STOP, &[])
}

fn put_u32(buffer: &mut Vec<u8>, value: u32) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(buffer: &mut Vec<u8>, value: u64) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn u8(&mut self) -> Option<u8> {
        let bytes = self.bytes(1)?;
        Some(bytes[0])
    }

    fn u32(&mut self) -> Option<u32> {
        let bytes: [u8; 4] = self.bytes(4)?.try_into().ok()?;
        Some(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Option<u64> {
        let bytes: [u8; 8] = self.bytes(8)?.try_into().ok()?;
        Some(u64::from_le_bytes(bytes))
    }

    fn bytes(&mut self, length: usize) -> Option<&'a [u8]> {
        let end = self.position.checked_add(length)?;
        let bytes = self.data.get(self.position..end)?;
        self.position = end;
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let mut buffer = encode_frame(42, b"abc");
        assert_eq!(parse_frame(&mut buffer), Some((42, b"abc".to_vec())));
        assert!(buffer.is_empty());
    }

    #[test]
    fn send_roundtrip() {
        let message = SendMessage {
            id: 7,
            wxid: b"filehelper".to_vec(),
            content: b"hello\nworld".to_vec(),
        };
        let mut frame = encode_send(&message);
        let (kind, payload) = parse_frame(&mut frame).unwrap();
        assert_eq!(kind, KIND_SEND);
        assert_eq!(decode_send(&payload), Some(message));
    }

    #[test]
    fn send_image_roundtrip() {
        let message = SendImageMessage {
            id: 8,
            wxid: b"filehelper".to_vec(),
            path: b"C:\\test.png".to_vec(),
        };
        let mut frame = encode_send_image(&message);
        let (kind, payload) = parse_frame(&mut frame).unwrap();
        assert_eq!(kind, KIND_SEND_IMAGE);
        assert_eq!(decode_send_image(&payload), Some(message));
    }

    #[test]
    fn send_video_roundtrip() {
        let message = SendVideoMessage {
            id: 9,
            wxid: b"filehelper".to_vec(),
            path: b"C:	est.mp4".to_vec(),
        };
        let mut frame = encode_send_video(&message);
        let (kind, payload) = parse_frame(&mut frame).unwrap();
        assert_eq!(kind, KIND_SEND_VIDEO);
        assert_eq!(decode_send_video(&payload), Some(message));
    }

    #[test]
    fn send_xml_roundtrip() {
        let message = SendXmlMessage {
            id: 10,
            wxid: b"filehelper".to_vec(),
            from_wxid: b"wxid_self".to_vec(),
            xml: b"<msg><appmsg><type>5</type></appmsg></msg>".to_vec(),
        };
        let mut frame = encode_send_xml(&message);
        let (kind, payload) = parse_frame(&mut frame).unwrap();
        assert_eq!(kind, KIND_SEND_XML);
        assert_eq!(decode_send_xml(&payload), Some(message));
    }

    #[test]
    fn recv_roundtrip() {
        let message = RecvMessage {
            msg_type: 1,
            timestamp: 123,
            msg_id: 456,
            from: b"wxid_x".to_vec(),
            content: b"hi".to_vec(),
        };
        let mut frame = encode_recv(&message);
        let (kind, payload) = parse_frame(&mut frame).unwrap();
        assert_eq!(kind, KIND_RECV);
        assert_eq!(decode_recv(&payload), Some(message));
    }

    #[test]
    fn ack_roundtrip() {
        let ack = AckMessage {
            id: 9,
            ok: true,
            status0: 1,
        };
        let mut frame = encode_ack(&ack);
        let (kind, payload) = parse_frame(&mut frame).unwrap();
        assert_eq!(kind, KIND_ACK);
        assert_eq!(decode_ack(&payload), Some(ack));
    }
}
