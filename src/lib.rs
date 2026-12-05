//! 独立云同步服务，兼容 ColorMC 的 POST 端点与返回码。

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use crate::cloud::{Error, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

pub mod cloud;
pub mod log;
pub mod names;
pub mod testutil;

mod store;

/// 服务器配置文件。
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Config {
    /// 绑定地址，如 127.0.0.1:48080。
    pub listen: String,
    /// 私有数据目录，不能由静态 HTTP 服务暴露。
    pub data_dir: PathBuf,
    /// 所有客户端共有的服务器密钥。
    pub server_key: String,
    /// 对外访问地址，生成连接链接时使用；留空按监听地址生成。
    #[serde(default)]
    pub public_url: String,
    /// 授权客户端密钥到配额字节数的映射。
    pub clients: BTreeMap<String, u64>,
    /// 客户端密钥到显示名的映射；没填名字的账户不出现在这里。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub names: BTreeMap<String, String>,
}

/// 正在运行的服务状态，磁盘操作在阻塞线程串行提交。
struct Service {
    /// 鉴权配置，控制台改账户后原地替换。
    config: Arc<RwLock<Config>>,
    /// 防止并发更新绕过配额或覆盖快照。
    store: Mutex<store::Store>,
}

/// 已构建的服务，主程序用它启动并接入控制台管理命令。
pub struct Server {
    /// 交给 axum::serve 的路由。
    pub router: Router,
    /// 与路由共享的运行时配置。
    config: Arc<RwLock<Config>>,
    /// 配置文件路径，控制台改完配置后从这里重载。
    path: Option<PathBuf>,
}

fn same_secret(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.bytes()
        .zip(right.bytes())
        .fold(0u8, |value, (a, b)| value | (a ^ b))
        == 0
}

/// 请求是不是 MML 客户端发来的
///
/// 浏览器地址栏打不开这个接口，但装了扩展或自己写脚本的人仍能带密钥直连；
/// 网关这一层先看客户端标识头，缺了或不是 `MML/` 开头的一律拒绝。
fn is_launcher(headers: &HeaderMap) -> bool {
    headers
        .get(crate::cloud::CLIENT_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with(crate::cloud::CLIENT_PREFIX))
}

fn authorized(config: &Config, headers: &HeaderMap) -> bool {
    if !is_launcher(headers) {
        return false;
    }
    let server = headers
        .get("serverkey")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let client = headers
        .get("clientkey")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    same_secret(server, &config.server_key)
        && config.clients.keys().any(|key| same_secret(client, key))
}

async fn authenticate(
    State(state): State<Arc<Service>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    // 读锁必须在 await 前释放，否则中间件的 future 不是 Send
    let allowed = {
        let config = state
            .config
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        authorized(&config, request.headers())
    };
    if !allowed {
        return (StatusCode::BAD_REQUEST, Json(json!({"res":300}))).into_response();
    }
    next.run(request).await
}

async fn dispatch(
    State(state): State<Arc<Service>>,
    Path(action): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let config = state
        .config
        .read()
        .map(|config| config.clone())
        .unwrap_or_else(|poison| poison.into_inner().clone());
    // 请求体先整份落到 staging：几 GB 的备份包不能进内存
    let upload = match receive(&config.data_dir, body).await {
        Ok(value) => value,
        Err(error) => return fail(error),
    };
    let body = match &upload {
        Some(path) => store::Body::File(path.clone()),
        None => store::Body::Empty,
    };
    let result = tokio::task::spawn_blocking(move || {
        let mut store = state.store.lock().map_err(|_| Error::new("err.cloudIo"))?;
        store.handle(&config, &action, &headers, &body)
    })
    .await;
    if let Some(path) = upload {
        let _ = fs::remove_file(path);
    }
    match result {
        Ok(Ok(store::Reply::Json(value))) => {
            let status = if value["res"] == 100 {
                StatusCode::OK
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, Json(value)).into_response()
        }
        Ok(Ok(store::Reply::Zip(bytes))) => (
            [(axum::http::header::CONTENT_TYPE, "application/zip")],
            bytes,
        )
            .into_response(),
        Ok(Ok(store::Reply::Bytes(bytes))) => (
            [(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
            bytes,
        )
            .into_response(),
        Ok(Ok(store::Reply::File(path))) => match tokio::fs::File::open(&path).await {
            Ok(file) => {
                let len = file.metadata().await.map(|meta| meta.len()).unwrap_or(0);
                (
                    [
                        (
                            axum::http::header::CONTENT_TYPE,
                            "application/octet-stream".to_string(),
                        ),
                        (
                            axum::http::header::CONTENT_LENGTH,
                            len.to_string(),
                        ),
                    ],
                    Body::from_stream(tokio_util::io::ReaderStream::new(file)),
                )
                    .into_response()
            }
            Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"res":500}))).into_response(),
        },
        Ok(Err(err)) => fail(err),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"res":500}))).into_response(),
    }
}

