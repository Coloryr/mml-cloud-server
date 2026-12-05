//! 存储型云同步：把实例配置与存档按文件放到网盘目录（OpenList / OneDrive）。
//!
//! 目录约定（以实例的云端 UUID 为根）：
//! - `/mml/sync/<uuid>/config/index.json`：配置索引，相对路径 → SHA1 与体积
//! - `/mml/sync/<uuid>/config/files/<相对路径>`：配置文件，一个文件一次读写
//! - `/mml/sync/<uuid>/meta.json`：实例名等元数据
//! - `/mml/sync/<uuid>/saves/<name>.zip`：每个存档一整包
//!
//! 与 MML 协议的差异：存储端没有差异接口，配置按文件逐个比对上传 / 下载；
//! 存档仍是整包。两种网盘的调用形状不一样，由 `Backend` 归一，同步逻辑只认这一层。

use std::{collections::BTreeMap, path::Path};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::cloud::{
    Error, Quota, Result, archive, onedrive,
    openlist::Client,
};

/// 网盘上放云同步数据的根目录
pub const SYNC_ROOT: &str = "/mml/sync";

/// 实例身份文件：始终参与同步，界面不给取消勾选
///
/// 少了它们，另一台电脑拿到的只是一个没有版本、没有加载器、没有图标的空壳。
pub fn identity_paths() -> [&'static str; 3] {
    ["game.json", "gui_setting.json", "icon.png"]
}

/// 实例同步覆盖的文件与目录，相对实例根目录
///
/// 只收配置与模组；存档由 `saves/` 单独同步。
pub fn config_paths() -> Vec<String> {
    let game = crate::names::names::GAME_DIR;
    // 实例身份文件排在最前：换电脑后要按它们重建版本、加载器、界面设置与图标
    let mut paths: Vec<String> = identity_paths().iter().map(|item| item.to_string()).collect();
    paths.extend(
        [
            "config",
            "defaultconfigs",
            "kubejs",
            "scripts",
            "mods",
            "resourcepacks",
            "datapacks",
            "local",
            "logs",
            "shaderpacks",
            "crash-reports",
            "options.txt",
            "optionsof.txt",
            "servers.dat",
        ]
        .into_iter()
        .map(|item| format!("{game}/{item}")),
    );
    // 加载器与补丁目录在实例根：GTNH 这类整合包换电脑后少了它们起不来
    paths.push("libraries".to_string());
    paths.push("patches".to_string());
    paths
}

/// 云端实例配置的信息
pub struct ConfigFile {
    /// 云端修改时间，RFC3339
    pub time: String,
    /// 全部文件字节数之和
    pub size: u64,
    /// 文件个数
    pub files: u32,
}

/// 一份云端存档
pub struct WorldFile {
    /// 存档目录名
    pub name: String,
    /// 云端修改时间，RFC3339
    pub time: String,
    /// 压缩包字节数
    pub size: u64,
}

/// 存储型云同步的状态
pub struct Status {
    /// 网盘上是否已经有这份实例的目录
    pub enabled: bool,
    /// 已用字节：实例目录下全部云端文件之和，含配置包、元数据与存档
    pub used: u64,
    /// 网盘总容量，单位字节；没有容量信息时为 0
    pub quota: u64,
    /// 云端配置；还没上传时为空
    pub config: Option<ConfigFile>,
    /// 云端存档，按名字排序
    pub worlds: Vec<WorldFile>,
}

/// 网盘上的配置索引，放在 config/index.json：按相对路径记 SHA1 与体积
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct ConfigIndex {
    /// 最近一次上传时间，RFC3339
    time: String,
    /// 相对路径 → 文件信息
    files: BTreeMap<String, ConfigEntry>,
}

/// 索引里的一个文件
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct ConfigEntry {
    /// 文件 SHA1
    sha1: String,
    /// 文件字节数
    size: u64,
}

/// 一个云端存档的元数据
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct SaveDoc {
    /// 存档显示名
    name: String,
    /// 已写入的增量包数量，0 表示只有完整包
    revision: u32,
}

/// 一个云端存档
pub struct RemoteSave {
    /// 存档 UUID
    pub uuid: String,
    /// 显示名
    pub name: String,
    /// 增量包数量
    pub revision: u32,
    /// 完整包字节数
    pub size: u64,
}

