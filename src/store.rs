//! 每个客户端单独存储；差异更新在副本验证并检查配额后提交。

use crate::Config;
use axum::http::HeaderMap;
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::Utc;
use crate::cloud::{Error, Manifest, Result, World, archive, revision, sha1};
use crate::names::i18_items::error_type::{ErrorType, FileSystemErrorData};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::Once,
};
use uuid::Uuid;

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
#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct Instance {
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

fn remove(path: &Path) -> Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)?;
    } else if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// 配置清单文件名，放在实例根
const CONFIG_MANIFEST: &str = "config.json";
/// 旧布局的配置目录名，只在迁移时读取；新布局的配置项直接在实例根
const CONFIG_DIR: &str = "config";
/// 模组清单文件名
const MODS_MANIFEST: &str = "mods.json";
/// 模组在线信息文件名
const MODINFO_FILE: &str = "modinfo.json";
/// 旧布局的模组 / 资源包本体目录名，只在迁移时读取
const MODS_DIR: &str = "files";

/// 实例身份文件：存在实例根，不放在配置目录里
const IDENTITY_FILES: [&str; 3] = ["game.json", "gui_setting.json", "icon.png"];

/// 一个配置清单键对应的实际文件位置
///
/// 清单键就是实例相对路径，文件直接落在实例根下的同名位置；身份文件不再特殊。
fn config_file(instance: &Path, key: &str) -> PathBuf {
    instance.join(key)
}

/// 清单里各键对应文件的字节数之和
///
/// 配置项散落在实例根，只能按清单累加；扫整棵实例树会把存档和备份也算进来。
fn manifest_size(root: &Path, manifest: &Manifest) -> u64 {
    manifest
        .keys()
        .filter_map(|key| fs::metadata(root.join(key)).ok())
        .map(|meta| meta.len())
        .sum()
}

/// 模组 / 资源包在云端的落盘路径
///
/// 清单里的键是实例相对路径（`.minecraft/mods/a.jar`），存储时去掉游戏目录那层：
/// 同一个实例只可能有一个游戏目录，再套一层没意义。落到实例根，不另开一级目录。
fn mod_file(instance: &Path, relative: &str) -> PathBuf {
    let game = crate::names::names::GAME_DIR;
    let prefix = format!("{game}/");
    let flat = relative.strip_prefix(prefix.as_str()).unwrap_or(relative);
    instance.join(flat)
}

/// 把一个目录树并进另一个目录，同名文件保留已有的
///
/// 两边都有同名目录时递归合并：迁移时 `files/.minecraft/mods` 与 `files/mods` 可能同时存在。
fn move_tree(from: &Path, to: &Path) {
    let _ = fs::create_dir_all(to);
    let Ok(entries) = fs::read_dir(from) else {
        return;
    };
    for entry in entries.flatten() {
        let source = entry.path();
        let target = to.join(entry.file_name());
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if target.exists() {
            if is_dir && target.is_dir() {
                move_tree(&source, &target);
            }
            continue;
        }
        let _ = fs::rename(&source, &target);
    }
}

/// 递归删掉已经空了的目录，还有内容的留着等下次启动再迁
fn remove_empty_tree(path: &Path) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_empty_tree(&entry.path());
        }
    }
    let _ = fs::remove_dir(path);
}

fn header(headers: &HeaderMap, key: &str) -> Result<String> {
    Ok(headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| Error::new("err.cloudProtocol"))?
        .to_string())
}

/// 读取百分号编码的文本请求头，缺省值按空串处理。
fn text(headers: &HeaderMap, key: &str) -> Result<String> {
    let Some(value) = headers.get(key).and_then(|v| v.to_str().ok()) else {
        return Ok(String::new());
    };
    let encoded = format!("{key}={value}");
    Ok(url::form_urlencoded::parse(encoded.as_bytes())
        .next()
        .map(|v| v.1.to_string())
        .unwrap_or_default())
}

fn name(headers: &HeaderMap) -> Result<String> {
    let decoded = text(headers, "name")?;
    archive::validate_name(&decoded)?;
    Ok(decoded)
}

/// 读取存档图标：存档根目录的 icon.png，超过 1 MiB 就不带。
fn icon(files: &Path) -> Result<String> {
    let path = files.join("icon.png");
    if path.metadata().is_ok_and(|meta| meta.len() <= 1024 * 1024) {
        return Ok(STANDARD.encode(fs::read(path)?));
    }
    Ok(String::new())
}

fn load<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    if !path.try_exists()? && path.with_extension("json.old").exists() {
        fs::rename(path.with_extension("json.old"), path)?;
    }
    if !path.try_exists()? {
        return Ok(T::default());
    }
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    crate::replace_file(path, &serde_json::to_vec(value)?)?;
    Ok(())
}

