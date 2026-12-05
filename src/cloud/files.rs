//! 云同步的两份文档
//!
//! - `modfileinfo.json`：模组与资源包的在线信息，格式与实例里的在线信息文件一致
//! - `manifest.json`：云端文件清单，说明每个文件是"在线可取"还是"存在云端 files/ 下"

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 一个模组 / 资源包的在线信息，与实例里的 `OnlineInfoObj` 同格式
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModFileInfo {
    /// 游戏目录下的相对目录，如 `mods`
    #[serde(rename = "Path")]
    pub path: String,
    /// 显示名
    #[serde(rename = "Name")]
    pub name: String,
    /// 文件名
    #[serde(rename = "File")]
    pub file: String,
    /// SHA1
    #[serde(rename = "SHA1")]
    pub sha1: String,
    /// 下载地址
    #[serde(rename = "Url")]
    pub url: String,
    /// 平台项目 id
    #[serde(rename = "ModId")]
    pub modid: String,
    /// 平台文件 id
    #[serde(rename = "FileId")]
    pub fileid: String,
}

/// 在线信息表，键与实例里的在线信息文件一致
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModFileInfoList {
    /// 按模组 id 排列的在线信息
    #[serde(flatten)]
    pub entries: BTreeMap<String, ModFileInfo>,
}

impl ModFileInfoList {
    /// 按目录与文件名查一条记录
    ///
    /// - `dir`: 游戏目录下的相对目录，如 `mods`
    /// - `file`: 文件名
    ///
    /// # 返回值
    ///
    /// 命中时返回该记录
    pub fn find(&self, dir: &str, file: &str) -> Option<&ModFileInfo> {
        self.entries
            .values()
            .find(|item| item.path == dir && item.file == file)
    }

    /// 从 JSON 字节解析
    ///
    /// - `bytes`: `modfileinfo.json` 的内容
    ///
    /// # 返回值
    ///
    /// 在线信息表；格式不对时返回错误
    pub fn from_bytes(bytes: &[u8]) -> crate::cloud::Result<Self> {
        Ok(serde_json::from_slice(bytes)?)
    }
}

/// 一个文件的来源
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum FileSource {
    /// 按 `modfileinfo.json` 里的地址在线下载
    Online,
    /// 存在云端 `files/` 下
    Stored,
}

/// 清单里的一条文件记录
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CloudFile {
    /// 相对实例根目录的路径，统一斜杠，如 `.minecraft/mods/x.jar`
    pub path: String,
    /// 文件 SHA1，下载后校验用；与在线信息一样用 SHA1 作键
    #[serde(rename = "SHA1", alias = "Sha1", default)]
    pub sha1: String,
    /// 文件大小，单位字节
    #[serde(default)]
    pub size: u64,
    /// 来源
    pub source: FileSource,
}

/// 一个实例的云端文件清单
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CloudFiles {
    /// 全部文件
    #[serde(default)]
    pub files: Vec<CloudFile>,
}

impl CloudFiles {
    /// 按相对路径查一条记录
    ///
    /// - `path`: 相对实例根目录的路径
    ///
    /// # 返回值
    ///
    /// 命中时返回该记录
    pub fn get(&self, path: &str) -> Option<&CloudFile> {
        self.files.iter().find(|item| item.path == path)
    }

    /// 序列化成 JSON 字节
    ///
    /// # 返回值
    ///
    /// UTF-8 的 JSON；序列化失败时返回错误
    pub fn to_bytes(&self) -> crate::cloud::Result<Vec<u8>> {
        Ok(serde_json::to_vec_pretty(self)?)
    }

    /// 从 JSON 字节解析
    ///
    /// - `bytes`: 清单 JSON
    ///
    /// # 返回值
    ///
    /// 清单；格式不对时返回错误
    pub fn from_bytes(bytes: &[u8]) -> crate::cloud::Result<Self> {
        Ok(serde_json::from_slice(bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_roundtrips_both_sources() {
        let list = CloudFiles {
            files: vec![
                CloudFile {
                    path: ".minecraft/mods/a.jar".into(),
                    sha1: "a".repeat(40),
                    size: 12,
                    source: FileSource::Online,
                },
                CloudFile {
                    path: ".minecraft/resourcepacks/b.zip".into(),
                    sha1: "b".repeat(40),
                    size: 34,
                    source: FileSource::Stored,
                },
            ],
        };
        let back = CloudFiles::from_bytes(&list.to_bytes().unwrap()).unwrap();
        assert_eq!(back.files.len(), 2);
        assert_eq!(back.get(".minecraft/resourcepacks/b.zip").unwrap().size, 34);
    }

    #[test]
    fn mod_info_uses_instance_field_names() {
        let mut list = ModFileInfoList::default();
        list.entries.insert(
            "123".into(),
            ModFileInfo {
                path: "mods".into(),
                name: "示例".into(),
                file: "a.jar".into(),
                sha1: "c".repeat(40),
                url: "https://example.com/a.jar".into(),
                modid: "123".into(),
                fileid: "456".into(),
            },
        );
        let text = serde_json::to_string(&list).unwrap();
        assert!(text.contains("\"Path\":\"mods\""));
        assert!(text.contains("\"ModId\":\"123\""));
        let back = ModFileInfoList::from_bytes(text.as_bytes()).unwrap();
        assert!(back.find("mods", "a.jar").is_some());
    }
}
