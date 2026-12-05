//! HTTP 协议不把密钥放在 URL；所有响应均有大小和时间限制。

use crate::cloud::{Backup, Error, MAX_ARCHIVE, Manifest, Result, World, archive, revision};
use reqwest::{Client as HttpClient, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::Path, time::Duration};
use url::Url;

/// 客户端连接设置，由启动器持久化。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Settings {
    /// 云同步 HTTP 根地址。
    pub server: String,
    /// 服务器共享密钥。
    pub server_key: String,
    /// 客户端独立密钥，必须在服务器授权。
    pub client_key: String,
}

/// 某个云端实例的启用状态与配置时间。
#[derive(Clone, Debug, Deserialize)]
pub struct InstanceState {
    /// 是否启用。
    pub have: bool,
    /// 配置更新时间，UTC。
    #[serde(default)]
    pub time: String,
}

/// 客户端的云端配额。
#[derive(Clone, Debug, Deserialize)]
pub struct Storage {
    /// 已用字节。
    #[serde(rename = "use")]
    pub used: u64,
    /// 总配额，单位字节。
    pub size: u64,
}

/// 云端实例配置（实例同步）的状态。
#[derive(Clone, Debug, Deserialize)]
pub struct ConfigInfo {
    /// 最近上传时间，UTC。
    #[serde(default)]
    pub time: String,
    /// 展开后的总字节数。
    #[serde(default)]
    pub size: u64,
    /// 文件数量。
    #[serde(default)]
    pub files: u32,
    /// 除实例身份文件外由用户上传的条目数：为 0 说明云端只有新建实例时自动传的身份文件
    #[serde(default)]
    pub owned: u32,
    /// 清单修订号，用于拒绝并发覆盖。
    #[serde(default)]
    pub revision: String,
}

/// 云端实例列表里的一条。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RemoteInstance {
    /// 云端实例 UUID。
    #[serde(rename = "UUID")]
    pub uuid: String,
    /// 实例名。
    pub name: String,
}

/// 云端实例的总览
pub struct Snapshot {
    /// 当前客户端已用字节。
    pub used: u64,
    /// 当前客户端配额，单位字节。
    pub quota: u64,
    /// 实例是否开放同步。
    pub enabled: bool,
    /// 云端配置；未启用或还没上传时为空。
    pub config: Option<ConfigInfo>,
    /// 云端存档；未启用时为空。
    pub worlds: Vec<World>,
}

/// 云端的一个存档
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct CloudSave {
    /// 存档 UUID，本地与云端靠它对应
    #[serde(rename = "UUID")]
    pub uuid: String,
    /// 显示名
    #[serde(default)]
    pub name: String,
    /// 增量包数量，0 表示只有完整包
    #[serde(default)]
    pub revision: u32,
    /// 最近更新时间，UTC
    #[serde(default)]
    pub time: String,
    /// 完整包字节数
    #[serde(default)]
    pub size: u64,
}

/// 一个历史备份包
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct CloudBackup {
    /// 文件名，形如 `<时间戳>.zip`
    pub name: String,
    /// 压缩包字节数
    #[serde(default)]
    pub size: u64,
}

/// 含超时与鉴权头的云同步客户端。
pub struct Client {
    /// 规范化后的服务器设置。
    settings: Settings,
    /// 复用连接池。
    http: HttpClient,
}