/// 网盘上的一份实例目录
pub struct RemoteInstance {
    /// 目录名，即云端实例 UUID
    pub uuid: String,
    /// 实例名，取 `meta.json`
    pub name: String,
}

/// 目录里的一项，两种网盘归一后的形状
struct Entry {
    /// 条目名
    name: String,
    /// 是否目录
    dir: bool,
    /// 文件大小，单位字节；目录为 0
    size: u64,
    /// 修改时间，RFC3339；网盘没给时是空串
    modified: String,
}

/// 存储型同步依赖的网盘客户端
pub enum Backend {
    /// OpenList
    Openlist(Client),
    /// OneDrive
    Onedrive(onedrive::Client),
}

impl Backend {
    /// 该网盘"路径不存在"用的错误键
    fn missing(&self) -> &'static str {
        match self {
            Backend::Openlist(_) => "err.openlistMissing",
            Backend::Onedrive(_) => "err.onedriveMissing",
        }
    }

    /// 这个错误是不是"路径不存在"
    ///
    /// 同步逻辑要区分"目录还没有"与"网络 / 权限出错"：前者当空表，后者必须上抛。
    fn is_missing(&self, error: &Error) -> bool {
        error.key == self.missing()
    }

    async fn list(&self, path: &str) -> Result<Vec<Entry>> {
        match self {
            Backend::Openlist(client) => Ok(client
                .list(path, "")
                .await?
                .nodes
                .into_iter()
                .map(|node| Entry {
                    name: node.name,
                    dir: node.is_dir,
                    size: node.size,
                    modified: node.modified,
                })
                .collect()),
            Backend::Onedrive(client) => Ok(client
                .list(path)
                .await?
                .nodes
                .into_iter()
                .map(|node| Entry {
                    name: node.name,
                    dir: node.is_dir,
                    size: node.size,
                    modified: node.modified,
                })
                .collect()),
        }
    }

    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
        match self {
            Backend::Openlist(client) => client.read(path).await,
            Backend::Onedrive(client) => client.read(path).await,
        }
    }

    async fn put(&self, path: &str, data: Vec<u8>) -> Result<()> {
        match self {
            Backend::Openlist(client) => client.put(path, data).await,
            Backend::Onedrive(client) => client.put(path, data).await,
        }
    }

    async fn remove(&self, path: &str) -> Result<()> {
        match self {
            Backend::Openlist(client) => client.remove(path).await,
            Backend::Onedrive(client) => client.remove(path).await,
        }
    }

    async fn ensure_dir(&self, path: &str) -> Result<()> {
        match self {
            Backend::Openlist(client) => client.ensure_dir(path).await,
            Backend::Onedrive(client) => client.ensure_dir(path).await,
        }
    }

    async fn quota(&self) -> Result<Option<Quota>> {
        match self {
            Backend::Openlist(client) => client.quota().await,
            Backend::Onedrive(client) => client.quota().await,
        }
    }
}

/// 一份网盘上的实例同步目录
pub struct SyncStore {
    /// 已登录的网盘客户端
    backend: Backend,
    /// 实例在网盘上的根路径
    root: String,
}

impl SyncStore {
    /// 绑定一份 OpenList 上的实例目录
    ///
    /// - `client`: 已登录的 OpenList 客户端
    /// - `remote`: 云端实例 UUID，作为网盘目录名
    pub fn openlist(client: Client, remote: &str) -> Self {
        Self::new(Backend::Openlist(client), remote)
    }

    /// 绑定一份 OneDrive 上的实例目录
    ///
    /// - `client`: 已登录的 OneDrive 客户端
    /// - `remote`: 云端实例 UUID，作为网盘目录名
    pub fn onedrive(client: onedrive::Client, remote: &str) -> Self {
        Self::new(Backend::Onedrive(client), remote)
    }

    fn new(backend: Backend, remote: &str) -> Self {
        Self {
            backend,
            root: format!("{SYNC_ROOT}/{remote}"),
        }
    }