/// 把错误翻成客户端按 res 码识别的响应
///
/// 客户端按 res 码显示错误文案，状态码只用于区分客户端/服务端故障；
/// 106-108 是 M²L 扩展码，客户端 Error::protocol 与此处配对。
fn fail(err: Error) -> Response {
    let (code, status) = match err.key {
        "err.cloudNotEnabled" => (101, StatusCode::BAD_REQUEST),
        "err.cloudMissing" => (102, StatusCode::BAD_REQUEST),
        "err.cloudQuota" | "err.cloudLimit" => (104, StatusCode::BAD_REQUEST),
        "err.cloudConflict" => (105, StatusCode::BAD_REQUEST),
        "err.cloudPath" => (106, StatusCode::BAD_REQUEST),
        "err.cloudArchive" => (107, StatusCode::BAD_REQUEST),
        "err.cloudBusy" => (108, StatusCode::SERVICE_UNAVAILABLE),
        "err.cloudIo" => (500, StatusCode::INTERNAL_SERVER_ERROR),
        _ => (400, StatusCode::BAD_REQUEST),
    };
    // 顺带回传错误键与细节：res 码只覆盖协议层那几种，内部错误（解析失败、设置不对）
    // 光靠码只能显示"格式无效"，客户端按这两项给出具体原因
    (
        status,
        Json(json!({"res":code,"key":err.key,"detail":err.detail})),
    )
        .into_response()
}

/// 把请求体整份写到 staging 下的临时文件
///
/// 空请求体返回 None；超限直接拒绝，不落盘。
async fn receive(root: &FsPath, body: Body) -> Result<Option<PathBuf>> {
    use tokio::io::AsyncWriteExt;
    let mut stream = body.into_data_stream();
    let mut file: Option<(PathBuf, tokio::fs::File)> = None;
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| Error::new("err.cloudIo"))?;
        if chunk.is_empty() {
            continue;
        }
        total = total.saturating_add(chunk.len() as u64);
        if total > crate::cloud::MAX_UPLOAD {
            if let Some((path, _)) = file.take() {
                let _ = fs::remove_file(path);
            }
            return Err(Error::new("err.cloudLimit"));
        }
        if file.is_none() {
            let dir = root.join("staging");
            fs::create_dir_all(&dir)?;
            let path = dir.join(format!("upload-{}.part", uuid::Uuid::new_v4()));
            let handle = tokio::fs::File::create(&path)
                .await
                .map_err(|_| Error::new("err.cloudIo"))?;
            file = Some((path, handle));
        }
        let Some((_, handle)) = file.as_mut() else {
            return Err(Error::new("err.cloudIo"));
        };
        handle
            .write_all(&chunk)
            .await
            .map_err(|_| Error::new("err.cloudIo"))?;
    }
    match file {
        Some((path, mut handle)) => {
            handle
                .flush()
                .await
                .map_err(|_| Error::new("err.cloudIo"))?;
            Ok(Some(path))
        }
        None => Ok(None),
    }
}

fn validate(config: &Config) -> Result<()> {
    if config.server_key.len() < 16
        || config
            .clients
            .iter()
            .any(|(key, quota)| key.len() < 16 || *quota == 0)
    {
        return Err(Error::new("err.cloudSettings"));
    }
    Ok(())
}

impl Server {
    /// 初始化数据目录并构造路由，不绑定网络端口。
    ///
    /// - `config`: 授权列表、配额和存储目录
    /// - `path`: 配置文件路径，控制台改完配置后从这里重载；测试可传 None
    ///
    /// # 返回值
    ///
    /// 可启动的服务，配置或数据目录非法时返回错误。
    pub fn new(config: Config, path: Option<PathBuf>) -> Result<Self> {
        validate(&config)?;
        let store = store::Store::new(&config.data_dir)?;
        let config = Arc::new(RwLock::new(config));
        let state = Arc::new(Service {
            config: config.clone(),
            store: Mutex::new(store),
        });
        let router = Router::new()
            .route("/{action}", post(dispatch))
            .layer(middleware::from_fn_with_state(state.clone(), authenticate))
            .with_state(state);
        Ok(Self {
            router,
            config,
            path,
        })
    }

