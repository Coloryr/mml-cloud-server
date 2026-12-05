//! 每个客户端单独存储；差异更新在副本验证并检查配额后提交。
//!
//! 模块分工：
//! - 本文件：请求分发、用量与配额、共享类型
//! - `recover.rs`：启动时的布局迁移与中断恢复
//! - `meta.rs`：元数据缓存（存档清单、配置、备份、实例状态）
//! - `instance.rs` / `mods.rs` / `saves.rs` / `configs.rs` / `legacy.rs`：按动作分组
//! - `util.rs`：路径换算、请求头解码、JSON 读写

use crate::Config;
use crate::cloud::{Error, Manifest, Result, World, archive, revision, sha1};
use crate::names::i18_items::error_type::{ErrorType, FileSystemErrorData};
use axum::http::HeaderMap;
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{Arc, Once},
};
use uuid::Uuid;

use util::*;

/// HTTP 响应内容。
pub(super) enum Reply {
    /// ColorMC JSON 返回值。
    Json(Value),
    /// 成功下载时的 ZIP。
    Zip(Vec<u8>),
    /// 原样返回的字节；模组 / 资源包单文件用。
    Bytes(Vec<u8>),
    /// 直接流式回传的磁盘文件；备份包与单个文件走这条，不进内存。
    File(PathBuf),
}

/// 请求体：HTTP 层先整份落到临时文件，大请求不经过内存。
pub(super) enum Body {
    /// 没有请求体。
    Empty,
    /// 已经落盘的请求体，按路径读写。
    File(PathBuf),
}

impl Body {
    /// 请求体是不是空的。
    fn is_empty(&self) -> bool {
        match self {
            Body::Empty => true,
            Body::File(path) => path.metadata().map(|meta| meta.len()).unwrap_or(0) == 0,
        }
    }

    /// 请求体字节数。
    fn len(&self) -> Result<u64> {
        match self {
            Body::Empty => Ok(0),
            Body::File(path) => Ok(path.metadata()?.len()),
        }
    }

    /// 读完整个请求体；只给清单这类小请求用，超过上限直接拒绝。
    fn read(&self) -> Result<Vec<u8>> {
        match self {
            Body::Empty => Ok(Vec::new()),
            Body::File(path) => {
                if path.metadata()?.len() > crate::cloud::MAX_JSON {
                    return Err(Error::new("err.cloudLimit"));
                }
                Ok(fs::read(path)?)
            }
        }
    }

    /// 把请求体写到目标文件，大请求直接复制，不进内存。
    fn copy_to(&self, target: &Path) -> Result<()> {
        match self {
            Body::Empty => {
                fs::write(target, [])?;
                Ok(())
            }
            Body::File(path) => {
                fs::copy(path, target)?;
                Ok(())
            }
        }
    }

    /// 请求体落盘后的路径；没有请求体时写一个空文件。
    fn path(&self, temp: &Path) -> Result<PathBuf> {
        match self {
            Body::File(path) => Ok(path.clone()),
            Body::Empty => {
                fs::write(temp, [])?;
                Ok(temp.to_path_buf())
            }
        }
    }
}

/// 一个存档的持久化元数据。
#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct SaveInfo {
    /// 存档文件总字节数；老数据为 0，读到补算一次
    #[serde(default)]
    size: u64,
    /// 存档显示名
    name: String,
    /// 覆盖过多少次，1 表示只有当前这份
    revision: u32,
    /// 最近更新时间，UTC
    time: String,
}

/// 一个实例的持久化元数据。
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(super) struct Instance {
    /// 是否开放同步。
    enabled: bool,
    /// 显示名。
    name: String,
    /// 最近配置上传时间。
    time: String,
}

/// 实例配置快照的元数据。
#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct ConfigMeta {
    /// 最近上传时间，UTC。
    time: String,
    /// 文件清单，供差异同步与修订号使用。
    files: Manifest,
    /// 配置文件的字节总数；老数据没有这个字段时为 0，读到就补算一次
    #[serde(default)]
    size: u64,
}

/// 一份存档备份的元数据。
#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct BackupMeta {
    /// 上传时间，UTC。
    time: String,
    /// 用户备注。
    note: String,
    /// 文件清单。
    files: Manifest,
}

/// 已绑定私有数据目录的存储。
pub(super) struct Store {
    /// 数据根目录。
    root: PathBuf,
    /// 阻止两个进程同时写同一数据目录。
    _lock: File,
    /// 各账号目录已用字节：每个请求都扫一遍全盘太慢，按写入增量维护
    usage: std::collections::HashMap<String, u64>,
    /// 实例元数据缓存：读请求只查它，写入时原地更新
    meta: Meta,
}

/// 实例元数据缓存
///
/// 存档列表、文件清单、配置信息这些每次请求都要用的东西都在这里：不在缓存里时
/// 现读一次（顺便算好哈希），之后只查内存。写入路径负责更新对应条目。
#[derive(Default)]
struct Meta {
    /// 实例目录名 → 配置清单
    config: std::collections::HashMap<String, Arc<ConfigMeta>>,
    /// 实例目录名 → 存档 UUID → 存档元数据
    saves: std::collections::HashMap<String, Arc<BTreeMap<String, Arc<SaveMeta>>>>,
    /// 「实例目录名/存档 UUID」→ 历史备份：与文件清单分开存，传备份不用重算哈希
    backups: std::collections::HashMap<String, Arc<Vec<BackupInfo>>>,
    /// instance.json 路径 → 实例状态：每个带 uuid 的请求都要用
    instances: std::collections::HashMap<String, Arc<Instance>>,
}