impl Store {
    pub(super) fn new(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        archive::disk_usage(root)?;
        let lock = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(root.join(".lock"))?;
        lock.try_lock().map_err(|_| Error::new("err.cloudBusy"))?;
        fs::create_dir_all(root.join("accounts"))?;
        fs::create_dir_all(root.join("staging"))?;
        let mut store = Self {
            root: root.to_path_buf(),
            _lock: lock,
            usage: std::collections::HashMap::new(),
        };
        store.recover()?;
        store.migrate_configs();
        store.migrate_layout();
        // 启动时把各账号的用量算好：万级文件要一两秒，别让第一次状态查询等这么久
        store.warm_usage();
        Ok(store)
    }

    /// 把旧布局迁成实例根镜像
    ///
    /// 老数据把配置放在 `config/`（更早还有 `config/files/`）、模组本体放在 `files/`
    /// （更早是 `files/.minecraft/`）；新布局里清单键就是实例相对路径，文件直接在实例根。
    /// 每次启动都跑，同名文件一律保留已有的一份，失败不致命。
    fn migrate_layout(&self) {
        let Ok(accounts) = fs::read_dir(self.root.join("accounts")) else {
            return;
        };
        for account in accounts.flatten() {
            let Ok(instances) = fs::read_dir(account.path()) else {
                continue;
            };
            for instance in instances.flatten() {
                if !instance.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let dir = instance.path();
                // 配置：config/files/* 提到 config/*，清单提到实例根
                let config = dir.join(CONFIG_DIR);
                let nested = config.join("files");
                if nested.is_dir() {
                    move_tree(&nested, &config);
                    remove_empty_tree(&nested);
                }
                let old_manifest = config.join(CONFIG_MANIFEST);
                if old_manifest.is_file() && !dir.join(CONFIG_MANIFEST).exists() {
                    let _ = fs::rename(&old_manifest, dir.join(CONFIG_MANIFEST));
                }
                // 身份文件曾在 config 目录里，现在直接在实例根
                for name in IDENTITY_FILES {
                    let source = config.join(name);
                    if source.is_file() && !dir.join(name).exists() {
                        let _ = fs::rename(&source, dir.join(name));
                    }
                }
                // 更早的 files-meta/
                let old_meta = dir.join("files-meta");
                if old_meta.is_dir() {
                    for (from, to) in [
                        ("manifest.json", MODS_MANIFEST),
                        ("modfileinfo.json", MODINFO_FILE),
                    ] {
                        let source = old_meta.join(from);
                        if source.is_file() && !dir.join(to).exists() {
                            let _ = fs::rename(&source, dir.join(to));
                        }
                    }
                    let _ = fs::remove_dir_all(&old_meta);
                }
                // 中间布局：mods/files + mods/*.json
                let mods = dir.join("mods");
                let mod_files = mods.join("files");
                let files = dir.join(MODS_DIR);
                if mod_files.is_dir() {
                    if files.is_dir() {
                        move_tree(&mod_files, &files);
                        remove_empty_tree(&mod_files);
                    } else {
                        let _ = fs::rename(&mod_files, &files);
                    }
                }
                for (from, to) in [
                    ("manifest.json", MODS_MANIFEST),
                    ("modfileinfo.json", MODINFO_FILE),
                ] {
                    let source = mods.join(from);
                    if source.is_file() && !dir.join(to).exists() {
                        let _ = fs::rename(&source, dir.join(to));
                    }
                }
                remove_empty_tree(&mods);
                // 最老的布局把模组放在 files/.minecraft/ 下：先并进 files/，再和 files/* 一起上提
                let game_dir = files.join(crate::names::names::GAME_DIR);
                if game_dir.is_dir() {
                    move_tree(&game_dir, &files);
                    remove_empty_tree(&game_dir);
                }
                // 配置项回到实例根：`.minecraft` 与实例根级的 libraries / patches
                for name in [crate::names::names::GAME_DIR, "libraries", "patches"] {
                    let source = config.join(name);
                    if source.try_exists().unwrap_or(false) {
                        move_tree(&source, &dir.join(name));
                    }
                }
                remove_empty_tree(&config);
                // 模组本体回到实例根：files/mods → mods、files/resourcepacks → resourcepacks
                move_tree(&files, &dir);
                remove_empty_tree(&files);
            }
        }
    }

    /// 把旧版单文件 config.zip 迁成可做差异更新的目录。    ///
    /// 迁移失败时保留原压缩包，下一次启动再试，不影响其它实例。
    fn migrate_configs(&self) {
        let Ok(accounts) = fs::read_dir(self.root.join("accounts")) else {
            return;
        };
        for account in accounts.flatten() {
            if !account.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(instances) = fs::read_dir(account.path()) else {
                continue;
            };
            for instance in instances.flatten() {
                if !instance.file_type().is_ok_and(|kind| kind.is_dir())
                    || Uuid::parse_str(&instance.file_name().to_string_lossy()).is_err()
                {
                    continue;
                }
                let zip = instance.path().join("config.zip");
                if !zip.is_file() {
                    continue;
                }
                let dir = instance.path().join("config");
                let files = dir.join("files");
                let migrated = (|| -> Result<()> {
                    fs::create_dir_all(&files)?;
                    let bytes = fs::read(&zip)?;
                    archive::apply(&files, &bytes, &instance.path().join("migrate-backup"))?;
                    let meta = ConfigMeta {
                        time: Utc::now().to_rfc3339(),
                        files: archive::scan(&files)?,
                        size: archive::disk_usage(&files)?,
                    };
                    fs::write(dir.join("config.json"), serde_json::to_vec(&meta)?)?;
                    Ok(())
                })();
                if migrated.is_ok() {
                    let _ = fs::remove_file(zip);
                }
            }
        }
    }