impl Client {
    /// 校验连接参数并创建客户端。
    ///
    /// - `settings`: 服务器地址与密钥
    ///
    /// # 返回值
    ///
    /// 可发起请求的客户端，非法参数返回配置错误。
    pub fn new(mut settings: Settings) -> Result<Self> {
        settings.server = settings.server.trim().trim_end_matches('/').to_string();
        let url = Url::parse(&settings.server).map_err(|_| Error::new("err.cloudSettings"))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || settings.server_key.is_empty()
            || settings.client_key.is_empty()
        {
            return Err(Error::new("err.cloudSettings"));
        }
        Ok(Self {
            settings,
            http: HttpClient::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(300))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }

    fn request(&self, action: &str, uuid: &str, name: &str) -> RequestBuilder {
        let name: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
        self.http
            .post(format!("{}/{}", self.settings.server, action))
            .header(crate::cloud::CLIENT_HEADER, crate::cloud::CLIENT_VALUE)
            .header("serverkey", &self.settings.server_key)
            .header("clientkey", &self.settings.client_key)
            .header("uuid", uuid)
            .header("name", name)
    }

    async fn response(request: RequestBuilder) -> Result<Vec<u8>> {
        let mut response = request.send().await?;
        if response
            .content_length()
            .is_some_and(|n| n > MAX_ARCHIVE as u64)
        {
            return Err(Error::new("err.cloudLimit"));
        }
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len().saturating_add(chunk.len()) > MAX_ARCHIVE {
                return Err(Error::new("err.cloudLimit"));
            }
            bytes.extend_from_slice(&chunk);
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            let code = value["res"]
                .as_i64()
                .ok_or_else(|| Error::new("err.cloudProtocol"))?;
            if code != 100 && code != 103 {
                return Err(Error::protocol(code));
            }
        } else if !status.is_success() {
            return Err(Error::new("err.cloudNetwork"));
        }
        Ok(bytes)
    }

    async fn json(&self, action: &str, uuid: &str, name: &str) -> Result<Value> {
        Self::json_request(self.request(action, uuid, name)).await
    }

    async fn json_request(request: RequestBuilder) -> Result<Value> {
        Ok(serde_json::from_slice(&Self::response(request).await?)?)
    }

    /// 校验密钥并读取配额。
    ///
    /// # 返回值
    ///
    /// 当前客户端的存储用量。
    pub async fn storage(&self) -> Result<Storage> {
        self.json("check", "", "").await?;
        Ok(serde_json::from_value(
            self.json("getstate", "", "").await?,
        )?)
    }

    /// 列出当前客户端密钥下的全部云端实例。
    ///
    /// # 返回值
    ///
    /// 实例 UUID 与名字；没有实例时为空表。
    pub async fn instances(&self) -> Result<Vec<RemoteInstance>> {
        let value = self.json("getlist", "", "").await?;
        Ok(serde_json::from_value(value["list"].clone())?)
    }

    /// 查询实例启用状态。
    ///
    /// - `uuid`: 云端实例 UUID
    ///
    /// # 返回值
    ///
    /// 启用状态与配置更新时间。
    pub async fn state(&self, uuid: &str) -> Result<InstanceState> {
        Ok(serde_json::from_value(
            self.json("haveuuid", uuid, "").await?,
        )?)
    }

    /// 开启或暂停实例同步，暂停时保留云端数据。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `name`: 实例显示名
    /// - `enabled`: 是否启用
    ///
    /// # 返回值
    ///
    /// 请求成功时返回空结果。
    pub async fn set_enabled(&self, uuid: &str, name: &str, enabled: bool) -> Result<()> {
        self.json(if enabled { "startuuid" } else { "stopuuid" }, uuid, name)
            .await?;
        Ok(())
    }

    /// 获取云端存档列表。
    ///
    /// - `uuid`: 云端实例 UUID
    ///
    /// # 返回值
    ///
    /// 按目录名排序的存档元数据。
    pub async fn worlds(&self, uuid: &str) -> Result<Vec<World>> {
        let value = self.json("getworldlist", uuid, "").await?;
        Ok(serde_json::from_value(value["list"].clone())?)
    }

    /// 读取云端实例配置的元数据。
    ///
    /// - `uuid`: 云端实例 UUID
    ///
    /// # 返回值
    ///
    /// 时间、大小与文件数；云端还没有配置时返回 `err.cloudMissing`。
    pub async fn config_info(&self, uuid: &str) -> Result<ConfigInfo> {
        Ok(serde_json::from_value(
            self.json("getconfiginfo", uuid, "").await?,
        )?)
    }

