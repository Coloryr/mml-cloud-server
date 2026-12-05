//! OpenList 只读客户端：登录、目录浏览、单文件下载。
//!
//! 只依赖 OpenList 的 HTTP API，不引入它的源码；token 默认 48 小时，
//! 401 时清缓存重登一次。

use crate::cloud::{Error, Quota, Result, archive};
use reqwest::{Client as HttpClient, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::Duration,
};
use uuid::Uuid;

/// 一台 OpenList 服务器。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Server {
    /// 本地生成的稳定 id。
    pub id: Uuid,
    /// 界面显示名。
    pub name: String,
    /// 服务器根地址，如 https://openlist.example.com。
    pub server: String,
    /// 登录用户名；空串表示以 guest 访问公开路径。
    pub username: String,
    /// 登录密码；guest 时为空。
    pub password: String,
    /// 直接使用的 Authorization 值，可以是站点 Token 或登录 JWT；非空时优先于账号密码。
    #[serde(default)]
    pub token: String,
}

/// 文件列表里的一项。
#[derive(Clone, Debug)]
pub struct Node {
    /// 文件名。
    pub name: String,
    /// 以 `/` 开头的完整路径。
    pub path: String,
    /// 是否目录。
    pub is_dir: bool,
    /// 文件大小，单位字节；目录为 0。
    pub size: u64,
    /// 修改时间，RFC3339。
    pub modified: String,
    /// 缩略图地址；没有时为空串。
    pub thumb: String,
}

/// 一次目录读取的结果。
#[derive(Clone, Debug)]
pub struct Listing {
    /// 当前目录是否可写。
    pub write: bool,
    /// 当前目录条目。
    pub nodes: Vec<Node>,
}

/// OpenList 上的一份实例记录。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InstanceRecord {
    /// 实例记录 UUID。
    pub uuid: String,
    /// 实例名。
    pub name: String,
    /// 创建时间，RFC3339。
    #[serde(default)]
    pub created: String,
}

/// 实例列表文件内容。
#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct InstanceFile {
    /// 文件格式版本。
    version: u32,
    /// 全部实例记录。
    instances: Vec<InstanceRecord>,
}

/// 实例列表文件在 OpenList 上的固定路径。
pub const INSTANCE_FILE: &str = "/mml/instances.json";

/// 下载完成后的本地文件。
#[derive(Clone, Debug)]
pub struct Downloaded {
    /// 本地绝对路径。
    pub path: PathBuf,
    /// 文件名。
    pub name: String,
    /// 是否是可直接导入的压缩包。
    pub archive: bool,
}

/// 服务器 id → 登录 token；token 失效时清掉重登。
static TOKENS: LazyLock<Mutex<HashMap<Uuid, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn network(error: reqwest::Error) -> Error {
    Error {
        key: "err.openlistNetwork",
        detail: error.to_string(),
    }
}

fn protocol(value: &Value) -> Error {
    // OpenList 对不存在的对象返回 500 + "object not found"，不是 404
    if value["code"].as_i64() == Some(500)
        && value["message"]
            .as_str()
            .is_some_and(|message| message.contains("not found"))
    {
        return Error::new("err.openlistMissing");
    }
    Error::new(match value["code"].as_i64().unwrap_or(0) {
        401 => "err.openlistAuth",
        402 => "err.openlist2fa",
        403 => "err.openlistForbidden",
        404 => "err.openlistMissing",
        429 => "err.openlistBusy",
        _ => "err.openlistProtocol",
    })
}

/// 从挂载详情里读容量；服务端没给总容量时返回 None
fn details_quota(details: &Value) -> Option<Quota> {
    let total = details["total_space"].as_u64().unwrap_or(0);
    if total == 0 {
        return None;
    }
    Some(Quota {
        used: details["used_space"].as_u64().unwrap_or(0),
        total,
    })
}

/// 从存储列表里取根挂载的容量
fn storage_quota(content: &Value) -> Option<Quota> {
    let items = content.as_array()?;
    let picked = items
        .iter()
        .find(|item| item["mount_path"].as_str() == Some("/"))
        .or_else(|| items.iter().find(|item| item["mount_details"].is_object()))?;
    details_quota(&picked["mount_details"])
}