    fn recover(&self) -> Result<()> {
        for entry in fs::read_dir(self.root.join("staging"))? {
            let path = entry?.path();
            // 已隔离的坏事务不再重试，避免每次启动都失败一次
            if path.extension().and_then(|ext| ext.to_str()) == Some("broken") {
                continue;
            }
            let error = match self.recover_staging(&path) {
                Ok(()) => continue,
                Err(error) => error,
            };
            // 单个坏事务不能拖垮整个服务：改名隔离并保留旧副本，继续恢复其它目录
            let broken = path.with_extension("broken");
            let kept = match fs::rename(&path, &broken) {
                Ok(()) => broken,
                Err(_) => path,
            };
            Self::log_recovery(&self.root, &kept, &error);
        }
        Self::recover_metadata(&self.root.join("accounts"))?;
        Ok(())
    }

    /// 恢复一个事务目录：先把旧副本放回目标，再清理目录。
    fn recover_staging(&self, path: &Path) -> Result<()> {
        if path.join("transaction.json").exists() {
            let transaction: Transaction =
                serde_json::from_slice(&fs::read(path.join("transaction.json"))?)?;
            let relative = Self::transaction_path(&transaction.target)?;
            let target = self.root.join(relative);
            let old = path.join("old");
            if !target.exists() && old.exists() {
                fs::rename(&old, &target)?;
            }
        }
        remove(path)?;
        Ok(())
    }

    /// 恢复失败时写日志；服务端没有启动日志系统，这里按需初始化一次。
    fn log_recovery(root: &Path, path: &Path, error: &Error) {
        static LOG: Once = Once::new();
        LOG.call_once(|| {
            let dir = root.join("logs");
            let _ = fs::create_dir_all(&dir);
            // 日志起不来也要继续恢复，不能因为记日志失败再挂一次
            let _ = crate::log::start(dir);
        });
        let detail = if error.detail.is_empty() {
            error.key.to_string()
        } else {
            error.detail.clone()
        };
        crate::log::error_type(ErrorType::FileSystemError(FileSystemErrorData {
            path: path.to_path_buf(),
            error: detail,
        }));
    }

