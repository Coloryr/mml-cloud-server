//! ColorMC 兼容云同步：SHA1 清单、差异压缩包与 HTTP 客户端；
//! 以及 OpenList 只读文件源（登录、目录、下载）。

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::{collections::BTreeMap, fmt, io, path::Path};

pub mod archive;
pub mod backup;
pub mod client;
pub mod files;
pub mod link;
pub mod onedrive;
pub mod openlist;
pub mod saves;
pub mod selection;
pub mod storage;

/// 相对文件名到 SHA1 的映射，排序保证修订号稳定。
pub type Manifest = BTreeMap<String, String>;

/// 客户端标识请求头：服务端只接受带这个头的请求，浏览器直连会被拒
pub const CLIENT_HEADER: &str = "MML";
/// 客户端标识头的值，前缀必须是 `MML/`
pub const CLIENT_VALUE: &str = "MML/0.1";
/// 服务端认可的值前缀
pub const CLIENT_PREFIX: &str = "MML/";

/// 删除清单在压缩包中的保留名字。
pub const DELETE_FILE: &str = "cloud_delete.json";
/// 单个请求压缩包上限，单位字节；只限制一次读进内存的场景。
pub const MAX_ARCHIVE: usize = 256 * 1024 * 1024;
/// 单个请求体上限，单位字节；大备份包按文件流式接收，真正的容量闸门是账户配额。
pub const MAX_UPLOAD: u64 = 16 * 1024 * 1024 * 1024;
/// 一次读进内存的请求体上限，单位字节；清单、在线信息这类 JSON 请求走这条。
pub const MAX_JSON: u64 = 64 * 1024 * 1024;
/// 单个请求解开后的上限，单位字节；防压缩炸弹，与总量分开算。
pub const MAX_PACKAGE: u64 = 1024 * 1024 * 1024;
/// 一份存档或配置的合计上限，单位字节；大存档由客户端分多个包传。
pub const MAX_UNPACKED: u64 = 16 * 1024 * 1024 * 1024;
/// 一份存档或配置的文件数上限。
pub const MAX_FILES: usize = 500_000;

/// 网盘容量
#[derive(Clone, Copy, Debug)]
pub struct Quota {
    /// 已用字节
    pub used: u64,
    /// 总容量字节
    pub total: u64,
}

/// 云同步错误，key 由调用界面翻译，detail 保留原始异常。
#[derive(Debug)]
pub struct Error {
    /// 界面语言表键。
    pub key: &'static str,
    /// 文件系统或 HTTP 的原始异常。
    pub detail: String,
}

impl Error {
    /// 创建没有额外异常文本的协议错误。
    pub fn new(key: &'static str) -> Self {
        Self {
            key,
            detail: String::new(),
        }
    }

    /// 把 ColorMC 返回码转换成界面错误。
    pub fn protocol(code: i64) -> Self {
        Self::new(match code {
            101 => "err.cloudNotEnabled",
            102 => "err.cloudMissing",
            104 => "err.cloudQuota",
            105 => "err.cloudConflict",
            106 => "err.cloudPath",
            107 => "err.cloudArchive",
            108 => "err.cloudBusy",
            300 => "err.cloudAuth",
            500 => "err.cloudIo",
            _ => "err.cloudProtocol",
        })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.key, self.detail)
    }
}
impl std::error::Error for Error {}
impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self {
            key: "err.cloudIo",
            detail: err.to_string(),
        }
    }
}
impl From<zip::result::ZipError> for Error {
    fn from(err: zip::result::ZipError) -> Self {
        Self {
            key: "err.cloudArchive",
            detail: err.to_string(),
        }
    }
}
impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Self {
            key: "err.cloudProtocol",
            detail: err.to_string(),
        }
    }
}
impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        // reqwest 异常可能带 URL；不把密钥放进 URL。
        Self {
            key: "err.cloudNetwork",
            detail: err.without_url().to_string(),
        }
    }
}

/// 云同步操作结果。
pub type Result<T> = std::result::Result<T, Error>;

/// 云端存档元数据，与 ColorMC 的 JSON 字段保持一致。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct World {
    /// 存档 UUID；老布局没有这个字段，缺省为空串。
    #[serde(default, rename = "UUID")]
    pub uuid: String,
    /// saves 下的目录名。
    pub name: String,
    /// 服务器 UTC 更新时间。
    pub time: String,
    /// 可选的 Base64 PNG，缺省为空。
    #[serde(default)]
    pub icon: String,
    /// 完整文件清单；列表请求里留空，见 file_count。
    #[serde(default)]
    pub files: Manifest,
    /// 文件数量：列表只带这个数，不下发整份清单。
    #[serde(default)]
    pub file_count: u32,
    /// 云端展开后的总字节数。
    #[serde(default)]
    pub size: u64,
    /// 已上传的备份份数。
    #[serde(default)]
    pub backups: u32,
}

/// 某份存档在云端的一份完整备份。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Backup {
    /// 备份 id，服务器生成的 UUID。
    pub id: String,
    /// 服务器 UTC 上传时间。
    pub time: String,
    /// 用户填写的备注，缺省为空。
    #[serde(default)]
    pub note: String,
    /// 展开后的总字节数。
    #[serde(default)]
    pub size: u64,
    /// 文件数量。
    #[serde(default)]
    pub files: u32,
    /// 备份里的存档图标，Base64 PNG；没有则为空。
    #[serde(default)]
    pub icon: String,
}

/// 生成小写 SHA1。
///
/// - `bytes`: 要计算的数据
///
/// # 返回值
///
/// 40 位十六进制字符串。
pub fn sha1(bytes: &[u8]) -> String {
    hex(&Sha1::digest(bytes))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 读 JSON 文件，不存在或格式不对时返回 `None`
///
/// - `path`: JSON 文件路径
///
/// # 返回值
///
/// 反序列化结果
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 写 JSON 文件：先写同名 `.tmp` 再改名，写到一半中断也不会留下坏文件
///
/// - `path`: JSON 文件路径，扩展名须为 `.json`
/// - `value`: 要写入的值
///
/// # 返回值
///
/// 序列化或写入失败时返回错误
pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&temp, path)?;
    Ok(())
}

/// 计算清单修订号，用于拒绝覆盖并发更新。
///
/// - `manifest`: 排序后的文件清单
///
/// # 返回值
///
/// 清单 JSON 的 SHA1。
pub fn revision(manifest: &Manifest) -> String {
    sha1(&serde_json::to_vec(manifest).expect("string map"))
}
