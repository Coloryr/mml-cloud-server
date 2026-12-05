//! OneDrive 文件源：微软设备码登录、/mml 目录、目录浏览与单文件下载。
//!
//! 只依赖 Microsoft Graph，不引入 OneDrive SDK；access token 缓存在进程内，
//! refresh token 由调用方持久化到本机配置。

use crate::cloud::{
    Error, Quota, Result,
    openlist::{Downloaded, InstanceRecord, Listing, Node, encode_path, is_archive},
};
use reqwest::{Client as HttpClient, Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

/// 启动器现有的微软应用 ID；需要 Files.ReadWrite 与 offline_access 权限。
pub const CLIENT_ID: &str = "aa0dd576-d717-4950-b257-a478d2c20968";
const AUTH: &str = "https://login.microsoftonline.com/common/oauth2/v2.0";
const GRAPH: &str = "https://graph.microsoft.com/v1.0";
const SCOPE: &str = "Files.ReadWrite User.Read offline_access";

/// 一份 OneDrive 账户。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Account {
    /// 本地账户 id。
    pub id: Uuid,
    /// 显示名。
    pub name: String,
    /// 微软账户邮箱。
    pub email: String,
    /// 刷新令牌。
    pub refresh_token: String,
    /// 最近一次访问令牌。
    #[serde(default)]
    pub access_token: String,
    /// 访问令牌过期时间，Unix 秒。
    #[serde(default)]
    pub expires_at: i64,
}

/// 设备码登录开始后返回给界面的信息。
#[derive(Clone, Debug)]
pub struct LoginStart {
    /// 本轮登录 id。
    pub flow: Uuid,
    /// 用户输入到微软页面的代码。
    pub code: String,
    /// 登录页面。
    pub url: String,
    /// 微软给的整句提示。
    pub message: String,
    /// 轮询间隔，单位秒。
    pub interval: u64,
    /// 设备码过期时间，Unix 秒。
    pub expires_at: i64,
}

/// 设备码登录轮询结果。
#[derive(Clone, Debug)]
pub enum LoginPoll {
    /// 用户还没完成登录。
    Pending,
    /// 需要放慢轮询。
    SlowDown,
    /// 登录成功。
    Done(Account),
    /// 设备码过期。
    Expired,
}

struct Pending {
    code: String,
    interval: u64,
    expires_at: i64,
}

static PENDING: LazyLock<Mutex<HashMap<Uuid, Pending>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static TOKENS: LazyLock<Mutex<HashMap<Uuid, (String, i64)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs() as i64)
        .unwrap_or(0)
}

fn network(error: reqwest::Error) -> Error {
    Error {
        key: "err.onedriveNetwork",
        detail: error.to_string(),
    }
}

fn auth_error() -> Error {
    Error::new("err.onedriveAuth")
}

/// 按 HTTP 状态码给出错误键，别把所有失败都说成"返回了无法识别的数据"
fn status_error(status: StatusCode) -> Error {
    match status {
        StatusCode::NOT_FOUND => Error::new("err.onedriveMissing"),
        StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => Error::new("err.onedriveForbidden"),
        StatusCode::TOO_MANY_REQUESTS => Error::new("err.onedriveBusy"),
        StatusCode::BAD_GATEWAY
        | StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::GATEWAY_TIMEOUT => Error::new("err.onedriveNetwork"),
        _ => protocol(),
    }
}

fn protocol() -> Error {
    Error::new("err.onedriveProtocol")
}

/// 发起一次设备码登录。
///
/// # 返回值
///
/// 设备码、验证地址与轮询间隔。
pub async fn begin_login() -> Result<LoginStart> {
    let http = HttpClient::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(network)?;
    let response = http
        .post(format!("{AUTH}/devicecode"))
        .form(&[("client_id", CLIENT_ID), ("scope", SCOPE)])
        .send()
        .await
        .map_err(network)?;
    let value: Value = response.json().await.map_err(network)?;
    let code = value["device_code"].as_str().ok_or_else(protocol)?.to_string();
    let flow = Uuid::new_v4();
    let expires_at = now() + value["expires_in"].as_i64().unwrap_or(900);
    let interval = value["interval"].as_u64().unwrap_or(5);
    PENDING.lock().unwrap().insert(
        flow,
        Pending {
            code,
            interval,
            expires_at,
        },
    );
    Ok(LoginStart {
        flow,
        code: value["user_code"].as_str().unwrap_or_default().to_string(),
        url: value["verification_uri"].as_str().unwrap_or_default().to_string(),
        message: value["message"].as_str().unwrap_or_default().to_string(),
        interval,
        expires_at,
    })
}