/// 一份存档在内存里的完整元数据
struct SaveMeta {
    /// 落盘的 save.json
    info: SaveInfo,
    /// 文件清单，相对存档目录
    files: Manifest,
    /// 图标 data URL
    icon: String,
}

/// 一份历史备份的列表项
struct BackupInfo {
    /// 文件名，形如「时间戳.zip」
    name: String,
    /// 压缩包字节数
    size: u64,
    /// 写入时间，UTC
    time: String,
    /// 用户备注
    note: String,
}

/// 旧副本仍待恢复时保留事务目录。
struct Staging(PathBuf);
impl Drop for Staging {
    fn drop(&mut self) {
        if self.0.join("transaction.json").exists() && self.0.join("old").exists() {
            return;
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 替换提交前写入的恢复标记。
#[derive(Serialize, Deserialize)]
struct Transaction {
    /// 相对数据根目录的目标路径。
    target: String,
}

/// 一次请求里各动作组共用的参数
pub(super) struct Call<'a> {
    /// 动作名
    pub(super) action: &'a str,
    /// 请求头
    pub(super) headers: &'a HeaderMap,
    /// 请求体
    pub(super) body: &'a Body,
    /// 账号目录
    pub(super) account: &'a Path,
    /// 这个客户端密钥的配额
    pub(super) quota: u64,
    /// 实例目录
    pub(super) instance: &'a Path,
    /// instance.json 路径
    pub(super) meta_path: &'a Path,
    /// 实例状态
    pub(super) meta: &'a Instance,
}

/// 成功但没有内容的响应
pub(super) fn ok() -> Reply {
    Reply::Json(json!({"res":100}))
}

/// 动作组处理完后的返回值：None 表示不归这一组
pub(super) fn done(reply: Reply) -> Result<Option<Reply>> {
    Ok(Some(reply))
}

impl Store {
    pub(super) fn handle(
        &mut self,
        config: &Config,
        action: &str,
        headers: &HeaderMap,
        body: &Body,
    ) -> Result<Reply> {
        let client = header(headers, "clientkey")?;
        let quota = *config
            .clients
            .get(&client)
            .ok_or_else(|| Error::new("err.cloudAuth"))?;
        let account = self.root.join("accounts").join(sha1(client.as_bytes()));
        fs::create_dir_all(&account)?;
        if let Some(reply) = instance::before(self, &account, quota, action)? {
            return Ok(reply);
        }
        let uuid = Uuid::parse_str(&header(headers, "uuid")?)
            .map_err(|_| Error::new("err.cloudProtocol"))?;
        let instance = account.join(uuid.to_string());
        let meta_path = instance.join("instance.json");
        let meta: Instance = (*self.instance_of(&meta_path)?).clone();
        let call = Call {
            action,
            headers,
            body,
            account: &account,
            quota,
            instance: &instance,
            meta_path: &meta_path,
            meta: &meta,
        };
        if let Some(reply) = instance::handle(self, &call)? {
            return Ok(reply);
        }
        if !meta.enabled {
            return Err(Error::new("err.cloudNotEnabled"));
        }
        if let Some(reply) = mods::handle(self, &call)? {
            return Ok(reply);
        }
        if let Some(reply) = saves::handle(self, &call)? {
            return Ok(reply);
        }
        if let Some(reply) = configs::handle(self, &call)? {
            return Ok(reply);
        }
        legacy::handle(self, &call)
    }

    /// 预热所有账号的用量缓存：启动时扫一遍，省得第一次查询卡两秒
    ///
    /// 扫不到的账号跳过，下次真的用到时再补。
    pub(super) fn warm_usage(&mut self) {
        let accounts = self.root.join("accounts");
        let Ok(entries) = fs::read_dir(&accounts) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = entry.path();
            let key = path.to_string_lossy().into_owned();
            if self.usage.contains_key(&key) {
                continue;
            }
            if let Ok(used) = archive::disk_usage(&path) {
                self.usage.insert(key, used);
            }
        }
    }

    /// 账号目录已用字节，第一次用时扫一遍，之后走缓存
    fn usage_of(&mut self, account: &Path) -> Result<u64> {
        let key = account.to_string_lossy().into_owned();
        if let Some(value) = self.usage.get(&key) {
            return Ok(*value);
        }
        let value = archive::disk_usage(account)?;
        self.usage.insert(key, value);
        Ok(value)
    }

    /// 按实际写入的旧 / 新字节数调整缓存；没缓存过就等下次用到再扫
    fn adjust_usage(&mut self, account: &Path, old: u64, new: u64) {
        let key = account.to_string_lossy().into_owned();
        if let Some(used) = self.usage.get(&key) {
            let next = used.saturating_sub(old).saturating_add(new);
            self.usage.insert(key, next);
        }
    }

    /// 删除一批文件后让缓存的用量失效，下次用到时重新扫
    fn invalidate_usage(&mut self, account: &Path) {
        self.usage.remove(&account.to_string_lossy().into_owned());
    }

    fn check_quota(&mut self, account: &Path, quota: u64, old: u64, new: u64) -> Result<()> {
        let key = account.to_string_lossy().into_owned();
        let used = self.usage_of(account)?;
        let mut next = used.saturating_sub(old).saturating_add(new);
        if next > quota {
            // 缓存是增量维护的，可能差几个字节：超了就以磁盘为准再判一次
            next = archive::disk_usage(account)?
                .saturating_sub(old)
                .saturating_add(new);
            if next > quota {
                return Err(Error::new("err.cloudQuota"));
            }
        }
        self.usage.insert(key, next);
        Ok(())
    }
}

mod configs;
mod instance;
mod legacy;
mod meta;
mod mods;
mod recover;
mod saves;
mod util;

#[cfg(test)]
#[path = "../../tests/unit/store_tests.rs"]
mod tests;
