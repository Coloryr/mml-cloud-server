//! 云同步连接链接：把服务器地址与两把密钥打包成一段可粘贴的文本。
//!
//! 链接只用于把连接参数带进启动器，不参与鉴权；粘贴后仍由服务端校验密钥。

use crate::cloud::{Error, Result, client::Settings};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use url::Url;

/// 链接前缀，后面直接跟 base64url 编码的载荷。
pub const LINK_PREFIX: &str = "mmlcloud://connect?d=";

/// 链接载荷，字段名固定，旧版本缺少的字段按空串处理。
#[derive(Serialize, Deserialize)]
struct Payload {
    /// 格式版本，当前为 1。
    v: u8,
    /// 服务器根地址。
    server: String,
    /// 服务器共享密钥。
    #[serde(rename = "serverKey")]
    server_key: String,
    /// 客户端独立密钥。
    #[serde(rename = "clientKey")]
    client_key: String,
    /// 可选的云端实例 UUID，缺省表示只带服务器连接。
    #[serde(default, rename = "remoteUuid")]
    remote_uuid: String,
    /// 可选的显示名，只用于界面提示。
    #[serde(default)]
    name: String,
}

/// 从链接解析出的连接信息。
#[derive(Debug)]
pub struct Link {
    /// 服务器地址与两把密钥。
    pub settings: Settings,
    /// 云端实例 UUID；链接没带时为空串。
    pub remote_uuid: String,
    /// 链接显示名；没带时为空串。
    pub name: String,
}

/// 生成一段可粘贴的连接链接。
///
/// - `settings`: 服务器地址与密钥
/// - `remote_uuid`: 云端实例 UUID，空串表示只分享服务器连接
/// - `name`: 链接显示名，空串表示不显示
///
/// # 返回值
///
/// 形如 `mmlcloud://connect?d=...` 的文本；地址或密钥为空时仍原样编码，
/// 由粘贴方在保存时校验。
pub fn encode(settings: &Settings, remote_uuid: &str, name: &str) -> String {
    let payload = Payload {
        v: 1,
        server: settings.server.trim().trim_end_matches('/').to_string(),
        server_key: settings.server_key.clone(),
        client_key: settings.client_key.clone(),
        remote_uuid: remote_uuid.trim().to_string(),
        name: name.trim().to_string(),
    };
    let bytes = serde_json::to_vec(&payload).expect("link payload");
    format!("{LINK_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes))
}

/// 解析粘贴进来的连接链接。
///
/// 接受完整链接，也接受只复制了 `d=` 后面那段的 base64url 文本。
///
/// - `text`: 用户粘贴的文本，前后空白会被去掉
///
/// # 返回值
///
/// 见 [`Link`]；不是链接、载荷损坏或服务器地址非法时返回 `err.cloudSettings`。
pub fn decode(text: &str) -> Result<Link> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::new("err.cloudSettings"));
    }
    let data = if let Some(rest) = text.strip_prefix("mmlcloud://") {
        let url = Url::parse(&format!("mmlcloud://{rest}"))
            .map_err(|_| Error::new("err.cloudSettings"))?;
        url.query_pairs()
            .find(|(key, _)| key == "d")
            .map(|(_, value)| value.into_owned())
            .ok_or_else(|| Error::new("err.cloudSettings"))?
    } else if text.starts_with("http://") || text.starts_with("https://") {
        return Err(Error::new("err.cloudSettings"));
    } else {
        text.trim_start_matches("d=").to_string()
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(data.as_bytes())
        .map_err(|_| Error::new("err.cloudSettings"))?;
    let payload: Payload =
        serde_json::from_slice(&bytes).map_err(|_| Error::new("err.cloudSettings"))?;
    if payload.v != 1 {
        return Err(Error::new("err.cloudSettings"));
    }
    let server = payload.server.trim().trim_end_matches('/').to_string();
    let url = Url::parse(&server).map_err(|_| Error::new("err.cloudSettings"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || payload.server_key.is_empty()
        || payload.client_key.is_empty()
    {
        return Err(Error::new("err.cloudSettings"));
    }
    Ok(Link {
        settings: Settings {
            server,
            server_key: payload.server_key,
            client_key: payload.client_key,
        },
        remote_uuid: payload.remote_uuid.trim().to_string(),
        name: payload.name.trim().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            server: "https://cloud.example.com/".into(),
            server_key: "server-secret-123456789".into(),
            client_key: "client-secret-123456789".into(),
        }
    }

    #[test]
    fn roundtrip_full_link_and_bare_payload() {
        let link = encode(
            &settings(),
            "0f8fad5b-d9cb-469f-a165-70867728950e",
            "好友存档",
        );
        let decoded = decode(&link).unwrap();
        assert_eq!(decoded.settings.server, "https://cloud.example.com");
        assert_eq!(decoded.settings.server_key, "server-secret-123456789");
        assert_eq!(decoded.settings.client_key, "client-secret-123456789");
        assert_eq!(decoded.remote_uuid, "0f8fad5b-d9cb-469f-a165-70867728950e");
        assert_eq!(decoded.name, "好友存档");

        let bare = link.strip_prefix(LINK_PREFIX).unwrap();
        assert_eq!(
            decode(bare).unwrap().settings.client_key,
            "client-secret-123456789"
        );
    }

    #[test]
    fn rejects_other_text_and_bad_server() {
        assert_eq!(
            decode("https://cloud.example.com").unwrap_err().key,
            "err.cloudSettings"
        );
        assert_eq!(decode("not a link").unwrap_err().key, "err.cloudSettings");
        let bad = encode(
            &Settings {
                server: "file:///etc/passwd".into(),
                ..settings()
            },
            "",
            "",
        );
        assert_eq!(decode(&bad).unwrap_err().key, "err.cloudSettings");
    }
}