/// 轮询一次设备码登录。
///
/// - flow: begin_login 返回的流程 id
///
/// # 返回值
///
/// 见 LoginPoll。
pub async fn poll_login(flow: Uuid) -> Result<LoginPoll> {
    let (code, interval, expires_at) = {
        let pending = PENDING.lock().unwrap();
        let item = pending.get(&flow).ok_or_else(auth_error)?;
        (item.code.clone(), item.interval, item.expires_at)
    };
    if now() >= expires_at {
        PENDING.lock().unwrap().remove(&flow);
        return Ok(LoginPoll::Expired);
    }
    let http = HttpClient::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(network)?;
    let response = http
        .post(format!("{AUTH}/token"))
        .form(&[
            ("client_id", CLIENT_ID),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", code.as_str()),
        ])
        .send()
        .await
        .map_err(network)?;
    let value: Value = response.json().await.map_err(network)?;
    if let Some(access) = value["access_token"].as_str() {
        let refresh = value["refresh_token"].as_str().unwrap_or_default().to_string();
        let expires_at = now() + value["expires_in"].as_i64().unwrap_or(3600);
        let profile = graph_get(&http, access, "/me").await?;
        let name = profile["displayName"]
            .as_str()
            .filter(|text| !text.is_empty())
            .or_else(|| profile["userPrincipalName"].as_str())
            .unwrap_or("OneDrive")
            .to_string();
        let email = profile["mail"]
            .as_str()
            .filter(|text| !text.is_empty())
            .or_else(|| profile["userPrincipalName"].as_str())
            .unwrap_or_default()
            .to_string();
        PENDING.lock().unwrap().remove(&flow);
        let account = Account {
            id: Uuid::new_v4(),
            name,
            email,
            refresh_token: refresh,
            access_token: access.to_string(),
            expires_at,
        };
        TOKENS
            .lock()
            .unwrap()
            .insert(account.id, (access.to_string(), expires_at));
        return Ok(LoginPoll::Done(account));
    }
    match value["error"].as_str().unwrap_or_default() {
        "authorization_pending" => Ok(LoginPoll::Pending),
        "slow_down" => {
            if let Some(item) = PENDING.lock().unwrap().get_mut(&flow) {
                item.interval = interval + 5;
            }
            Ok(LoginPoll::SlowDown)
        }
        "expired_token" | "bad_verification_code" => {
            PENDING.lock().unwrap().remove(&flow);
            Ok(LoginPoll::Expired)
        }
        _ => Err(auth_error()),
    }
}