    /// 读取当前运行时配置快照。
    ///
    /// # 返回值
    ///
    /// 调用方可独立修改的副本。
    pub fn config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// 从配置文件重载账户与配额，控制台命令写回后调用。
    ///
    /// 数据目录不能在运行中更换，换了会返回配置错误。
    pub fn reload(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let next = read_config(path)?;
        validate(&next)?;
        let current = self
            .config
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if next.data_dir != current.data_dir || next.listen != current.listen {
            return Err(Error::new("err.cloudSettings"));
        }
        *self.config.write().unwrap_or_else(|poison| poison.into_inner()) = next;
        Ok(())
    }
}

/// 初始化数据目录并构造路由，不绑定网络端口。
///
/// - `config`: 授权列表、配额和存储目录
///
/// # 返回值
///
/// 可交给 axum::serve 的 Router，配置或数据目录非法时返回错误。
pub fn router(config: Config) -> Result<Router> {
    Ok(Server::new(config, None)?.router)
}

/// 只露密钥前几位，避免列表把整份密钥再抄一遍。
///
/// - `key`: 客户端密钥
///
/// # 返回值
///
/// 前 4 个字符加省略号。
pub fn mask_key(key: &str) -> String {
    let head: String = key.chars().take(4).collect();
    format!("{head}…")
}

/// 生成给某个客户端密钥的连接链接。
///
/// - `config`: 服务器配置
/// - `client_key`: 已在 `Clients` 里授权的密钥
///
/// # 返回值
///
/// 可粘贴进启动器的链接；密钥未授权时返回 `None`。
pub fn link_for(config: &Config, client_key: &str) -> Option<String> {
    config.clients.contains_key(client_key).then(|| {
        crate::cloud::link::encode(
            &crate::cloud::client::Settings {
                server: public_server(config),
                server_key: config.server_key.clone(),
                client_key: client_key.to_string(),
            },
            "",
            "",
        )
    })
}

/// 读取不解析相对数据目录的原始配置，供管理命令改完再写回。
///
/// - `path`: 配置文件路径
///
/// # 返回值
///
/// 原样读出的配置，`DataDir` 保持文件里的写法。
pub fn read_config_raw(path: &std::path::Path) -> Result<Config> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

/// 原子写回配置，不写 BOM，失败时保留原文件。
///
/// - `path`: 配置文件路径
/// - `config`: 新配置
///
/// # 返回值
///
/// 写入失败时返回 IO 错误。
pub fn write_config(path: &std::path::Path, config: &Config) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    replace_file(path, &serde_json::to_vec_pretty(config)?)?;
    Ok(())
}

/// 原子替换文件：先写 `.json.new`，旧文件转 `.json.old`，替换失败时回滚。
///
/// 配置与实例元数据共用这一份实现，别处不要再各抄一遍。
///
/// - `path`: 目标文件
/// - `bytes`: 新内容
///
/// # 返回值
///
/// 写入或替换失败时返回 IO 错误，此时原文件保持不变。
pub(crate) fn replace_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let staging = path.with_extension("json.new");
    fs::write(&staging, bytes)?;
    let backup = path.with_extension("json.old");
    if backup.exists() {
        fs::remove_file(&backup)?;
    }
    if path.exists() {
        fs::rename(path, &backup)?;
    }
    if let Err(error) = fs::rename(&staging, path) {
        if backup.exists() {
            fs::rename(&backup, path)?;
        }
        return Err(error);
    }
    if backup.exists() {
        fs::remove_file(backup)?;
    }
    Ok(())
}

/// 把配置里的数据目录按配置文件所在目录解析成绝对路径。
///
/// - `path`: 配置文件路径
/// - `config`: 原始配置
///
/// # 返回值
///
/// 数据根目录；相对路径以配置文件所在目录为基准。
pub fn resolve_data_dir(path: &std::path::Path, config: &Config) -> std::path::PathBuf {
    if config.data_dir.is_absolute() {
        return config.data_dir.clone();
    }
    path.parent()
        .unwrap_or(std::path::Path::new("."))
        .join(&config.data_dir)
}

/// 生成一段随机密钥，32 字节 base64url 编码。
///
/// # 返回值
///
/// 以 `mml_` 开头的密钥，长度足够通过配置校验。
pub fn generate_key() -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use rand_core::{OsRng, RngCore};
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!("mml_{}", URL_SAFE_NO_PAD.encode(bytes))
}

