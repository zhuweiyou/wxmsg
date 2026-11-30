//! 联系人 / 群 / 群成员资料的数据模型。
//!
//! 数据来源按微信版本实现：
//! - 联系人和自己资料：`contact.db` 的 `Contact` 表（微信自有 SQLite 线程只读查询）
//! - 群和群成员：优先走 Weixin 内部的 Contact / Room 对象
//!
//! 这里只定义跨层稳定的数据形状，具体查询由 Hook 后端填充。

use std::fmt;

/// 联系人资料。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContactInfo {
    pub wxid: String,
    pub wx_num: String,
    pub nick: String,
    pub remark: String,
    pub nick_brief: String,
    pub nick_whole: String,
    pub remark_brief: String,
    pub remark_whole: String,
    pub en_brief: String,
    pub en_whole: String,
    pub signature: String,
    pub country: String,
    pub province: String,
    pub city: String,
    pub avatar_min_url: String,
    pub avatar_max_url: String,
    pub sex: i32,
}

/// 群资料。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupInfo {
    pub room_wxid: String,
    pub nick: String,
    pub remark: String,
    pub group_member_num: u32,
    pub group_manager: String,
    pub group_manager_num: u32,
    pub group_manager_list: Vec<String>,
    pub avatar_min_url: String,
    pub avatar_max_url: String,
}

/// 群成员资料。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupMemberInfo {
    pub room_wxid: String,
    pub wxid: String,
    /// 群昵称（群内显示名）。
    pub group_nick: String,
    pub nick: String,
    pub remark: String,
    pub avatar_min_url: String,
    pub avatar_max_url: String,
    pub sex: i32,
}

/// 联系人查询后端。`None` 表示该版本没有可用的查询实现。
pub trait ContactProvider {
    fn contacts(&self) -> Result<Vec<ContactInfo>, ContactError>;
    fn contact(&self, wxid: &str) -> Result<Option<ContactInfo>, ContactError>;
    fn groups(&self) -> Result<Vec<GroupInfo>, ContactError>;
    fn group(&self, room_wxid: &str) -> Result<Option<GroupInfo>, ContactError>;
    fn group_members(&self, room_wxid: &str) -> Result<Vec<GroupMemberInfo>, ContactError>;
    fn group_member(
        &self,
        room_wxid: &str,
        wxid: &str,
    ) -> Result<Option<GroupMemberInfo>, ContactError>;
    fn self_contact(&self) -> Result<Option<ContactInfo>, ContactError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContactError {
    NotConnected,
    LoginRequired,
    DatabaseTimeout,
    QueryRejected(String),
    BackendUnavailable(String),
}

impl fmt::Display for ContactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ContactError::NotConnected => write!(f, "Hook 未连接"),
            ContactError::LoginRequired => write!(f, "微信未登录"),
            ContactError::DatabaseTimeout => write!(f, "联系人数据库查询超时"),
            ContactError::QueryRejected(reason) => write!(f, "联系人查询被拒绝: {reason}"),
            ContactError::BackendUnavailable(reason) => write!(f, "联系人后端不可用: {reason}"),
        }
    }
}