fn join_path(parent: &str, name: &str) -> String {
    let parent = parent.trim_end_matches('/');
    if parent.is_empty() {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

pub(crate) fn encode_path(path: &str) -> String {
    let mut encoded = String::new();
    for byte in path.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                encoded.push(*byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn normalize_path(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        "/".into()
    } else if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

/// 是否是可交给添加实例导入的压缩包。
pub fn is_archive(name: &str) -> bool {
    matches!(
        Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "zip" | "mrpack" | "7z" | "rar" | "tar" | "gz" | "xz" | "zst"
    )
}

/// 绑定一台服务器的 OpenList 客户端。
pub struct Client {
    /// 规范化后的服务器参数。
    server: Server,
    /// 复用连接池。
    http: HttpClient,
}

impl Client {
    /// 校验服务器地址并创建客户端。
    ///
    /// - `mut server`: 服务器参数，地址会被去掉尾部斜杠
    ///
    /// # 返回值
    ///
    /// 可发起请求的客户端；地址非法时返回配置错误。
    pub fn new(mut server: Server) -> Result<Self> {
        server.server = server.server.trim().trim_end_matches('/').to_string();
        let url = Url::parse(&server.server).map_err(|_| Error::new("err.openlistSettings"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(Error::new("err.openlistSettings"));
        }
        Ok(Self {
            server,
            http: HttpClient::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::limited(5))
                .build()
                .map_err(network)?,
        })
    }

    async fn login(&self) -> Result<Option<String>> {
        let token = self.server.token.trim();
        if !token.is_empty() {
            return Ok(Some(token.to_string()));
        }
        if self.server.username.trim().is_empty() {
            return Ok(None);
        }
        let response = self
            .http
            .post(format!("{}/api/auth/login", self.server.server))
            .json(&json!({
                "username": self.server.username,
                "password": self.server.password,
                "otp_code": ""
            }))
            .send()
            .await
            .map_err(network)?;
        let value: Value = response.json().await.map_err(network)?;
        if value["code"].as_i64() != Some(200) {
            return Err(protocol(&value));
        }
        let token = value["data"]["token"]
            .as_str()
            .ok_or_else(|| Error::new("err.openlistProtocol"))?;
        Ok(Some(token.to_string()))
    }

    async fn auth_token(&self) -> Result<Option<String>> {
        if !self.server.token.trim().is_empty() {
            return Ok(Some(self.server.token.trim().to_string()));
        }
        let cached = {
            let tokens = TOKENS.lock().unwrap();
            tokens.get(&self.server.id).cloned()
        };
        match cached {
            Some(token) => Ok(Some(token)),
            None => self.login().await,
        }
    }

    async fn call(&self, action: &str, body: Value) -> Result<Value> {
        let explicit = !self.server.token.trim().is_empty();
        let token = self.auth_token().await?;
        let mut request = self
            .http
            .post(format!("{}/api/{action}", self.server.server))
            .json(&body);
        if let Some(token) = &token {
            // OpenList 的 API 中间件直接比较 Authorization 整串，不能加 Bearer 前缀
            request = request.header("Authorization", token);
        }
        let response = request.send().await.map_err(network)?;
        let value: Value = response.json().await.map_err(network)?;
        if value["code"].as_i64() == Some(200) {
            if !explicit && let Some(token) = token {
                TOKENS.lock().unwrap().insert(self.server.id, token);
            }
            return Ok(value);
        }
        if value["code"].as_i64() == Some(401)
            && !explicit
            && !self.server.username.trim().is_empty()
        {
            TOKENS.lock().unwrap().remove(&self.server.id);
            let token = self.login().await?;
            let mut request = self
                .http
                .post(format!("{}/api/{action}", self.server.server))
                .json(&body);
            if let Some(token) = &token {
                request = request.header("Authorization", token);
            }
            let response = request.send().await.map_err(network)?;
            let value: Value = response.json().await.map_err(network)?;
            if value["code"].as_i64() == Some(200) {
                if let Some(token) = token {
                    TOKENS.lock().unwrap().insert(self.server.id, token);
                }
                return Ok(value);
            }
            return Err(protocol(&value));
        }
        Err(protocol(&value))
    }

    /// 发一个需要登录的 GET 请求。
    async fn get_value(&self, action: &str) -> Result<Value> {
        let token = self.auth_token().await?;
        let mut request = self.http.get(format!("{}/api/{action}", self.server.server));
        if let Some(token) = &token {
            request = request.header("Authorization", token);
        }
        let response = request.send().await.map_err(network)?;
        let value: Value = response.json().await.map_err(network)?;
        if value["code"].as_i64() == Some(200) {
            Ok(value)
        } else {
            Err(protocol(&value))
        }
    }

    /// 检查服务器是否可访问。
    ///
    /// # 返回值
    ///
    /// guest 访问公开设置；有账号时走登录。
    pub async fn test(&self) -> Result<()> {
        let token = self.login().await?;
        let mut request = self.http.get(format!("{}/api/me", self.server.server));
        if let Some(token) = token {
            request = request.header("Authorization", token);
        }
        let response = request.send().await.map_err(network)?;
        let value: Value = response.json().await.map_err(network)?;
        if value["code"].as_i64() == Some(200) {
            Ok(())
        } else {
            Err(protocol(&value))
        }
    }

    /// 读取根目录所在存储的容量。
    ///
    /// 存储详情默认关闭：管理员看 `hide_storage_details_in_manage_page`，
    /// 普通账号看 `hide_storage_details`；任一没开都读不到，按没有容量处理。
    ///
    /// # 返回值
    ///
    /// 见 [`Quota`]；账号不是管理员或服务端不展示存储详情时是 `None`
    pub async fn quota(&self) -> Result<Option<Quota>> {
        // 管理员接口能拿到挂载详情；普通账号会 403，退回 fs/get 的挂载信息
        if let Ok(value) = self.get_value("admin/storage/list?page=1&per_page=100").await
            && let Some(quota) = storage_quota(&value["data"]["content"])
        {
            return Ok(Some(quota));
        }
        let value = self
            .call("fs/get", json!({"path": "/", "password": ""}))
            .await?;
        Ok(details_quota(&value["data"]["mount_details"]))
    }

    /// 确保服务器根目录下有 `/mml` 文件夹，没有就创建。
    ///
    /// # 返回值
    ///
    /// 已存在或创建成功返回空结果；只读账号或没有根目录写权限时返回服务端错误。
    pub async fn ensure_mml_root(&self) -> Result<()> {
        let listing = self.list("/", "").await?;
        if listing
            .nodes
            .iter()
            .any(|node| node.is_dir && node.name == "mml")
        {
            return Ok(());
        }
        if let Err(error) = self.call("fs/mkdir", json!({"path": "/mml"})).await {
            // 根目录隐藏了 mml、或并发创建时，直接确认目录能不能读
            if self.list("/mml", "").await.is_ok() {
                return Ok(());
            }
            return Err(error);
        }
        Ok(())
    }

    /// 确保一个目录存在，不存在就创建。
    ///
    /// - `path`: 以 `/` 开头的目录路径
    ///
    /// # 返回值
    ///
    /// 已存在或创建成功返回空结果。
    pub async fn ensure_dir(&self, path: &str) -> Result<()> {
        let path = normalize_path(path);
        if path == "/" || self.list(&path, "").await.is_ok() {
            return Ok(());
        }
        self.call("fs/mkdir", json!({"path": path})).await?;
        Ok(())
    }

    /// 上传一段字节到指定路径。
    ///
    /// - `path`: 目标文件路径
    /// - `data`: 文件内容
    ///
    /// # 返回值
    ///
    /// 上传成功返回空结果；没有写权限或 token 失效时返回错误。
    pub async fn put(&self, path: &str, data: Vec<u8>) -> Result<()> {
        let path = normalize_path(path);
        let explicit = !self.server.token.trim().is_empty();
        let mut token = self.auth_token().await?;
        let mut retried = false;
        loop {
            let mut request = self
                .http
                .put(format!("{}/api/fs/put", self.server.server))
                .header("File-Path", encode_path(&path))
                .header("Overwrite", "true")
                .header("Content-Type", "application/octet-stream")
                .body(data.clone());
            if let Some(token) = &token {
                request = request.header("Authorization", token);
            }
            let response = request.send().await.map_err(network)?;
            let value: Value = response.json().await.map_err(network)?;
            if value["code"].as_i64() == Some(200) {
                if !explicit && let Some(token) = token {
                    TOKENS.lock().unwrap().insert(self.server.id, token);
                }
                return Ok(());
            }
            if value["code"].as_i64() == Some(401)
                && !explicit
                && !retried
                && !self.server.username.trim().is_empty()
            {
                TOKENS.lock().unwrap().remove(&self.server.id);
                token = self.login().await?;
                retried = true;
                continue;
            }
            return Err(protocol(&value));
        }
    }

    /// 读取服务器上的一个小文件。
    ///
    /// - `path`: 文件路径
    ///
    /// # 返回值
    ///
    /// 文件内容；不存在时返回 `None`。
    async fn read_bytes(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let path = normalize_path(path);
        let value = match self
            .call("fs/get", json!({"path": path, "password": ""}))
            .await
        {
            Ok(value) => value,
            Err(error) if error.key == "err.openlistMissing" => return Ok(None),
            Err(error) => return Err(error),
        };
        let data = &value["data"];
        let raw = data["raw_url"]
            .as_str()
            .filter(|url| !url.is_empty())
            .ok_or_else(|| Error::new("err.openlistProtocol"))?;
        let base = Url::parse(&self.server.server).map_err(|_| Error::new("err.openlistSettings"))?;
        let url = base
            .join(raw)
            .map_err(|_| Error::new("err.openlistProtocol"))?;
        let mut request = self.http.get(url);
        if let Some(header) = data["header"].as_str().filter(|text| !text.is_empty()) {
            if let Ok(Value::Object(headers)) = serde_json::from_str::<Value>(header) {
                for (key, value) in headers {
                    if let Some(value) = value.as_str() {
                        request = request.header(key, value);
                    }
                }
            }
        }
        let response = request.send().await.map_err(network)?;
        if !response.status().is_success() {
            return Err(Error::new("err.openlistNetwork"));
        }
        Ok(Some(response.bytes().await.map_err(network)?.to_vec()))
    }

    /// 读取服务器上的一个文件。
    ///
    /// - `path`: 文件路径
    ///
    /// # 返回值
    ///
    /// 文件内容；不存在时返回 `None`
    pub async fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
        self.read_bytes(path).await
    }

    /// 删除一个文件或空目录。
    ///
    /// - `path`: 文件路径
    ///
    /// # 返回值
    ///
    /// 删除成功返回空结果；不存在时返回缺失错误
    pub async fn remove(&self, path: &str) -> Result<()> {
        let path = normalize_path(path);
        let trimmed = path.trim_end_matches('/');
        let (dir, name) = trimmed
            .rsplit_once('/')
            .filter(|(_, name)| !name.is_empty())
            .ok_or_else(|| Error::new("err.openlistSettings"))?;
        let dir = if dir.is_empty() { "/" } else { dir };
        self.call("fs/remove", json!({"dir": dir, "names": [name]})).await?;
        Ok(())
    }

    /// 读取 `/mml/instances.json` 里的实例列表。
    ///
    /// # 返回值
    ///
    /// 文件不存在时返回空表。
    pub async fn instances(&self) -> Result<Vec<InstanceRecord>> {
        let Some(bytes) = self.read_bytes(INSTANCE_FILE).await? else {
            return Ok(Vec::new());
        };
        let file: InstanceFile = serde_json::from_slice(&bytes)?;
        Ok(file.instances)
    }

    /// 往 `/mml/instances.json` 追加一条实例记录。
    ///
    /// - `name`: 实例名
    /// - `created`: 创建时间，RFC3339
    ///
    /// # 返回值
    ///
    /// 新写入的记录。
    pub async fn add_instance(&self, name: &str, created: &str) -> Result<InstanceRecord> {
        self.ensure_mml_root().await?;
        let mut file: InstanceFile = match self.read_bytes(INSTANCE_FILE).await? {
            Some(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            None => InstanceFile::default(),
        };
        file.version = 1;
        let record = InstanceRecord {
            uuid: Uuid::new_v4().to_string(),
            name: name.to_string(),
            created: created.to_string(),
        };
        file.instances.push(record.clone());
        self.put(INSTANCE_FILE, serde_json::to_vec_pretty(&file)?)
            .await?;
        Ok(record)
    }

    /// 读取一个目录。
    ///
    /// - `path`: 以 `/` 开头的目录路径
    /// - `password`: 路径密码，没有时为空串
    ///
    /// # 返回值
    ///
    /// 排序后的目录条目与是否可写。
    pub async fn list(&self, path: &str, password: &str) -> Result<Listing> {
        let path = normalize_path(path);
        let value = self
            .call(
                "fs/list",
                json!({"path": path, "password": password, "refresh": false, "page": 1, "per_page": 0}),
            )
            .await?;
        let data = &value["data"];
        let mut nodes = Vec::new();
        if let Some(content) = data["content"].as_array() {
            for item in content {
                let name = item["name"].as_str().unwrap_or_default();
                if name.is_empty() {
                    continue;
                }
                nodes.push(Node {
                    name: name.to_string(),
                    path: join_path(&path, name),
                    is_dir: item["is_dir"].as_bool().unwrap_or(false),
                    size: item["size"].as_u64().unwrap_or(0),
                    modified: item["modified"].as_str().unwrap_or_default().to_string(),
                    thumb: item["thumb"].as_str().unwrap_or_default().to_string(),
                });
            }
        }
        nodes.sort_by(|left, right| {
            right
                .is_dir
                .cmp(&left.is_dir)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        });
        Ok(Listing {
            write: data["write"].as_bool().unwrap_or(false),
            nodes,
        })
    }

    /// 下载一个文件。
    ///
    /// - `path`: 以 `/` 开头的文件路径
    /// - `password`: 路径密码，没有时为空串
    /// - `root`: 保存根目录，实际落在 `root/<uuid>/<文件名>`
    ///
    /// # 返回值
    ///
    /// 本地路径、文件名与是否压缩包。
    pub async fn download(&self, path: &str, password: &str, root: &Path) -> Result<Downloaded> {
        let path = normalize_path(path);
        let value = self
            .call("fs/get", json!({"path": path, "password": password}))
            .await?;
        let data = &value["data"];
        let raw = data["raw_url"]
            .as_str()
            .filter(|url| !url.is_empty())
            .ok_or_else(|| Error::new("err.openlistProtocol"))?;
        let base = Url::parse(&self.server.server).map_err(|_| Error::new("err.openlistSettings"))?;
        let url = base
            .join(raw)
            .map_err(|_| Error::new("err.openlistProtocol"))?;
        let name = data["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .or_else(|| Path::new(&path).file_name().and_then(|name| name.to_str()))
            .ok_or_else(|| Error::new("err.openlistProtocol"))?
            .to_string();
        archive::validate_name(&name)?;

        let mut request = self.http.get(url);
        if let Some(header) = data["header"].as_str().filter(|text| !text.is_empty()) {
            if let Ok(Value::Object(headers)) = serde_json::from_str::<Value>(header) {
                for (key, value) in headers {
                    if let Some(value) = value.as_str() {
                        request = request.header(key, value);
                    }
                }
            }
        }
        let response = request.send().await.map_err(network)?;
        if !response.status().is_success() {
            return Err(Error::new("err.openlistNetwork"));
        }
        let dir = root.join(Uuid::new_v4().to_string());
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|error| Error {
                key: "err.openlistIo",
                detail: error.to_string(),
            })?;
        let target = dir.join(&name);
        let mut file = tokio::fs::File::create(&target)
            .await
            .map_err(|error| Error {
                key: "err.openlistIo",
                detail: error.to_string(),
            })?;
        use tokio::io::AsyncWriteExt;
        let mut response = response;
        while let Some(chunk) = response.chunk().await.map_err(network)? {
            file.write_all(&chunk).await.map_err(|error| Error {
                key: "err.openlistIo",
                detail: error.to_string(),
            })?;
        }
        file.flush().await.map_err(|error| Error {
            key: "err.openlistIo",
            detail: error.to_string(),
        })?;
        Ok(Downloaded {
            path: target,
            name: name.clone(),
            archive: is_archive(&name),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(url: &str) -> Server {
        Server {
            id: Uuid::new_v4(),
            name: "test".into(),
            server: url.into(),
            username: String::new(),
            password: String::new(),
            token: String::new(),
        }
    }

    #[test]
    fn recognizes_archives_and_paths() {
        assert!(is_archive("pack.zip"));
        assert!(is_archive("pack.MRPACK"));
        assert!(is_archive("pack.tar.gz"));
        assert!(!is_archive("mod.jar"));
        assert_eq!(join_path("/", "a"), "/a");
        assert_eq!(join_path("/dir/", "a"), "/dir/a");
        assert_eq!(normalize_path("dir"), "/dir");
        assert_eq!(
            encode_path("/mml/实例.json"),
            "/mml/%E5%AE%9E%E4%BE%8B.json"
        );
    }

    #[test]
    fn server_config_roundtrips_and_validates_url() {
        let text = serde_json::to_string(&server("https://openlist.example.com")).unwrap();
        let read: Server = serde_json::from_str(&text).unwrap();
        assert_eq!(read.server, "https://openlist.example.com");
        assert!(Client::new(server("https://openlist.example.com")).is_ok());
        assert!(Client::new(server("file:///tmp/x")).is_err());
        assert!(Client::new(server("not a url")).is_err());
    }
}