    /// 读取同步状态与云端文件列表
    ///
    /// 根目录、`saves`、容量三个请求并发发出：网盘一次往返几百毫秒，串行会拖到几秒。
    pub async fn status(&self) -> Result<Status> {
        let saves = format!("{}/saves", self.root);
        let (root, list, quota, index) = tokio::join!(
            self.backend.list(&self.root),
            self.backend.list(&saves),
            self.backend.quota(),
            self.read_config_index()
        );
        let listing = match root {
            Ok(list) => Some(list),
            Err(error) if self.backend.is_missing(&error) => None,
            Err(error) => return Err(error),
        };
        let enabled = listing.is_some();
        let mut used = 0u64;
        for node in listing.into_iter().flatten() {
            if node.dir {
                continue;
            }
            used = used.saturating_add(node.size);
        }
        let config = match index {
            Ok(index) if !index.files.is_empty() => Some(ConfigFile {
                time: index.time.clone(),
                size: index.files.values().map(|item| item.size).sum(),
                files: index.files.len() as u32,
            }),
            Ok(_) => None,
            Err(error) => return Err(error),
        };
        if let Some(item) = &config {
            used = used.saturating_add(item.size);
        }

        let mut worlds = Vec::new();
        if enabled {
            // 只有目录不存在才算没有存档，网络与权限错误必须交给调用方
            match list {
                Ok(list) => {
                    for node in list {
                        if node.dir {
                            continue;
                        }
                        used = used.saturating_add(node.size);
                        let Some(name) = node.name.strip_suffix(".zip") else {
                            continue;
                        };
                        worlds.push(WorldFile {
                            name: name.to_string(),
                            time: node.modified,
                            size: node.size,
                        });
                    }
                }
                Err(error) if self.backend.is_missing(&error) => {}
                Err(error) => return Err(error),
            }
        }
        worlds.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(Status {
            enabled,
            used,
            quota: quota.ok().flatten().map(|item| item.total).unwrap_or(0),
            config,
            worlds,
        })
    }