async fn graph_get(http: &HttpClient, token: &str, path: &str) -> Result<Value> {
    let response = http
        .get(format!("{GRAPH}{path}"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(network)?;
    if !response.status().is_success() {
        return Err(auth_error());
    }
    response.json().await.map_err(network)
}

/// 单请求上传的上限，单位字节；超过它改走分片会话
const SIMPLE_UPLOAD_MAX: usize = 4 * 1024 * 1024;

/// 分片大小，单位字节；Graph 要求是 320 KiB 的整数倍
const UPLOAD_CHUNK: usize = 10 * 1024 * 1024;

/// 把文件切成上传分片
///
/// - `total`: 文件总字节数
///
/// # 返回值
///
/// 每片的 `(start, end)`，`end` 不含；`total` 为 0 时返回空表
fn upload_ranges(total: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while start < total {
        let end = (start + UPLOAD_CHUNK).min(total);
        ranges.push((start, end));
        start = end;
    }
    ranges
}

/// 绑定一份 OneDrive 账户的 Graph 客户端。
pub struct Client {
    account: Account,
    http: HttpClient,
}

impl Client {
    /// 创建客户端。
    pub fn new(account: Account) -> Result<Self> {
        Ok(Self {
            account,
            http: HttpClient::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::limited(5))
                .build()
                .map_err(network)?,
        })
    }

    async fn token(&self) -> Result<String> {
        let cached = TOKENS.lock().unwrap().get(&self.account.id).cloned();
        if let Some((token, expires_at)) = cached
            && expires_at > now() + 60
        {
            return Ok(token);
        }
        self.refresh_token().await
    }

    /// 强制用 refresh token 换一次令牌，缓存里的令牌可能未到期就被服务端作废。
    async fn refresh_token(&self) -> Result<String> {
        let response = self
            .http
            .post(format!("{AUTH}/token"))
            .form(&[
                ("client_id", CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", self.account.refresh_token.as_str()),
                ("scope", SCOPE),
            ])
            .send()
            .await
            .map_err(network)?;
        let value: Value = response.json().await.map_err(network)?;
        let token = value["access_token"].as_str().ok_or_else(auth_error)?.to_string();
        let expires_at = now() + value["expires_in"].as_i64().unwrap_or(3600);
        TOKENS
            .lock()
            .unwrap()
            .insert(self.account.id, (token.clone(), expires_at));
        Ok(token)
    }

    fn endpoint(&self, path: &str) -> String {
        // 分页 nextLink 本身就是完整地址，其它接口只给 Graph 路径
        if path.starts_with("https://") {
            path.to_string()
        } else {
            format!("{GRAPH}{path}")
        }
    }

    /// 发一次请求；401 时换令牌重试一次，仍 401 才当作登录失效。
    async fn retry_unauthorized(
        &self,
        mut build: impl FnMut(&str) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        let token = self.token().await?;
        let response = build(&token).send().await.map_err(network)?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let token = self.refresh_token().await?;
        let response = build(&token).send().await.map_err(network)?;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(auth_error());
        }
        Ok(response)
    }

    async fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<reqwest::Response> {
        self.retry_unauthorized(|token| {
            let mut request = self
                .http
                .request(method.clone(), self.endpoint(path))
                .bearer_auth(token);
            if let Some(body) = &body {
                request = request.json(body);
            }
            request
        })
        .await
    }

    /// 确保根目录有 /mml 文件夹。
    pub async fn ensure_mml_root(&self) -> Result<bool> {
        let children: Value = self
            .request(Method::GET, "/me/drive/root/children", None)
            .await?
            .json()
            .await
            .map_err(network)?;
        let exists = children["value"].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["name"].as_str() == Some("mml") && item["folder"].is_object()
            })
        });
        if exists {
            return Ok(true);
        }
        let response = self
            .request(
                Method::POST,
                "/me/drive/root/children",
                Some(json!({"name":"mml","folder":{},"@microsoft.graph.conflictBehavior":"fail"})),
            )
            .await?;
        Ok(response.status().is_success() || response.status() == StatusCode::CONFLICT)
    }

    /// 读取目录。
    pub async fn list(&self, path: &str) -> Result<Listing> {
        let path = normalize(path);
        let target = if path == "/" {
            "/me/drive/root/children".to_string()
        } else {
            format!(
                "/me/drive/root:/{}:/children",
                encode_path(path.trim_start_matches('/'))
            )
        };
        let response = self.request(Method::GET, &target, None).await?;
        // Graph 对不存在的目录回 404，直接解析错误体会被当成"空目录"
        if response.status() == StatusCode::NOT_FOUND {
            return Err(Error::new("err.onedriveMissing"));
        }
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        let mut page: Value = response.json().await.map_err(network)?;
        let mut nodes = Vec::new();
        loop {
            for item in page["value"].as_array().cloned().unwrap_or_default() {
                let name = item["name"].as_str().unwrap_or_default();
                if name.is_empty() {
                    continue;
                }
                nodes.push(Node {
                    name: name.to_string(),
                    path: join(&path, name),
                    is_dir: item["folder"].is_object(),
                    size: item["size"].as_u64().unwrap_or(0),
                    modified: item["lastModifiedDateTime"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    thumb: String::new(),
                });
            }
            // Graph 默认每页 200 项，下一页地址是完整 URL
            let next = page["@odata.nextLink"]
                .as_str()
                .filter(|link| !link.is_empty())
                .map(str::to_string);
            let Some(next) = next else {
                break;
            };
            page = self
                .request(Method::GET, &next, None)
                .await?
                .json()
                .await
                .map_err(network)?;
        }
        nodes.sort_by(|left, right| {
            right
                .is_dir
                .cmp(&left.is_dir)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        });
        Ok(Listing { write: true, nodes })
    }

    /// 读取网盘容量。
    ///
    /// # 返回值
    ///
    /// 见 [`Quota`]；账户没有配额信息时返回 `None`
    pub async fn quota(&self) -> Result<Option<Quota>> {
        let value: Value = self
            .request(Method::GET, "/me/drive?$select=quota", None)
            .await?
            .json()
            .await
            .map_err(network)?;
        let total = value["quota"]["total"].as_u64().unwrap_or(0);
        if total == 0 {
            return Ok(None);
        }
        Ok(Some(Quota {
            used: value["quota"]["used"].as_u64().unwrap_or(0),
            total,
        }))
    }

    /// 下载一个文件到 root 下的新目录。
    pub async fn download(&self, path: &str, root: &Path) -> Result<Downloaded> {
        let path = normalize(path);
        let name = path
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .ok_or_else(protocol)?;
        crate::cloud::archive::validate_name(name)?;
        let response = self
            .request(
                Method::GET,
                &format!(
                    "/me/drive/root:/{}:/content",
                    encode_path(path.trim_start_matches('/'))
                ),
                None,
            )
            .await?;
        if !response.status().is_success() {
            return Err(auth_error());
        }
        let dir = root.join(Uuid::new_v4().to_string());
        tokio::fs::create_dir_all(&dir).await.map_err(|error| Error {
            key: "err.onedriveIo",
            detail: error.to_string(),
        })?;
        let target = dir.join(name);
        let mut file = tokio::fs::File::create(&target).await.map_err(|error| Error {
            key: "err.onedriveIo",
            detail: error.to_string(),
        })?;
        use tokio::io::AsyncWriteExt;
        let mut response = response;
        while let Some(chunk) = response.chunk().await.map_err(network)? {
            file.write_all(&chunk).await.map_err(|error| Error {
                key: "err.onedriveIo",
                detail: error.to_string(),
            })?;
        }
        file.flush().await.map_err(|error| Error {
            key: "err.onedriveIo",
            detail: error.to_string(),
        })?;
        Ok(Downloaded {
            path: target,
            name: name.to_string(),
            archive: is_archive(name),
        })
    }

    /// 上传一段字节到指定路径，父目录必须已存在
    ///
    /// - `path`: 以 `/` 开头的目标路径
    /// - `data`: 文件内容
    ///
    /// # 返回值
    ///
    /// 上传成功返回空结果；父目录不存在时返回 `err.onedriveMissing`
    pub async fn put(&self, path: &str, data: Vec<u8>) -> Result<()> {
        let path = normalize(path);
        // 简单上传单请求上限 250 MiB，小文件直接一次发完，大包走分片会话
        if data.len() <= SIMPLE_UPLOAD_MAX {
            return self.put_simple(&path, data).await;
        }
        self.put_session(&path, data).await
    }

    /// 单请求上传，只用于小文件
    async fn put_simple(&self, path: &str, data: Vec<u8>) -> Result<()> {
        let url = self.endpoint(&format!(
            "/me/drive/root:/{}:/content",
            encode_path(path.trim_start_matches('/'))
        ));
        let response = self
            .retry_unauthorized(|token| {
                self.http
                    .put(&url)
                    .bearer_auth(token)
                    .header("Content-Type", "application/octet-stream")
                    .body(data.clone())
            })
            .await?;
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        Ok(())
    }

    /// 分片上传：先建上传会话，再逐片 PUT，最后一片返回文件信息
    ///
    /// 每片必须是 320 KiB 的整数倍，末片可以短；分片地址自带鉴权，不带 Bearer。
    async fn put_session(&self, path: &str, data: Vec<u8>) -> Result<()> {
        let target = format!(
            "/me/drive/root:/{}:/createUploadSession",
            encode_path(path.trim_start_matches('/'))
        );
        let response = self
            .request(
                Method::POST,
                &target,
                Some(json!({"item": {"@microsoft.graph.conflictBehavior": "replace"}})),
            )
            .await?;
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        let value: Value = response.json().await.map_err(network)?;
        let url = value["uploadUrl"]
            .as_str()
            .filter(|item| !item.is_empty())
            .ok_or_else(protocol)?
            .to_string();
        let total = data.len();
        for (start, end) in upload_ranges(total) {
            let chunk = data[start..end].to_vec();
            let range = format!("bytes {}-{}/{}", start, end - 1, total);
            let response = self
                .http
                .put(&url)
                .header("Content-Range", range)
                .header("Content-Type", "application/octet-stream")
                .body(chunk)
                .send()
                .await
                .map_err(network)?;
            let status = response.status();
            if !status.is_success() {
                // 会话失败就取消，免得云端留一份没传完的占位
                let _ = self.http.delete(&url).send().await;
                return Err(status_error(status));
            }
        }
        Ok(())
    }

    /// 读取一个文件的内容
    ///
    /// - `path`: 以 `/` 开头的文件路径
    ///
    /// # 返回值
    ///
    /// 文件内容；不存在时返回 `None`
    pub async fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let path = normalize(path);
        let response = self
            .request(
                Method::GET,
                &format!(
                    "/me/drive/root:/{}:/content",
                    encode_path(path.trim_start_matches('/'))
                ),
                None,
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        if response
            .content_length()
            .is_some_and(|len| len > crate::cloud::MAX_ARCHIVE as u64)
        {
            return Err(Error::new("err.cloudLimit"));
        }
        let bytes = response.bytes().await.map_err(network)?;
        if bytes.len() > crate::cloud::MAX_ARCHIVE {
            return Err(Error::new("err.cloudLimit"));
        }
        Ok(Some(bytes.to_vec()))
    }

    /// 删除一个文件或目录
    ///
    /// - `path`: 以 `/` 开头的路径
    ///
    /// # 返回值
    ///
    /// 删除成功或本来就不存在时返回空结果
    pub async fn remove(&self, path: &str) -> Result<()> {
        let path = normalize(path);
        let response = self
            .request(
                Method::DELETE,
                &format!(
                    "/me/drive/root:/{}",
                    encode_path(path.trim_start_matches('/'))
                ),
                None,
            )
            .await?;
        if response.status().is_success() || response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(status_error(response.status()))
    }

    /// 确保一个目录存在，不存在就按层创建
    ///
    /// - `path`: 以 `/` 开头的目录路径
    ///
    /// # 返回值
    ///
    /// 已存在或创建成功返回空结果
    pub async fn ensure_dir(&self, path: &str) -> Result<()> {
        let path = normalize(path);
        if path == "/" {
            return Ok(());
        }
        // 逐层往下建：Graph 不会替父目录一起创建
        let mut current = String::new();
        for part in path.trim_start_matches('/').split('/').filter(|part| !part.is_empty()) {
            current.push('/');
            current.push_str(part);
            if self.list(&current).await.is_ok() {
                continue;
            }
            let (parent, name) = match current.rsplit_once('/') {
                Some(("", name)) => ("/".to_string(), name.to_string()),
                Some((parent, name)) => (parent.to_string(), name.to_string()),
                None => ("/".to_string(), current.clone()),
            };
            let target = if parent == "/" {
                "/me/drive/root/children".to_string()
            } else {
                format!(
                    "/me/drive/root:/{}:/children",
                    encode_path(parent.trim_start_matches('/'))
                )
            };
            let response = self
                .request(
                    Method::POST,
                    &target,
                    Some(json!({
                        "name": name,
                        "folder": {},
                        "@microsoft.graph.conflictBehavior": "fail"
                    })),
                )
                .await?;
            if response.status().is_success() || response.status() == StatusCode::CONFLICT {
                continue;
            }
            return Err(status_error(response.status()));
        }
        Ok(())
    }

    /// 读取 /mml/instances.json。
    pub async fn instances(&self) -> Result<Vec<InstanceRecord>> {
        let response = self
            .request(Method::GET, "/me/drive/root:/mml/instances.json:/content", None)
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !response.status().is_success() {
            return Err(protocol());
        }
        let bytes = response.bytes().await.map_err(network)?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| protocol())?;
        serde_json::from_value(value["Instances"].clone()).map_err(|_| protocol())
    }

    /// 往 /mml/instances.json 追加一条记录。
    pub async fn add_instance(&self, name: &str, created: &str) -> Result<InstanceRecord> {
        self.ensure_mml_root().await?;
        let mut list = self.instances().await?;
        let record = InstanceRecord {
            uuid: Uuid::new_v4().to_string(),
            name: name.to_string(),
            created: created.to_string(),
        };
        list.push(record.clone());
        let body = json!({"Version": 1, "Instances": list});
        self.put(
            "/mml/instances.json",
            serde_json::to_vec_pretty(&body).map_err(|_| protocol())?,
        )
        .await?;
        Ok(record)
    }
}

fn normalize(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() || path == "/" {
        "/".into()
    } else if path.starts_with('/') {
        path.trim_end_matches('/').to_string()
    } else {
        format!("/{}", path.trim_end_matches('/'))
    }
}

fn join(parent: &str, name: &str) -> String {
    let parent = parent.trim_end_matches('/');
    if parent.is_empty() {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_ranges_cover_file_in_aligned_chunks() {
        assert!(upload_ranges(0).is_empty());
        assert_eq!(UPLOAD_CHUNK % (320 * 1024), 0, "分片必须是 320 KiB 的整数倍");

        let total = UPLOAD_CHUNK * 2 + 100;
        let ranges = upload_ranges(total);
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges[0], (0, UPLOAD_CHUNK));
        assert_eq!(ranges[1], (UPLOAD_CHUNK, UPLOAD_CHUNK * 2));
        assert_eq!(ranges[2], (UPLOAD_CHUNK * 2, total));
        assert_eq!(ranges.last().unwrap().1, total);
    }
}
