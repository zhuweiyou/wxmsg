//! 4.2.0.53 Weixin.dll SQLite API 的最小只读封装。
//!
//! 偏移来自 hook_dump 的 DB hook 初始化代码。这里不直接打开数据库；
//! 调用方必须传入微信自己的 SQLite 线程捕获到的 `sqlite3*` 句柄，
//! 并只在 SQLite 所属线程上调用。

use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void};

pub const SQLITE_OPEN_V2: usize = 0x5A50720;
pub const SQLITE_PREPARE: usize = 0x5A40750;
pub const SQLITE_PREPARE_V3: usize = 0x5A55740;
pub const SQLITE_STEP: usize = 0x35C77D0;
pub const SQLITE_DB_HANDLE: usize = 0x5A56090;
pub const SQLITE_FINALIZE: usize = 0x5A40B80;

/// `sqlite3_api_routines` 函数表在 Weixin.dll 4.2.0.53 中的 RVA。
pub const API_ROUTINES_RVA: usize = 0x9B9AF40;
pub const API_INDEX_DB_HANDLE: usize = 55;
pub const API_INDEX_STEP: usize = 100;
pub const API_INDEX_PREPARE: usize = 78;
pub const API_INDEX_PREPARE_V2: usize = 122;
pub const API_INDEX_PREPARE_V3: usize = 228;
pub const SQLITE_COLUMN_COUNT: usize = 0x5A41270;
pub const SQLITE_COLUMN_NAME: usize = 0x5A41900;
pub const SQLITE_COLUMN_TYPE: usize = 0x5A41870;
pub const SQLITE_COLUMN_TEXT: usize = 0x5A41690;
pub const SQLITE_COLUMN_BYTES: usize = 0x5A41380;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_BLOB: c_int = 4;

type Prepare = unsafe extern "system" fn(
    *mut c_void,
    *const c_char,
    c_int,
    *mut *mut c_void,
    *mut *const c_char,
) -> c_int;
type Step = unsafe extern "system" fn(*mut c_void) -> c_int;
type Finalize = unsafe extern "system" fn(*mut c_void) -> c_int;
type ColumnCount = unsafe extern "system" fn(*mut c_void) -> c_int;
type ColumnName = unsafe extern "system" fn(*mut c_void, c_int) -> *const c_char;
type ColumnType = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;
type ColumnText = unsafe extern "system" fn(*mut c_void, c_int) -> *const c_char;
type ColumnBytes = unsafe extern "system" fn(*mut c_void, c_int) -> c_int;

pub struct SqliteApi {
    pub prepare: Prepare,
    pub step: Step,
    pub finalize: Finalize,
    pub column_count: ColumnCount,
    pub column_name: ColumnName,
    pub column_type: ColumnType,
    pub column_text: ColumnText,
    pub column_bytes: ColumnBytes,
}

impl SqliteApi {
    pub unsafe fn from_base(base: usize) -> Option<Self> {
        Some(Self {
            prepare: std::mem::transmute(base + SQLITE_PREPARE),
            step: std::mem::transmute(base + SQLITE_STEP),
            finalize: std::mem::transmute(base + SQLITE_FINALIZE),
            column_count: std::mem::transmute(base + SQLITE_COLUMN_COUNT),
            column_name: std::mem::transmute(base + SQLITE_COLUMN_NAME),
            column_type: std::mem::transmute(base + SQLITE_COLUMN_TYPE),
            column_text: std::mem::transmute(base + SQLITE_COLUMN_TEXT),
            column_bytes: std::mem::transmute(base + SQLITE_COLUMN_BYTES),
        })
    }

    /// 只读打开一个 SQLite 文件。仅作为无法捕获微信现有句柄时的回退；
    /// 优先使用微信自己的连接句柄。
    pub unsafe fn open_readonly(base: usize, path: &str) -> Result<*mut c_void, String> {
        type OpenV2 = unsafe extern "system" fn(
            *const c_char,
            *mut *mut c_void,
            c_int,
            *const c_char,
        ) -> c_int;
        let open: OpenV2 = std::mem::transmute(base + SQLITE_OPEN_V2);
        let path = std::ffi::CString::new(path).map_err(|_| "db path contains NUL".to_string())?;
        let mut db: *mut c_void = std::ptr::null_mut();
        let rc = open(path.as_ptr(), &mut db, 0x1, std::ptr::null()); // READONLY
        if rc != SQLITE_OK || db.is_null() {
            return Err(format!("sqlite3_open_v2 failed rc={rc}"));
        }
        Ok(db)
    }

    /// 执行只读 SQL，返回列名到字符串值的行。
    ///
    /// 注意：必须由持有 `db` 的微信 SQLite 线程调用。
    pub unsafe fn query(
        &self,
        db: *mut c_void,
        sql: &str,
    ) -> Result<Vec<BTreeMap<String, String>>, String> {
        if db.is_null() {
            return Err("sqlite db handle is null".to_string());
        }
        let sql_c = std::ffi::CString::new(sql).map_err(|_| "SQL contains NUL".to_string())?;
        let mut stmt: *mut c_void = std::ptr::null_mut();
        let mut tail: *const c_char = std::ptr::null();
        let rc = (self.prepare)(db, sql_c.as_ptr(), -1, &mut stmt, &mut tail);
        if rc != SQLITE_OK || stmt.is_null() {
            return Err(format!("sqlite3_prepare failed rc={rc}"));
        }

        let mut rows = Vec::new();
        loop {
            let step_rc = (self.step)(stmt);
            if step_rc == SQLITE_DONE {
                break;
            }
            if step_rc != SQLITE_ROW {
                (self.finalize)(stmt);
                return Err(format!("sqlite3_step failed rc={step_rc}"));
            }
            let count = (self.column_count)(stmt);
            let mut row = BTreeMap::new();
            for index in 0..count.max(0) {
                let name_ptr = (self.column_name)(stmt, index);
                let name = if name_ptr.is_null() {
                    format!("column_{index}")
                } else {
                    std::ffi::CStr::from_ptr(name_ptr)
                        .to_string_lossy()
                        .into_owned()
                };
                let text_ptr = (self.column_text)(stmt, index);
                let bytes = (self.column_bytes)(stmt, index).max(0) as usize;
                let column_type = (self.column_type)(stmt, index);
                let value = if text_ptr.is_null() || bytes == 0 {
                    String::new()
                } else {
                    let slice = std::slice::from_raw_parts(text_ptr as *const u8, bytes);
                    if column_type == SQLITE_BLOB {
                        hex_encode(slice)
                    } else {
                        String::from_utf8_lossy(slice).into_owned()
                    }
                };
                row.insert(name, value);
            }
            rows.push(row);
            if rows.len() >= 10_000 {
                (self.finalize)(stmt);
                return Err("sqlite query row limit exceeded".to_string());
            }
        }
        (self.finalize)(stmt);
        Ok(rows)
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