/// 解析 `1G`、`512M`、`1048576` 这类容量写法。
///
/// - `text`: 用户输入的容量，单位按 1024 进制
///
/// # 返回值
///
/// 字节数；格式非法或为 0 时返回说明文本。
pub fn parse_size(text: &str) -> std::result::Result<u64, String> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value = number
        .parse::<f64>()
        .map_err(|_| format!("invalid size: {text}"))?;
    let multiplier = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1u64,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        "T" | "TB" | "TIB" => 1024u64 * 1024 * 1024 * 1024,
        _ => return Err(format!("unknown size unit: {unit}")),
    };
    let bytes = value * multiplier as f64;
    if !bytes.is_finite() || bytes < 1.0 || bytes > u64::MAX as f64 {
        return Err(format!("size out of range: {text}"));
    }
    Ok(bytes as u64)
}

/// 把字节数格式化成便于阅读的容量。
///
/// - `bytes`: 字节数
///
/// # 返回值
///
/// 如 `1.5 GiB`；不足 1 KiB 时显示字节。
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// 生成链接时使用的服务器地址。
fn public_server(config: &Config) -> String {
    let url = config.public_url.trim().trim_end_matches('/');
    if !url.is_empty() {
        return url.to_string();
    }
    let listen = config.listen.trim();
    let listen = listen
        .strip_prefix("0.0.0.0:")
        .map(|port| format!("127.0.0.1:{port}"))
        .unwrap_or_else(|| listen.to_string());
    if listen.starts_with("http://") || listen.starts_with("https://") {
        listen
    } else {
        format!("http://{listen}")
    }
}

/// 读取无 BOM 的 JSON 配置，相对数据目录按配置文件所在目录解析。
///
/// - `path`: 配置文件路径
///
/// # 返回值
///
/// 规范化数据目录后的配置。
pub fn read_config(path: &std::path::Path) -> Result<Config> {
    let mut config: Config = serde_json::from_slice(&fs::read(path)?)?;
    if config.data_dir.is_relative() {
        config.data_dir = path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join(config.data_dir);
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_sizes() {
        assert_eq!(parse_size("1G").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_size("512M").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_size("1048576").unwrap(), 1048576);
        assert_eq!(parse_size("1.5MiB").unwrap(), 1024 * 1024 * 3 / 2);
        assert!(parse_size("").is_err());
        assert!(parse_size("0G").is_err());
        assert!(parse_size("1X").is_err());
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1024), "1.0 KiB");
    }

    #[test]
    fn generated_keys_are_unique_and_long_enough() {
        let first = generate_key();
        let second = generate_key();
        assert!(first.starts_with("mml_"));
        assert!(first.len() >= 16);
        assert_ne!(first, second);
    }

    #[test]
    fn config_roundtrip_keeps_relative_data_dir_and_writes_no_bom() {
        let root = crate::testutil::temp_path(format!("cloud-config-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("cloud-server.json");
        let client = generate_key();
        let config = Config {
            listen: "127.0.0.1:48080".into(),
            data_dir: PathBuf::from("data"),
            server_key: generate_key(),
            public_url: String::new(),
            clients: BTreeMap::from([(client.clone(), 1024)]),
            names: BTreeMap::new(),
        };
        write_config(&path, &config).unwrap();

        let raw = fs::read(&path).unwrap();
        assert_eq!(raw.first(), Some(&b'{'));
        let read = read_config_raw(&path).unwrap();
        assert_eq!(read.data_dir, PathBuf::from("data"));
        assert_eq!(read.clients.get(&client), Some(&1024));
        assert_eq!(resolve_data_dir(&path, &read), root.join("data"));
    }

    #[test]
    fn reload_applies_new_accounts() {
        let root = crate::testutil::temp_path(format!("cloud-reload-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("cloud-server.json");
        let first = generate_key();
        let config = Config {
            listen: "127.0.0.1:48080".into(),
            data_dir: PathBuf::from("data"),
            server_key: generate_key(),
            public_url: String::new(),
            clients: BTreeMap::from([(first.clone(), 1024)]),
            names: BTreeMap::new(),
        };
        write_config(&path, &config).unwrap();
        let server = Server::new(read_config(&path).unwrap(), Some(path.clone())).unwrap();
        assert_eq!(server.config().clients.len(), 1);

        let mut next = config.clone();
        let second = generate_key();
        next.clients.insert(second.clone(), 2048);
        write_config(&path, &next).unwrap();
        server.reload().unwrap();
        assert_eq!(server.config().clients.len(), 2);
        assert_eq!(server.config().clients.get(&second), Some(&2048));
    }
}