    /// 网盘上是否已经有这份实例的目录
    pub async fn exists(&self) -> Result<bool> {
        match self.backend.list(&self.root).await {
            Ok(_) => Ok(true),
            Err(error) if self.backend.is_missing(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// 上传模组 / 资源包的在线信息
    ///
    /// - `bytes`: 实例在线信息文件的原始内容
    pub async fn put_modinfo(&self, bytes: Vec<u8>) -> Result<()> {
        self.backend.ensure_dir(&self.root).await?;
        self.backend
            .put(&format!("{}/modfileinfo.json", self.root), bytes)
            .await
    }

    /// 读取模组 / 资源包的在线信息
    ///
    /// # 返回值
    ///
    /// 在线信息原文；还没上传过时返回 `None`
    pub async fn read_modinfo(&self) -> Result<Option<Vec<u8>>> {
        self.backend
            .read(&format!("{}/modfileinfo.json", self.root))
            .await
    }

    /// 上传文件清单
    ///
    /// - `files`: 模组与资源包的来源清单
    pub async fn put_files(&self, files: &crate::cloud::files::CloudFiles) -> Result<()> {
        self.backend.ensure_dir(&self.root).await?;
        self.backend
            .put(&format!("{}/manifest.json", self.root), files.to_bytes()?)
            .await
    }

    /// 读取文件清单
    ///
    /// # 返回值
    ///
    /// 清单；还没上传过时返回 `None`
    pub async fn read_files(&self) -> Result<Option<crate::cloud::files::CloudFiles>> {
        match self
            .backend
            .read(&format!("{}/manifest.json", self.root))
            .await?
        {
            Some(bytes) => Ok(Some(crate::cloud::files::CloudFiles::from_bytes(&bytes)?)),
            None => Ok(None),
        }
    }

    /// 上传一个没有在线来源的文件
    ///
    /// - `relative`: 相对实例根目录的路径
    /// - `data`: 文件内容
    pub async fn put_stored_file(&self, relative: &str, data: Vec<u8>) -> Result<()> {
        archive::relative_path(relative)?;
        let parent = relative.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
        if !parent.is_empty() {
            self.backend
                .ensure_dir(&format!("{}/files/{parent}", self.root))
                .await?;
        } else {
            self.backend
                .ensure_dir(&format!("{}/files", self.root))
                .await?;
        }
        self.backend
            .put(&format!("{}/files/{relative}", self.root), data)
            .await
    }

    /// 读取一个已上传的文件
    ///
    /// - `relative`: 相对实例根目录的路径
    ///
    /// # 返回值
    ///
    /// 文件内容；不存在时返回 `None`
    pub async fn read_stored_file(&self, relative: &str) -> Result<Option<Vec<u8>>> {
        archive::relative_path(relative)?;
        self.backend
            .read(&format!("{}/files/{relative}", self.root))
            .await
    }

    /// 建立实例目录并写入元数据
    ///
    /// - `name`: 实例名，写进 `meta.json`
    pub async fn create(&self, name: &str) -> Result<()> {
        self.backend.ensure_dir(&self.root).await?;
        self.backend
            .ensure_dir(&format!("{}/saves", self.root))
            .await?;
        self.put_meta(name).await
    }

    /// 配置目录
    fn config_root(&self) -> String {
        format!("{}/config", self.root)
    }

    /// 配置索引路径
    fn config_index(&self) -> String {
        format!("{}/index.json", self.config_root())
    }

    /// 单个配置文件的路径
    fn config_file(&self, relative: &str) -> String {
        format!("{}/files/{relative}", self.config_root())
    }

    /// 读配置索引；还没上传过时返回空索引
    async fn read_config_index(&self) -> Result<ConfigIndex> {
        match self.backend.read(&self.config_index()).await? {
            Some(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
            None => Ok(ConfigIndex::default()),
        }
    }

    /// 写配置索引
    async fn write_config_index(&self, index: &ConfigIndex) -> Result<()> {
        self.backend.ensure_dir(&self.config_root()).await?;
        self.backend
            .put(&self.config_index(), serde_json::to_vec_pretty(index)?)
            .await
    }

    /// 上传一个配置文件
    async fn put_config_file(&self, relative: &str, data: Vec<u8>) -> Result<()> {
        archive::relative_path(relative)?;
        let parent = relative.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
        let dir = if parent.is_empty() {
            format!("{}/files", self.config_root())
        } else {
            format!("{}/files/{parent}", self.config_root())
        };
        self.backend.ensure_dir(&dir).await?;
        self.backend.put(&self.config_file(relative), data).await
    }

    /// 上传实例配置：按文件比对，只传变化的那几个
    ///
    /// - `root`: 本地实例根目录
    /// - `paths`: 需要同步的相对路径，可以是目录或单个文件
    /// - `name`: 实例名，写进 meta.json
    pub async fn upload_config(&self, root: &Path, paths: &[&str], name: &str) -> Result<bool> {
        let manifest = archive::scan_paths(root, paths)?;
        if manifest.is_empty() {
            return Err(Error::new("err.cloudMissing"));
        }
        let remote = self.read_config_index().await?;
        let mut index = ConfigIndex {
            time: Utc::now().to_rfc3339(),
            files: BTreeMap::new(),
        };
        let mut changed = false;
        for (relative, sha1) in &manifest {
            let full = root.join(archive::relative_path(relative)?);
            let size = std::fs::metadata(&full).map(|meta| meta.len()).unwrap_or(0);
            index.files.insert(
                relative.clone(),
                ConfigEntry {
                    sha1: sha1.clone(),
                    size,
                },
            );
            if remote.files.get(relative).map(|item| &item.sha1) == Some(sha1) {
                continue;
            }
            let data = std::fs::read(&full)?;
            self.put_config_file(relative, data).await?;
            changed = true;
        }
        // 云端有、本地没有：从云端删掉
        for relative in remote.files.keys() {
            if manifest.contains_key(relative) {
                continue;
            }
            let _ = self.backend.remove(&self.config_file(relative)).await;
            changed = true;
        }
        self.write_config_index(&index).await?;
        self.put_meta(name).await?;
        Ok(changed)
    }

    /// 只上传选中的文件，云端其它文件保持原样
    ///
    /// - `root`: 本地实例根目录
    /// - `paths`: 选中的相对路径
    /// - `name`: 实例名，写进 meta.json
    pub async fn upload_config_selected(
        &self,
        root: &Path,
        paths: &[&str],
        name: &str,
    ) -> Result<bool> {
        if paths.is_empty() {
            return Ok(false);
        }
        let selected = archive::scan_paths(root, paths)?;
        if selected.is_empty() {
            return Err(Error::new("err.cloudMissing"));
        }
        let mut index = self.read_config_index().await?;
        let mut changed = false;
        for (relative, sha1) in &selected {
            let full = root.join(archive::relative_path(relative)?);
            let size = std::fs::metadata(&full).map(|meta| meta.len()).unwrap_or(0);
            if index.files.get(relative).map(|item| &item.sha1) != Some(sha1) {
                let data = std::fs::read(&full)?;
                self.put_config_file(relative, data).await?;
                changed = true;
            }
            index.files.insert(
                relative.clone(),
                ConfigEntry {
                    sha1: sha1.clone(),
                    size,
                },
            );
        }
        index.time = Utc::now().to_rfc3339();
        self.write_config_index(&index).await?;
        self.put_meta(name).await?;
        Ok(changed)
    }

    /// 下载并应用云端配置：按文件取回，只动变化的那几个
    ///
    /// - `root`: 本地实例根目录
    /// - `backup`: 被覆盖文件的备份父目录
    pub async fn download_config(&self, root: &Path, backup: &Path) -> Result<bool> {
        let index = self.read_config_index().await?;
        if index.files.is_empty() {
            return Err(Error::new("err.cloudMissing"));
        }
        let paths = config_paths();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let local = archive::scan_paths(root, &refs)?;
        // 只在登记过同步的文件上做删除：没传过的目录不能被云端清单顺手清掉
        let synced = crate::cloud::selection::FileSelection::read(root)
            .map(|item| item.synced)
            .unwrap_or_default();
        let backup_dir = backup.join(uuid::Uuid::new_v4().to_string());
        let mut changed = false;
        for (relative, entry) in &index.files {
            if local.get(relative) == Some(&entry.sha1) {
                continue;
            }
            let data = self
                .backend
                .read(&self.config_file(relative))
                .await?
                .ok_or_else(|| Error::new("err.cloudMissing"))?;
            let full = root.join(archive::relative_path(relative)?);
            if full.is_file() {
                let target = backup_dir.join(archive::relative_path(relative)?);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(&full, &target)?;
            }
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&full, data)?;
            changed = true;
        }
        for relative in local.keys() {
            if index.files.contains_key(relative) || !synced.contains_key(relative) {
                continue;
            }
            let full = root.join(archive::relative_path(relative)?);
            if full.is_file() {
                let target = backup_dir.join(archive::relative_path(relative)?);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(&full, &target)?;
                std::fs::remove_file(&full)?;
                changed = true;
            }
        }
        Ok(changed)
    }

    /// 存档目录
    fn save_root(&self) -> String {
        format!("{}/saves", self.root)
    }

    fn save_dir(&self, save: &str) -> String {
        format!("{}/{}", self.save_root(), save)
    }

    /// 读一个存档的元数据，没有时按默认值
    async fn save_doc(&self, save: &str) -> Result<SaveDoc> {
        match self
            .backend
            .read(&format!("{}/save.json", self.save_dir(save)))
            .await?
        {
            Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
            None => Ok(SaveDoc::default()),
        }
    }

    /// 写入存档的完整包，增量序号清零
    ///
    /// - `save`: 存档 UUID
    /// - `name`: 显示名
    /// - `bytes`: 完整包
    ///
    /// # 返回值
    ///
    /// 写入后的增量序号，完整包恒为 0
    pub async fn put_save_base(&self, save: &str, name: &str, bytes: Vec<u8>) -> Result<u32> {
        archive::validate_name(save)?;
        let dir = self.save_dir(save);
        self.backend.ensure_dir(&dir).await?;
        // 覆盖前把旧版本复制一份到 backup/saves/<uuid>/，这就是历史版本
        if let Some(old) = self.backend.read(&format!("{dir}/base.zip")).await? {
            let backup = format!("{}/backup/saves/{save}", self.root);
            self.backend.ensure_dir(&backup).await?;
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|item| item.as_millis() as u64)
                .unwrap_or(0);
            self.backend
                .put(&format!("{backup}/{stamp}.zip"), old)
                .await?;
        }
        self.backend.put(&format!("{dir}/base.zip"), bytes).await?;
        let doc = SaveDoc {
            name: name.to_string(),
            revision: 0,
        };
        self.backend
            .put(&format!("{dir}/save.json"), serde_json::to_vec(&doc)?)
            .await?;
        Ok(0)
    }

    /// 追加一个增量包
    ///
    /// - `save`: 存档 UUID
    /// - `bytes`: 增量包
    ///
    /// # 返回值
    ///
    /// 新写入的增量序号
    pub async fn put_save_delta(&self, save: &str, bytes: Vec<u8>) -> Result<u32> {
        archive::validate_name(save)?;
        let mut doc = self.save_doc(save).await?;
        doc.revision += 1;
        let dir = self.save_dir(save);
        self.backend
            .put(&format!("{dir}/delta-{}.zip", doc.revision), bytes)
            .await?;
        self.backend
            .put(&format!("{dir}/save.json"), serde_json::to_vec(&doc)?)
            .await?;
        Ok(doc.revision)
    }

    /// 列出云端实例下的全部存档
    ///
    /// # 返回值
    ///
    /// 按名字排序的存档列表
    pub async fn list_saves(&self) -> Result<Vec<RemoteSave>> {
        let listing = match self.backend.list(&self.save_root()).await {
            Ok(list) => list,
            Err(error) if self.backend.is_missing(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut list = Vec::new();
        for node in listing {
            if !node.dir {
                continue;
            }
            let doc = self.save_doc(&node.name).await?;
            let size = self
                .backend
                .list(&self.save_dir(&node.name))
                .await
                .map(|files| {
                    files
                        .iter()
                        .find(|file| file.name == "base.zip")
                        .map(|file| file.size)
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            list.push(RemoteSave {
                uuid: node.name.clone(),
                name: if doc.name.is_empty() {
                    node.name
                } else {
                    doc.name
                },
                revision: doc.revision,
                size,
            });
        }
        list.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(list)
    }

    /// 下载存档的完整包
    ///
    /// - `save`: 存档 UUID
    ///
    /// # 返回值
    ///
    /// 完整包字节
    pub async fn pull_save_base(&self, save: &str) -> Result<Vec<u8>> {
        self.backend
            .read(&format!("{}/base.zip", self.save_dir(save)))
            .await?
            .ok_or_else(|| Error::new("err.cloudMissing"))
    }

    /// 下载一个增量包
    ///
    /// - `save`: 存档 UUID
    /// - `revision`: 增量序号，传 0 取最新的
    ///
    /// # 返回值
    ///
    /// 增量包；没有这一版时返回 `None`
    pub async fn pull_save_delta(&self, save: &str, revision: u32) -> Result<Option<Vec<u8>>> {
        let revision = if revision == 0 {
            self.save_doc(save).await?.revision
        } else {
            revision
        };
        if revision == 0 {
            return Ok(None);
        }
        self.backend
            .read(&format!("{}/{}/delta-{revision}.zip", self.save_root(), save))
            .await
    }

    /// 删除一个云端存档
    ///
    /// - `save`: 存档 UUID
    pub async fn delete_save(&self, save: &str) -> Result<()> {
        self.backend
            .remove(&format!("{}/base.zip", self.save_dir(save)))
            .await?;
        let revision = self.save_doc(save).await?.revision;
        for index in 1..=revision {
            let _ = self
                .backend
                .remove(&format!("{}/{save}/delta-{index}.zip", self.save_root()))
                .await;
        }
        let _ = self
            .backend
            .remove(&format!("{}/save.json", self.save_dir(save)))
            .await;
        Ok(())
    }

    /// 删除整个实例的同步目录
    ///
    /// 目录不存在时按成功处理：用户重复点删除不该报错。
    pub async fn delete_instance(&self) -> Result<()> {
        match self.backend.remove(&self.root).await {
            Ok(()) => Ok(()),
            Err(error) if self.backend.is_missing(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// 列出网盘上已有的实例目录
    pub async fn list_instances(&self) -> Result<Vec<RemoteInstance>> {
        let listing = match self.backend.list(SYNC_ROOT).await {
            Ok(list) => list,
            Err(error) if self.backend.is_missing(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut items = Vec::new();
        for node in listing {
            if !node.dir {
                continue;
            }
            let name = match self
                .backend
                .read(&format!("{SYNC_ROOT}/{}/meta.json", node.name))
                .await
            {
                Ok(Some(bytes)) => serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|value| value["Name"].as_str().map(str::to_string))
                    .unwrap_or_else(|| node.name.clone()),
                _ => node.name.clone(),
            };
            items.push(RemoteInstance {
                uuid: node.name,
                name,
            });
        }
        items.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(items)
    }

    async fn put_meta(&self, name: &str) -> Result<()> {
        let meta = serde_json::to_vec(&json!({"Name": name}))?;
        self.backend
            .put(&format!("{}/meta.json", self.root), meta)
            .await
    }
}