    fn transaction_path(value: &str) -> Result<PathBuf> {
        let relative = archive::relative_path(value)?;
        let parts: Vec<_> = value.split('/').collect();
        let digest = |s: &str| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit());
        let allowed = match parts.len() {
            4 => parts[3] == "config" || parts[3] == "config.zip",
            5 => parts[3] == "worlds" && digest(parts[4]),
            6 => parts[3] == "backups" && digest(parts[4]) && Uuid::parse_str(parts[5]).is_ok(),
            7 => {
                parts[3] == "worlds"
                    && digest(parts[4])
                    && parts[5] == "backups"
                    && Uuid::parse_str(parts[6]).is_ok()
            }
            _ => false,
        };
        if parts.len() < 4
            || parts[0] != "accounts"
            || !digest(parts[1])
            || Uuid::parse_str(parts[2]).is_err()
            || !allowed
        {
            return Err(Error::new("err.cloudPath"));
        }
        Ok(relative)
    }

    fn recover_metadata(accounts: &Path) -> Result<()> {
        // 只处理账号下实例这一层，存档内允许出现同名文件。
        for account in fs::read_dir(accounts)? {
            let account = account?;
            if !account.file_type()?.is_dir() {
                continue;
            }
            for instance in fs::read_dir(account.path())? {
                let instance = instance?;
                if !instance.file_type()?.is_dir()
                    || Uuid::parse_str(&instance.file_name().to_string_lossy()).is_err()
                {
                    continue;
                }
                let target = instance.path().join("instance.json");
                let old = target.with_extension("json.old");
                if old.exists() {
                    if !target.exists() {
                        fs::rename(&old, &target)?;
                    } else {
                        fs::remove_file(&old)?;
                    }
                }
                let pending = target.with_extension("json.new");
                if pending.exists() {
                    fs::remove_file(pending)?;
                }
            }
        }
        Ok(())
    }

    fn replace(&self, stage: &Staging, source: &Path, target: &Path) -> Result<()> {
        let transaction = Transaction {
            target: target
                .strip_prefix(&self.root)
                .map_err(|_| Error::new("err.cloudPath"))?
                .to_str()
                .ok_or_else(|| Error::new("err.cloudPath"))?
                .replace('\\', "/"),
        };
        let mut marker = File::create(stage.0.join("transaction.json"))?;
        use std::io::Write;
        marker.write_all(&serde_json::to_vec(&transaction)?)?;
        marker.sync_all()?;
        let old = stage.0.join("old");
        if target.exists() {
            fs::rename(target, &old)?;
        }
        if let Err(error) = fs::rename(source, target) {
            if old.exists() {
                fs::rename(&old, target)?;
            }
            fs::remove_file(stage.0.join("transaction.json"))?;
            return Err(error.into());
        }
        // 新副本已提交，启动恢复会清理未删完的旧目录。
        remove(&old)?;
        fs::remove_file(stage.0.join("transaction.json"))?;
        Ok(())
    }

    fn staging(&self) -> Result<Staging> {
        let path = self.root.join("staging").join(Uuid::new_v4().to_string());
        fs::create_dir_all(&path)?;
        Ok(Staging(path))
    }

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
        let ok = || Reply::Json(json!({"res":100}));
        match action {
            "check" => return Ok(ok()),
            "getstate" => {
                // 用量走缓存：全盘扫一遍在万级文件时要两秒，每次状态查询都扫受不了
                return Ok(Reply::Json(
                    json!({"res":100,"use":self.usage_of(&account)?,"size":quota}),
                ));
            }
            "getlist" => {
                let mut list = Vec::new();
                for entry in fs::read_dir(&account)? {
                    let entry = entry?;
                    if entry.file_type()?.is_dir()
                        && Uuid::parse_str(&entry.file_name().to_string_lossy()).is_ok()
                    {
                        let item: Instance = load(&entry.path().join("instance.json"))?;
                        list.push(
                            json!({"UUID":entry.file_name().to_string_lossy(),"Name":item.name}),
                        );
                    }
                }
                return Ok(Reply::Json(json!({"res":100,"list":list})));
            }
            _ => {}
        }
        let uuid = Uuid::parse_str(&header(headers, "uuid")?)
            .map_err(|_| Error::new("err.cloudProtocol"))?;
        let instance = account.join(uuid.to_string());
        let meta_path = instance.join("instance.json");
        let mut meta: Instance = load(&meta_path)?;
        match action {
            "haveuuid" => {
                return Ok(Reply::Json(
                    json!({"res":100,"have":meta.enabled,"time":meta.time}),
                ));
            }
            "startuuid" => {
                meta.enabled = true;
                meta.name = name(headers)?;
                self.check_quota(
                    &account,
                    quota,
                    meta_path.metadata().map(|m| m.len()).unwrap_or(0),
                    serde_json::to_vec(&meta)?.len() as u64,
                )?;
                fs::create_dir_all(&instance)?;
                save(&meta_path, &meta)?;
                return Ok(ok());
            }
            "stopuuid" => {
                if !meta_path.exists() {
                    return Err(Error::new("err.cloudMissing"));
                }
                let old = meta_path.metadata().map(|item| item.len()).unwrap_or(0);
                meta.enabled = false;
                save(&meta_path, &meta)?;
                let new = meta_path.metadata().map(|item| item.len()).unwrap_or(0);
                self.adjust_usage(&account, old, new);
                return Ok(ok());
            }
            "deleteinstance" => {
                // 整份删除云端实例：配置、文件、存档与备份一起清掉
                remove(&instance)?;
                self.invalidate_usage(&account);
                return Ok(ok());
            }
            _ => {}
        }
        if !meta.enabled {
            return Err(Error::new("err.cloudNotEnabled"));
        }
        // 模组 / 资源包：在线来源只记清单，其余文件存到 files/ 下
        if action == "putfiles" {
            let list = crate::cloud::files::CloudFiles::from_bytes(&body.read()?)?;
            let path = instance.join(MODS_MANIFEST);
            let old = path.metadata().map(|meta| meta.len()).unwrap_or(0);
            let bytes = list.to_bytes()?;
            self.check_quota(&account, quota, old, bytes.len() as u64)?;
            save(&path, &list)?;
            return Ok(ok());
        }
        if action == "getfiles" {
            let path = instance.join(MODS_MANIFEST);
            if !path.is_file() {
                return Err(Error::new("err.cloudMissing"));
            }
            return Ok(Reply::Bytes(fs::read(path)?));
        }
        if action == "putmodinfo" {
            let path = instance.join(MODINFO_FILE);
            let old = path.metadata().map(|meta| meta.len()).unwrap_or(0);
            let data = body.read()?;
            serde_json::from_slice::<serde_json::Value>(&data)?;
            self.check_quota(&account, quota, old, data.len() as u64)?;
            let temp = path.with_extension("json.new");
            fs::write(&temp, data)?;
            fs::rename(&temp, &path)?;
            return Ok(ok());
        }
        if action == "getmodinfo" {
            let path = instance.join(MODINFO_FILE);
            if !path.is_file() {
                return Err(Error::new("err.cloudMissing"));
            }
            return Ok(Reply::Bytes(fs::read(path)?));
        }
        if action == "putfile" {
            let relative = archive::relative_path(&text(headers, "path")?)?;
            let target = mod_file(&instance, &relative.to_string_lossy());
            let old = target.metadata().map(|meta| meta.len()).unwrap_or(0);
            self.check_quota(&account, quota, old, body.len()?)?;
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            // 单文件可能有几个 GB：直接复制落盘，不进内存
            let temp = target.with_extension("cloud-tmp");
            body.copy_to(&temp)?;
            fs::rename(&temp, &target)?;
            return Ok(ok());
        }
        if action == "getfile" {
            let relative = archive::relative_path(&text(headers, "path")?)?;
            let target = mod_file(&instance, &relative.to_string_lossy());
            if !target.is_file() {
                return Err(Error::new("err.cloudMissing"));
            }
            // 单个文件可能有几个 GB，按文件流式回传
            return Ok(Reply::File(target));
        }
        if action == "deletefile" {
            let relative = archive::relative_path(&text(headers, "path")?)?;
            let target = mod_file(&instance, &relative.to_string_lossy());
            if target.is_file() {
                fs::remove_file(target)?;
                self.invalidate_usage(&account);
            }
            return Ok(ok());
        }
        // 存档：云端只保留当前最新一份 files/，覆盖前把旧版本打成 zip 放 backup/saves/<uuid>/
        if action == "putbase" || action == "putdelta" {
            let save_uuid = Uuid::parse_str(&text(headers, "save")?)
                .map_err(|_| Error::new("err.cloudPath"))?;
            let dir = instance.join("saves").join(save_uuid.to_string());
            let files = dir.join("files");
            let stage = self.staging()?;
            let staged = stage.0.join("files");
            fs::create_dir_all(&staged)?;
            if files.is_dir() {
                archive::copy_tree(&files, &staged)?;
            }
            if action == "putbase" {
                // 完整包：从空目录开始，等于整份替换
                let _ = fs::remove_dir_all(&staged);
                fs::create_dir_all(&staged)?;
            }
            let upload = body.path(&stage.0.join("body.zip"))?;
            archive::apply_file(&staged, &upload, &stage.0.join("apply-backup"))?;

            let mut info: SaveInfo = load(&dir.join("save.json"))?;
            if action == "putbase" {
                info.name = text(headers, "name")?;
                info.revision = 0;
            }
            info.revision += 1;
            info.time = Utc::now().to_rfc3339();
            info.size = archive::disk_usage(&staged)?;

            // 覆盖前留一份压缩包：其它版本都在这里
            if files.is_dir() {
                let manifest = archive::scan(&files)?;
                if !manifest.is_empty() {
                    let backup = instance
                        .join("backup")
                        .join("saves")
                        .join(save_uuid.to_string());
                    fs::create_dir_all(&backup)?;
                    // 历史备份直接流式写盘：几个 GB 的存档不能整份进内存
                    let name = format!("{}.zip", Utc::now().timestamp_millis());
                    archive::zip_manifest_to(&files, &manifest, &backup.join(name))?;
                }
            }

            self.check_quota(
                &account,
                quota,
                archive::disk_usage(&dir)?,
                archive::disk_usage(&stage.0)?,
            )?;
            fs::create_dir_all(&dir)?;
            self.replace(&stage, &staged, &files)?;
            save(&dir.join("save.json"), &info)?;
            return Ok(Reply::Json(json!({"res":100,"revision":info.revision})));
        }
        if action == "getsaves" {
            let mut list = Vec::new();
            let dir = instance.join("saves");
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if Uuid::parse_str(&name).is_err() {
                        continue;
                    }
                    let mut info: SaveInfo = load(&entry.path().join("save.json"))?;
                    let files = entry.path().join("files");
                    // 老数据没记体积：算一次写回去，之后列表不再全盘扫
                    if info.size == 0 {
                        info.size = archive::disk_usage(&files).unwrap_or(0);
                        let _ = save(&entry.path().join("save.json"), &info);
                    }
                    list.push(json!({
                        "UUID": name,
                        "Name": info.name,
                        "Revision": info.revision,
                        "Time": info.time,
                        "Size": info.size,
                    }));
                }
            }
            return Ok(Reply::Json(json!({"res":100,"list":list})));
        }
        if action == "getsavefiles" {
            let save_uuid = Uuid::parse_str(&text(headers, "save")?)
                .map_err(|_| Error::new("err.cloudPath"))?;
            let files = instance
                .join("saves")
                .join(save_uuid.to_string())
                .join("files");
            if !files.is_dir() {
                return Err(Error::new("err.cloudMissing"));
            }
            return Ok(Reply::Json(json!({"res":100,"list":archive::scan(&files)?})));
        }
        if action == "pullbase" {
            let save_uuid = Uuid::parse_str(&text(headers, "save")?)
                .map_err(|_| Error::new("err.cloudPath"))?;
            let files = instance
                .join("saves")
                .join(save_uuid.to_string())
                .join("files");
            if !files.is_dir() {
                return Err(Error::new("err.cloudMissing"));
            }
            let manifest = archive::scan(&files)?;
            if manifest.is_empty() {
                return Err(Error::new("err.cloudMissing"));
            }
            return Ok(Reply::Zip(archive::zip_manifest(&files, &manifest)?));
        }
        if action == "putbackup" {
            let save_uuid = Uuid::parse_str(&text(headers, "save")?)
                .map_err(|_| Error::new("err.cloudPath"))?;
            let dir = instance
                .join("backup")
                .join("saves")
                .join(save_uuid.to_string());
            fs::create_dir_all(&dir)?;
            // 带包体：客户端把本地存档打包传上来，原样存成一份历史备份。
            // 不带包体：把云端当前版本另存一份，老客户端与界面里的「上传当前存档为备份」走这条
            let name = format!("{}.zip", Utc::now().timestamp_millis());
            let target = dir.join(&name);
            if body.is_empty() {
                let files = instance
                    .join("saves")
                    .join(save_uuid.to_string())
                    .join("files");
                if !files.is_dir() {
                    return Err(Error::new("err.cloudMissing"));
                }
                let manifest = archive::scan(&files)?;
                if manifest.is_empty() {
                    return Err(Error::new("err.cloudMissing"));
                }
                // 几个 GB 的存档直接流式写盘，不进内存
                let temp = dir.join(format!("{name}.part"));
                archive::zip_manifest_to(&files, &manifest, &temp)?;
                fs::rename(&temp, &target)?;
            } else {
                // 客户端传上来的包可能有几个 GB：先存成一份，只读目录结构校验
                let temp = dir.join(format!("{name}.part"));
                let upload = body.path(&temp)?;
                archive::validate_zip_file(&upload)?;
                if upload != target {
                    fs::copy(&upload, &target)?;
                }
                if temp.exists() {
                    let _ = fs::remove_file(&temp);
                }
            }
            let size = target.metadata()?.len();
            return Ok(Reply::Json(json!({"res":100,"name":name,"size":size})));
        }
        if action == "listbackups" {
            let save_uuid = Uuid::parse_str(&text(headers, "save")?)
                .map_err(|_| Error::new("err.cloudPath"))?;
            let dir = instance
                .join("backup")
                .join("saves")
                .join(save_uuid.to_string());
            let mut list = Vec::new();
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".zip") {
                        continue;
                    }
                    let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                    list.push(json!({"Name": name, "Size": size}));
                }
            }
            return Ok(Reply::Json(json!({"res":100,"list":list})));
        }
        if action == "pullbackup" || action == "deletebackup" {
            let save_uuid = Uuid::parse_str(&text(headers, "save")?)
                .map_err(|_| Error::new("err.cloudPath"))?;
            let name = text(headers, "backup")?;
            archive::validate_name(name.trim_end_matches(".zip"))?;
            let file = instance
                .join("backup")
                .join("saves")
                .join(save_uuid.to_string())
                .join(&name);
            if !file.is_file() {
                return Err(Error::new("err.cloudMissing"));
            }
            if action == "pullbackup" {
                return Ok(Reply::File(file));
            }
            fs::remove_file(file)?;
            self.invalidate_usage(&account);
            return Ok(ok());
        }
        if action == "deletesave" {
            let save_uuid = Uuid::parse_str(&text(headers, "save")?)
                .map_err(|_| Error::new("err.cloudPath"))?;
            let dir = instance.join("saves").join(save_uuid.to_string());
            if dir.is_dir() {
                fs::remove_dir_all(dir)?;
            }
            let backup = instance
                .join("backup")
                .join("saves")
                .join(save_uuid.to_string());
            if backup.is_dir() {
                fs::remove_dir_all(backup)?;
            }
            self.invalidate_usage(&account);
            return Ok(ok());
        }
        if action == "getconfiginfo" {
            let manifest = instance.join(CONFIG_MANIFEST);
            let mut config_meta: ConfigMeta = load(&manifest)?;
            if config_meta.files.is_empty() {
                return Err(Error::new("err.cloudMissing"));
            }
            // 老数据没记体积：按清单累加一次写回去，之后查询不再逐个文件统计
            if config_meta.size == 0 {
                config_meta.size = manifest_size(&instance, &config_meta.files);
                fs::write(&manifest, serde_json::to_vec(&config_meta)?)?;
            }
            // 身份文件是新建实例时启动器自己传的：只有它们说明还没有人传过配置，
            // 界面据 "owned" 决定「下载配置」能不能点
            let owned = config_meta
                .files
                .keys()
                .filter(|key| !IDENTITY_FILES.contains(&key.as_str()))
                .count();
            return Ok(Reply::Json(json!({
                "res": 100,
                "time": config_meta.time,
                "size": config_meta.size,
                "files": config_meta.files.len(),
                "owned": owned,
                "revision": revision(&config_meta.files),
            })));
        }
        if action == "getconfigfiles" {
            let config_meta: ConfigMeta = load(&instance.join(CONFIG_MANIFEST))?;
            if config_meta.files.is_empty() {
                return Err(Error::new("err.cloudMissing"));
            }
            return Ok(Reply::Json(json!({"res":100,"list":config_meta.files})));
        }
        if action == "putconfig" {
            let manifest = instance.join(CONFIG_MANIFEST);
            let current: ConfigMeta = load(&manifest)?;
            if let Some(expected) = headers.get("if-match").and_then(|v| v.to_str().ok())
                && expected != revision(&current.files)
            {
                return Err(Error::new("err.cloudConflict"));
            }
            let stage = self.staging()?;
            // 配置项散落在实例根，不能整目录替换：按当前清单把已有文件拷进暂存树再应用差异
            let tree = stage.0.join("tree");
            fs::create_dir_all(&tree)?;
            for key in current.files.keys() {
                let source = config_file(&instance, key);
                if !source.is_file() {
                    continue;
                }
                let target = tree.join(archive::relative_path(key)?);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&source, &target)?;
            }
            let upload = body.path(&stage.0.join("body.zip"))?;
            archive::apply_file(&tree, &upload, &stage.0.join("apply-backup"))?;
            let files = archive::scan(&tree)?;
            let size = manifest_size(&tree, &files);
            let config_meta = ConfigMeta {
                time: Utc::now().to_rfc3339(),
                files,
                size,
            };
            self.check_quota(
                &account,
                quota,
                manifest_size(&instance, &current.files),
                config_meta.size,
            )?;
            // 逐文件搬回实例根。清单最后写：中途失败时旧清单仍指向完整的一份
            for key in config_meta.files.keys() {
                let target = instance.join(archive::relative_path(key)?);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::rename(tree.join(archive::relative_path(key)?), target)?;
            }
            for key in current.files.keys() {
                if config_meta.files.contains_key(key) {
                    continue;
                }
                let target = instance.join(archive::relative_path(key)?);
                if target.is_file() {
                    fs::remove_file(target)?;
                }
            }
            fs::write(&manifest, serde_json::to_vec(&config_meta)?)?;
            meta.time = config_meta.time.clone();
            save(&meta_path, &meta)?;
            return Ok(Reply::Json(json!({"res":100,"time":config_meta.time})));
        }
        if action == "pullconfig" {
            let config_meta: ConfigMeta = load(&instance.join(CONFIG_MANIFEST))?;
            if config_meta.files.is_empty() {
                return Err(Error::new("err.cloudMissing"));
            }
            let local: Manifest = if body.is_empty() {
                Manifest::new()
            } else {
                serde_json::from_slice(&body.read()?)?
            };
            return match archive::delta_where(&config_meta.files, &local, |key| {
                Ok(config_file(&instance, key))
            })? {
                Some(bytes) => Ok(Reply::Zip(bytes)),
                None => Ok(Reply::Json(json!({"res":103}))),
            };
        }
        let worlds = instance.join("worlds");
        fs::create_dir_all(&worlds)?;
        if action == "getworldlist" {
            let mut list = Vec::new();
            for entry in fs::read_dir(&worlds)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    list.push(self.world(&instance, &entry.path())?);
                }
            }
            list.sort_by(|a, b| a.name.cmp(&b.name));
            return Ok(Reply::Json(json!({"res":100,"list":list})));
        }
        let name = name(headers)?;
        let world_key = sha1(name.as_bytes());
        let target = worlds.join(&world_key);
        let files = target.join("files");
        let backup_root = instance.join("backups").join(&world_key);
        match action {
            "getworldfiles" => {
                if !target.is_dir() {
                    return Err(Error::new("err.cloudMissing"));
                }
                Ok(Reply::Json(
                    json!({"res":100,"list":archive::scan(&files)?}),
                ))
            }
            "getworldbackups" => {
                if !target.is_dir() {
                    return Err(Error::new("err.cloudMissing"));
                }
                Ok(Reply::Json(json!({
                    "res": 100,
                    "list": self.backups(&backup_root)?,
                })))
            }
            "putworldbackup" => {
                if !target.is_dir() {
                    return Err(Error::new("err.cloudMissing"));
                }
                let stage = self.staging()?;
                let backup = stage.0.join("backup");
                let upload = body.path(&stage.0.join("body.zip"))?;
            archive::apply_file(&backup.join("files"), &upload, &stage.0.join("apply-backup"))?;
                let manifest = archive::scan(&backup.join("files"))?;
                if manifest.is_empty() {
                    return Err(Error::new("err.cloudArchive"));
                }
                let info = BackupMeta {
                    time: Utc::now().to_rfc3339(),
                    note: text(headers, "note")?,
                    files: manifest,
                };
                fs::write(backup.join("backup.json"), serde_json::to_vec(&info)?)?;
                self.check_quota(&account, quota, 0, archive::disk_usage(&backup)?)?;
                let id = Uuid::new_v4();
                let dest = backup_root.join(id.to_string());
                fs::create_dir_all(&backup_root)?;
                self.replace(&stage, &backup, &dest)?;
                let saved = dest.join("files");
                Ok(Reply::Json(json!({"res":100,"backup":{
                    "Id": id.to_string(),
                    "Time": info.time,
                    "Note": info.note,
                    "Size": archive::disk_usage(&saved)?,
                    "Files": info.files.len(),
                    "Icon": icon(&saved)?,
                }})))
            }
            "pullworldbackup" => {
                let (dir, info) = self.backup(&backup_root, &text(headers, "backup")?)?;
                // 元数据丢失时按缺失处理，不能拿空清单去删本地存档
                if info.files.is_empty() {
                    return Err(Error::new("err.cloudMissing"));
                }
                // 老客户端不带本地清单，按空清单返回整包，与旧行为一致
                let local: Manifest = if body.is_empty() {
                    Manifest::new()
                } else {
                    serde_json::from_slice(&body.read()?)?
                };
                match archive::delta(&dir.join("files"), &info.files, &local)? {
                    Some(bytes) => Ok(Reply::Zip(bytes)),
                    None => Ok(ok()),
                }
            }
            "deleteworldbackup" => {
                let (dir, _) = self.backup(&backup_root, &text(headers, "backup")?)?;
                fs::remove_dir_all(dir)?;
                self.invalidate_usage(&account);
                Ok(ok())
            }
            "putworld" => {
                let current = archive::scan(&files)?;
                if let Some(expected) = headers.get("if-match").and_then(|v| v.to_str().ok())
                    && expected != revision(&current)
                {
                    return Err(Error::new("err.cloudConflict"));
                }
                let stage = self.staging()?;
                let new_world = stage.0.join("world");
                archive::copy_tree(&files, &new_world.join("files"))?;
                let upload = body.path(&stage.0.join("body.zip"))?;
            archive::apply_file(&new_world.join("files"), &upload, &stage.0.join("backup"))?;
                let info = World {
                    name,
                    time: Utc::now().to_rfc3339(),
                    icon: String::new(),
                    files: Manifest::new(),
                    size: 0,
                    backups: 0,
                };
                fs::write(new_world.join("world.json"), serde_json::to_vec(&info)?)?;
                self.check_quota(
                    &account,
                    quota,
                    archive::disk_usage(&target)?,
                    archive::disk_usage(&new_world)?,
                )?;
                self.replace(&stage, &new_world, &target)?;
                Ok(ok())
            }
            "pullworld" => {
                if !target.is_dir() {
                    return Err(Error::new("err.cloudMissing"));
                }
                let local: Manifest = serde_json::from_slice(&body.read()?)?;
                let current = archive::scan(&files)?;
                match archive::delta(&files, &current, &local)? {
                    Some(bytes) => Ok(Reply::Zip(bytes)),
                    None => Ok(Reply::Json(json!({"res":103}))),
                }
            }
            "deleteworld" => {
                if !target.is_dir() {
                    return Err(Error::new("err.cloudMissing"));
                }
                fs::remove_dir_all(target)?;
                if backup_root.is_dir() {
                    fs::remove_dir_all(&backup_root)?;
                }
                self.invalidate_usage(&account);
                Ok(ok())
            }
            _ => Err(Error::new("err.cloudProtocol")),
        }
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

    fn world(&self, instance: &Path, path: &Path) -> Result<World> {
        let mut world: World = serde_json::from_slice(&fs::read(path.join("world.json"))?)?;
        let files = path.join("files");
        world.files = archive::scan(&files)?;
        world.size = archive::disk_usage(&files)?;
        let key = path.file_name().unwrap_or_default();
        world.backups = Self::backup_count(&instance.join("backups").join(key));
        world.icon = icon(&files)?;
        Ok(world)
    }

    fn backup_count(dir: &Path) -> u32 {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| {
                        entry.file_type().is_ok_and(|kind| kind.is_dir())
                            && Uuid::parse_str(&entry.file_name().to_string_lossy()).is_ok()
                    })
                    .count() as u32
            })
            .unwrap_or(0)
    }

    fn backups(&self, dir: &Path) -> Result<Vec<Value>> {
        let mut list = Vec::new();
        if !dir.is_dir() {
            return Ok(list);
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir()
                || Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err()
            {
                continue;
            }
            let meta: BackupMeta = load(&entry.path().join("backup.json"))?;
            let files = entry.path().join("files");
            list.push(json!({
                "Id": entry.file_name().to_string_lossy(),
                "Time": meta.time,
                "Note": meta.note,
                "Size": archive::disk_usage(&files)?,
                "Files": meta.files.len(),
                "Icon": icon(&files)?,
            }));
        }
        list.sort_by(|left, right| {
            right["Time"]
                .as_str()
                .unwrap_or("")
                .cmp(left["Time"].as_str().unwrap_or(""))
        });
        Ok(list)
    }

    fn backup(&self, root: &Path, id: &str) -> Result<(PathBuf, BackupMeta)> {
        let id = Uuid::parse_str(id).map_err(|_| Error::new("err.cloudPath"))?;
        let dir = root.join(id.to_string());
        if !dir.is_dir() {
            return Err(Error::new("err.cloudMissing"));
        }
        let meta: BackupMeta = load(&dir.join("backup.json"))?;
        Ok((dir, meta))
    }
}

#[cfg(test)]
#[path = "../tests/unit/store_tests.rs"]
mod tests;