impl std::error::Error for ContactError {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RawChatRoomMember {
    pub wxid: String,
    pub group_nick: String,
}

/// 从 contact.db 的 `chat_room.ext_buffer` 解析成员表。
///
/// 结构为 `ChatroomExtData`：
/// - top-level field 1: repeated `RoomDataUser`
/// - RoomDataUser field 1: userName
/// - RoomDataUser field 2: displayName（群昵称）
pub fn parse_chat_room_members(blob: &[u8]) -> Vec<RawChatRoomMember> {
    let mut members = Vec::new();
    let mut offset = 0usize;
    while offset < blob.len() {
        let Some((tag, next)) = read_varint(blob, offset) else {
            break;
        };
        offset = next;
        let field = tag >> 3;
        let wire = tag & 7;
        if wire != 2 {
            offset = skip_wire(blob, offset, wire);
            if offset >= blob.len() {
                break;
            }
            continue;
        }
        let Some((length, next)) = read_varint(blob, offset) else {
            break;
        };
        offset = next;
        let length = length as usize;
        if offset + length > blob.len() {
            break;
        }
        if field == 1 {
            let member_blob = &blob[offset..offset + length];
            let mut member = RawChatRoomMember::default();
            let mut inner = 0usize;
            while inner < member_blob.len() {
                let Some((inner_tag, next)) = read_varint(member_blob, inner) else {
                    break;
                };
                inner = next;
                let inner_field = inner_tag >> 3;
                let inner_wire = inner_tag & 7;
                if inner_wire != 2 {
                    inner = skip_wire(member_blob, inner, inner_wire);
                    continue;
                }
                let Some((inner_len, next)) = read_varint(member_blob, inner) else {
                    break;
                };
                inner = next;
                let inner_len = inner_len as usize;
                if inner + inner_len > member_blob.len() {
                    break;
                }
                let value = &member_blob[inner..inner + inner_len];
                inner += inner_len;
                match inner_field {
                    1 => member.wxid = String::from_utf8_lossy(value).into_owned(),
                    2 => member.group_nick = String::from_utf8_lossy(value).into_owned(),
                    _ => {}
                }
            }
            if !member.wxid.is_empty() {
                members.push(member);
            }
        }
        offset += length;
    }
    members
}

fn read_varint(data: &[u8], mut offset: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    while offset < data.len() && shift < 64 {
        let byte = data[offset];
        offset += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some((value, offset));
        }
        shift += 7;
    }
    None
}

fn skip_wire(data: &[u8], offset: usize, wire: u64) -> usize {
    match wire {
        0 => read_varint(data, offset).map(|(_, next)| next).unwrap_or(data.len()),
        1 => offset.saturating_add(8).min(data.len()),
        2 => {
            let Some((length, next)) = read_varint(data, offset) else {
                return data.len();
            };
            next.saturating_add(length as usize).min(data.len())
        }
        5 => offset.saturating_add(4).min(data.len()),
        _ => data.len(),
    }
}

/// 对 SQLite 查询结果做行级裁剪；实际查询在 Hook DLL 的微信 SQLite 线程执行。
pub fn normalize_contact_row(wxid: &str, row: &ContactInfo) -> ContactInfo {
    let mut contact = row.clone();
    if contact.wxid.is_empty() {
        contact.wxid = wxid.to_string();
    }
    contact
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_contact_row_uses_requested_wxid_when_missing() {
        let row = ContactInfo {
            nick: "alice".to_string(),
            ..ContactInfo::default()
        };
        let normalized = normalize_contact_row("wxid_alice", &row);
        assert_eq!(normalized.wxid, "wxid_alice");
        assert_eq!(normalized.nick, "alice");
    }

    #[test]
    fn group_member_group_nick_is_independent_from_nick() {
        let member = GroupMemberInfo {
            wxid: "wxid_member".to_string(),
            nick: "global nickname".to_string(),
            group_nick: "group nickname".to_string(),
            ..GroupMemberInfo::default()
        };
        assert_eq!(member.nick, "global nickname");
        assert_eq!(member.group_nick, "group nickname");
    }

    #[test]
    fn parse_chat_room_members_reads_wxid_and_group_nick() {
        // field 1 member: { field1: "wxid_a", field2: "群昵称" }
        let mut member = Vec::new();
        member.push(0x0a);
        member.push(6);
        member.extend_from_slice(b"wxid_a");
        member.push(0x12);
        member.push(9);
        member.extend_from_slice("群昵称".as_bytes());
        let mut blob = Vec::new();
        blob.push(0x0a);
        blob.push(member.len() as u8);
        blob.extend_from_slice(&member);
        let parsed = parse_chat_room_members(&blob);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].wxid, "wxid_a");
        assert_eq!(parsed[0].group_nick, "群昵称");
    }
}