    /// 读取一份云端实例的总览：配额、配置信息与存档列表。
    ///
    /// - `uuid`: 云端实例 UUID
    pub async fn snapshot(&self, uuid: &str) -> Result<Snapshot> {
        // 状态页一次要问服务端好几件事，并发的部分别串行等
        let (storage, state) = tokio::join!(self.storage(), self.state(uuid));
        let storage = storage?;
        let state = state?;
        let mut config = None;
        let mut worlds = Vec::new();
        if state.have {
            let (info, list) = tokio::join!(self.config_info(uuid), self.saves(uuid));
            config = match info {
                Ok(info) => Some(info),
                Err(error) if error.key == "err.cloudMissing" => None,
                Err(error) => return Err(error),
            };
            // 存档列表按 uuid 索引，映射成旧结构供界面直接用
            worlds = list?
                .into_iter()
                .map(|save| World {
                    uuid: save.uuid,
                    name: save.name,
                    time: save.time,
                    icon: String::new(),
                    files: Manifest::new(),
                    file_count: 0,
                    size: save.size,
                    backups: 0,
                })
                .collect();
        }
        Ok(Snapshot {
            used: storage.used,
            quota: storage.size,
            enabled: state.have,
            config,
            worlds,
        })
    }

    /// 扫描本地实例配置并上传差异。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `root`: 本地实例根目录
    pub async fn upload_instance(&self, uuid: &str, root: &Path) -> Result<bool> {
        let paths = crate::cloud::storage::config_paths();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let manifest = archive::scan_paths(root, &refs)?;
        self.upload_config(uuid, root, &manifest).await
    }

    /// 扫描本地实例配置并下载差异、应用到本地。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `root`: 本地实例根目录
    /// - `backups`: 被覆盖文件的备份父目录
    pub async fn download_instance(&self, uuid: &str, root: &Path, backups: &Path) -> Result<bool> {
        let paths = crate::cloud::storage::config_paths();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let manifest = archive::scan_paths(root, &refs)?;
        self.download_config(uuid, root, backups, &manifest).await
    }

    /// 读取云端实例配置的文件清单。
    ///
    /// - `uuid`: 云端实例 UUID
    ///
    /// # 返回值
    ///
    /// 相对实例根目录的清单；云端还没有配置时返回 `err.cloudMissing`。
    pub async fn config_files(&self, uuid: &str) -> Result<Manifest> {
        let value = self.json("getconfigfiles", uuid, "").await?;
        Ok(serde_json::from_value(value["list"].clone())?)
    }

    /// 把本地实例配置（配置文件与模组）的差异上传到云端。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `root`: 本地实例根目录
    /// - `local`: 本地配置清单，用 `archive::scan_paths` 生成
    ///
    /// # 返回值
    ///
    /// true 表示传输了差异，false 表示内容相同。
    pub async fn upload_config(&self, uuid: &str, root: &Path, local: &Manifest) -> Result<bool> {
        let remote = match self.config_files(uuid).await {
            Ok(manifest) => manifest,
            Err(err) if err.key == "err.cloudMissing" => Manifest::new(),
            Err(err) => return Err(err),
        };
        let Some(bytes) = archive::delta(root, local, &remote)? else {
            return Ok(false);
        };
        Self::response(
            self.request("putconfig", uuid, "")
                .header("if-match", revision(&remote))
                .header("content-type", "application/zip")
                .body(bytes),
        )
        .await?;
        Ok(true)
    }

    /// 只上传选中的本地配置，未选中的保持云端版本。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `root`: 本地实例根目录
    /// - `selected`: 选中的相对路径，来自界面里的配置文件列表
    ///
    /// # 返回值
    ///
    /// true 表示传输了差异，false 表示内容相同。
    pub async fn upload_config_selected(
        &self,
        uuid: &str,
        root: &Path,
        selected: &[String],
    ) -> Result<bool> {
        self.upload_config_selected_with(uuid, root, selected, &|_, _, _| {})
            .await
    }

