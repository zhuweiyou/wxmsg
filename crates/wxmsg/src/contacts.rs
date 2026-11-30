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
}