    /// 只上传选中的本地配置，并把进度回调出来
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `root`: 本地实例根目录
    /// - `selected`: 选中的相对路径，来自界面里的配置文件列表
    /// - `progress`: 进度回调，参数是阶段 / 已完成 / 总数；阶段取 pack / upload / finish
    ///
    /// # 返回值
    ///
    /// true 表示传输了差异，false 表示内容相同。
    pub async fn upload_config_selected_with(
        &self,
        uuid: &str,
        root: &Path,
        selected: &[String],
        progress: &(dyn Fn(&str, u32, u32) + Sync),
    ) -> Result<bool> {
        let remote = match self.config_files(uuid).await {
            Ok(manifest) => manifest,
            Err(err) if err.key == "err.cloudMissing" => Manifest::new(),
            Err(err) => return Err(err),
        };
        // 未选中的路径保留云端版本；云端独有的文件也保留，按文件上传不删除云端内容
        let mut effective = remote.clone();
        let total = selected.len() as u32;
        for (index, name) in selected.iter().enumerate() {
            progress("pack", index as u32 + 1, total);
            let relative = archive::relative_path(name)?;
            let path = root.join(relative);
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                return Err(Error::new("err.cloudPath"));
            }
            if !meta.is_file() {
                continue;
            }
            effective.insert(name.clone(), archive::hash_file(&path)?);
        }
        // 上面刚把每个选中文件的哈希算过一遍，这里不再重复读文件校验
        let Some(bytes) = archive::delta_trusted(root, &effective, &remote)? else {
            progress("finish", 1, 1);
            return Ok(false);
        };
        progress("upload", 0, 0);
        Self::response(
            self.request("putconfig", uuid, "")
                .header("if-match", revision(&remote))
                .header("content-type", "application/zip")
                .body(bytes),
        )
        .await?;
        progress("finish", 1, 1);
        Ok(true)
    }

    /// 下载云端实例配置并应用到本地实例目录，只触碰配置与模组文件。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `root`: 本地实例根目录
    /// - `backups`: 被覆盖文件的备份父目录
    /// - `local`: 本地配置清单，用于把云端已删除的文件也从本地移除
    ///
    /// # 返回值
    ///
    /// true 表示应用了差异，false 表示云端与本地相同。
    pub async fn download_config(
        &self,
        uuid: &str,
        root: &Path,
        backups: &Path,
        local: &Manifest,
    ) -> Result<bool> {
        let bytes = Self::response(self.request("pullconfig", uuid, "").json(local)).await?;
        if serde_json::from_slice::<Value>(&bytes).is_ok() {
            return Ok(false);
        }
        archive::apply_scoped(root, &bytes, backups)?;
        Ok(true)
    }

    /// 上传一个存档的新增、修改和删除文件。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `name`: 存档目录名
    /// - `root`: 本地存档目录
    ///
    /// # 返回值
    ///
    /// true 表示传输了差异，false 表示内容相同。
    pub async fn upload(&self, uuid: &str, name: &str, root: &Path) -> Result<bool> {
        archive::validate_name(name)?;
        if !root.is_dir() {
            return Err(Error::new("err.cloudMissing"));
        }
        let remote = match self.json("getworldfiles", uuid, name).await {
            Ok(value) => serde_json::from_value::<Manifest>(value["list"].clone())?,
            Err(err) if err.key == "err.cloudMissing" => Manifest::new(),
            Err(err) => return Err(err),
        };
        let local = archive::scan(root)?;
        let Some(bytes) = archive::delta(root, &local, &remote)? else {
            return Ok(false);
        };
        Self::response(
            self.request("putworld", uuid, name)
                .header("if-match", revision(&remote))
                .header("content-type", "application/zip")
                .body(bytes),
        )
        .await?;
        Ok(true)
    }

    /// 下载差异包并在本地事务替换，旧存档保留在备份目录。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `name`: 存档目录名
    /// - `root`: 本地存档目录
    /// - `backups`: 原存档的备份父目录
    ///
    /// # 返回值
    ///
    /// true 表示应用了差异，false 表示内容相同。
    pub async fn download(
        &self,
        uuid: &str,
        name: &str,
        root: &Path,
        backups: &Path,
    ) -> Result<bool> {
        archive::validate_name(name)?;
        let local = archive::scan(root)?;
        let bytes = Self::response(self.request("pullworld", uuid, name).json(&local)).await?;
        if serde_json::from_slice::<Value>(&bytes).is_ok() {
            return Ok(false);
        }
        // 网络等待期间本地有修改时拒绝覆盖。
        if archive::scan(root)? != local {
            return Err(Error::new("err.cloudConflict"));
        }
        archive::apply(root, &bytes, backups)?;
        Ok(true)
    }

    /// 上传模组 / 资源包的在线信息
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `bytes`: 实例在线信息文件的原始内容
    pub async fn put_modinfo(&self, uuid: &str, bytes: Vec<u8>) -> Result<()> {
        Self::response(
            self.request("putmodinfo", uuid, "")
                .header("content-type", "application/json")
                .body(bytes),
        )
        .await?;
        Ok(())
    }

    /// 读取模组 / 资源包的在线信息
    ///
    /// - `uuid`: 云端实例 UUID
    ///
    /// # 返回值
    ///
    /// 在线信息原文；还没上传过时返回 `None`
    pub async fn get_modinfo(&self, uuid: &str) -> Result<Option<Vec<u8>>> {
        match Self::response(self.request("getmodinfo", uuid, "")).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.key == "err.cloudMissing" => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// 上传实例的文件清单
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `files`: 模组与资源包的来源清单，在线来源的文件不会真的上传
    pub async fn put_files(&self, uuid: &str, files: &crate::cloud::files::CloudFiles) -> Result<()> {
        Self::response(self.request("putfiles", uuid, "").json(files)).await?;
        Ok(())
    }

    /// 读取实例的文件清单
    ///
    /// - `uuid`: 云端实例 UUID
    ///
    /// # 返回值
    ///
    /// 清单；云端还没有上传过时返回 `None`
    pub async fn get_files(&self, uuid: &str) -> Result<Option<crate::cloud::files::CloudFiles>> {
        match Self::response(self.request("getfiles", uuid, "")).await {
            Ok(bytes) => Ok(Some(crate::cloud::files::CloudFiles::from_bytes(&bytes)?)),
            Err(error) if error.key == "err.cloudMissing" => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// 上传一个没有在线来源的文件
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `path`: 相对实例根目录的路径
    /// - `data`: 文件内容
    pub async fn put_file(&self, uuid: &str, path: &str, data: Vec<u8>) -> Result<()> {
        let encoded: String = url::form_urlencoded::byte_serialize(path.as_bytes()).collect();
        Self::response(
            self.request("putfile", uuid, "")
                .header("path", encoded)
                .header("content-type", "application/octet-stream")
                .body(data),
        )
        .await?;
        Ok(())
    }

    /// 读取一个文件
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `path`: 相对实例根目录的路径
    ///
    /// # 返回值
    ///
    /// 文件内容；不存在时返回 `None`
    pub async fn get_file(&self, uuid: &str, path: &str) -> Result<Option<Vec<u8>>> {
        let encoded: String = url::form_urlencoded::byte_serialize(path.as_bytes()).collect();
        match Self::response(self.request("getfile", uuid, "").header("path", encoded)).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.key == "err.cloudMissing" => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// 删除一个文件
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `path`: 相对实例根目录的路径
    pub async fn delete_file(&self, uuid: &str, path: &str) -> Result<()> {
        let encoded: String = url::form_urlencoded::byte_serialize(path.as_bytes()).collect();
        Self::response(self.request("deletefile", uuid, "").header("path", encoded)).await?;
        Ok(())
    }

    /// 上传存档的完整包，会重置增量序号
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `save`: 存档 UUID
    /// - `name`: 存档显示名
    /// - `bytes`: 完整包
    ///
    /// # 返回值
    ///
    /// 写入后的增量序号，完整包恒为 0
    pub async fn put_save_base(
        &self,
        uuid: &str,
        save: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<u32> {
        let value = Self::json_request(
            self.request("putbase", uuid, name)
                .header("save", save)
                .header("content-type", "application/zip")
                .body(bytes),
        )
        .await?;
        Ok(value["revision"].as_u64().unwrap_or(0) as u32)
    }

    /// 上传存档的增量包
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `save`: 存档 UUID
    /// - `bytes`: 增量包
    ///
    /// # 返回值
    ///
    /// 新写入的增量序号
    pub async fn put_save_delta(&self, uuid: &str, save: &str, bytes: Vec<u8>) -> Result<u32> {
        let value = Self::json_request(
            self.request("putdelta", uuid, "")
                .header("save", save)
                .header("content-type", "application/zip")
                .body(bytes),
        )
        .await?;
        Ok(value["revision"].as_u64().unwrap_or(0) as u32)
    }

    /// 列出云端实例下的全部存档
    ///
    /// - `uuid`: 云端实例 UUID
    ///
    /// # 返回值
    ///
    /// 按名称排序的存档列表
    pub async fn saves(&self, uuid: &str) -> Result<Vec<CloudSave>> {
        let value = self.json("getsaves", uuid, "").await?;
        let mut list: Vec<CloudSave> =
            serde_json::from_value(value["list"].clone()).unwrap_or_default();
        list.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(list)
    }

    /// 下载存档的完整包
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `save`: 存档 UUID
    ///
    /// # 返回值
    ///
    /// 完整包字节
    pub async fn pull_save_base(&self, uuid: &str, save: &str) -> Result<Vec<u8>> {
        Self::response(self.request("pullbase", uuid, "").header("save", save)).await
    }

    /// 读取云端存档的文件清单，增量比对用
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `save`: 存档 UUID
    ///
    /// # 返回值
    ///
    /// 清单；云端没有这个存档时返回 `None`
    pub async fn save_files(&self, uuid: &str, save: &str) -> Result<Option<crate::cloud::Manifest>> {
        match Self::json_request(self.request("getsavefiles", uuid, "").header("save", save)).await {
            Ok(value) => Ok(Some(serde_json::from_value(value["list"].clone())?)),
            Err(error) if error.key == "err.cloudMissing" => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// 把云端当前版本另存为一份备份包
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `save`: 存档 UUID
    ///
    /// # 返回值
    ///
    /// 新建的备份包元数据
    pub async fn put_save_backup(&self, uuid: &str, save: &str) -> Result<CloudBackup> {
        let value = Self::json_request(
            self.request("putbackup", uuid, "").header("save", save),
        )
        .await?;
        Ok(CloudBackup {
            name: value["name"].as_str().unwrap_or_default().to_string(),
            size: value["size"].as_u64().unwrap_or(0),
        })
    }

    /// 列出存档的历史备份包
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `save`: 存档 UUID
    ///
    /// # 返回值
    ///
    /// 备份文件名与大小，按时间倒序
    pub async fn save_backups(&self, uuid: &str, save: &str) -> Result<Vec<CloudBackup>> {
        let value = Self::json_request(
            self.request("listbackups", uuid, "").header("save", save),
        )
        .await?;
        let mut list: Vec<CloudBackup> =
            serde_json::from_value(value["list"].clone()).unwrap_or_default();
        list.sort_by(|left, right| right.name.cmp(&left.name));
        Ok(list)
    }

    /// 下载一个历史备份包
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `save`: 存档 UUID
    /// - `name`: 备份文件名
    ///
    /// # 返回值
    ///
    /// 备份包字节
    pub async fn pull_save_backup(&self, uuid: &str, save: &str, name: &str) -> Result<Vec<u8>> {
        Self::response(
            self.request("pullbackup", uuid, "")
                .header("save", save)
                .header("backup", name.to_string()),
        )
        .await
    }

    /// 删除一个历史备份包
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `save`: 存档 UUID
    /// - `name`: 备份文件名
    pub async fn delete_save_backup(&self, uuid: &str, save: &str, name: &str) -> Result<()> {
        Self::response(
            self.request("deletebackup", uuid, "")
                .header("save", save)
                .header("backup", name.to_string()),
        )
        .await?;
        Ok(())
    }

    /// 删除一个云端存档
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `save`: 存档 UUID
    pub async fn delete_save(&self, uuid: &str, save: &str) -> Result<()> {
        Self::response(self.request("deletesave", uuid, "").header("save", save)).await?;
        Ok(())
    }

    /// 删除整个云端实例：服务端会清掉它的配置、文件、存档与备份。
    ///
    /// - `uuid`: 云端实例 UUID
    pub async fn delete_instance(&self, uuid: &str) -> Result<()> {
        Self::response(self.request("deleteinstance", uuid, "")).await?;
        Ok(())
    }

    /// 列出某个云端存档已上传的完整备份。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `name`: 存档目录名
    ///
    /// # 返回值
    ///
    /// 按上传时间倒序的备份列表。
    pub async fn world_backups(&self, uuid: &str, name: &str) -> Result<Vec<Backup>> {
        archive::validate_name(name)?;
        let value = self.json("getworldbackups", uuid, name).await?;
        Ok(serde_json::from_value(value["list"].clone())?)
    }

    /// 把本地存档当前内容作为一份完整备份上传。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `name`: 存档目录名
    /// - `root`: 本地存档目录
    /// - `note`: 用户备注，空串表示不写
    ///
    /// # 返回值
    ///
    /// 服务端生成的备份元数据。
    pub async fn upload_world_backup(
        &self,
        uuid: &str,
        name: &str,
        root: &Path,
        note: &str,
    ) -> Result<Backup> {
        archive::validate_name(name)?;
        if !root.is_dir() {
            return Err(Error::new("err.cloudMissing"));
        }
        let local = archive::scan(root)?;
        let bytes = archive::zip_manifest(root, &local)?;
        let note: String = url::form_urlencoded::byte_serialize(note.as_bytes()).collect();
        let value = Self::json_request(
            self.request("putworldbackup", uuid, name)
                .header("note", note)
                .header("content-type", "application/zip")
                .body(bytes),
        )
        .await?;
        Ok(serde_json::from_value(value["backup"].clone())?)
    }

    /// 下载一份云端备份并整目录替换本地存档。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `name`: 存档目录名
    /// - `id`: 备份 id
    /// - `root`: 本地存档目录
    /// - `backups`: 原存档的备份父目录
    ///
    /// # 返回值
    ///
    /// 应用或本地已与备份一致时返回空结果。
    pub async fn download_world_backup(
        &self,
        uuid: &str,
        name: &str,
        id: &str,
        root: &Path,
        backups: &Path,
    ) -> Result<()> {
        archive::validate_name(name)?;
        archive::validate_name(id)?;
        let local = archive::scan(root)?;
        let bytes = Self::response(
            self.request("pullworldbackup", uuid, name)
                .header("backup", id)
                .json(&local),
        )
        .await?;
        if serde_json::from_slice::<Value>(&bytes).is_ok() {
            return Ok(());
        }
        // 网络等待期间本地有修改时拒绝覆盖
        if archive::scan(root)? != local {
            return Err(Error::new("err.cloudConflict"));
        }
        archive::apply(root, &bytes, backups)?;
        Ok(())
    }

    /// 删除一份云端备份。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `name`: 存档目录名
    /// - `id`: 备份 id
    ///
    /// # 返回值
    ///
    /// 删除成功时返回空结果。
    pub async fn delete_world_backup(&self, uuid: &str, name: &str, id: &str) -> Result<()> {
        archive::validate_name(name)?;
        archive::validate_name(id)?;
        Self::json_request(
            self.request("deleteworldbackup", uuid, name)
                .header("backup", id),
        )
        .await?;
        Ok(())
    }

    /// 删除一个云端存档。
    ///
    /// - `uuid`: 云端实例 UUID
    /// - `name`: 存档目录名
    ///
    /// # 返回值
    ///
    /// 删除成功时返回空结果。
    pub async fn delete(&self, uuid: &str, name: &str) -> Result<()> {
        archive::validate_name(name)?;
        self.json("deleteworld", uuid, name).await?;
        Ok(())
    }
}
