//! 存档的云端身份
//!
//! 存档靠一个稳定的 UUID 在本地与云端之间对应：本地新建的存档首次上传时分配，
//! 从云端拉下来的存档沿用包里的那个。UUID 写在存档目录内的 `cloud_save.json`，
//! 打包时会自动进包；实例根目录另存一份 `uuid → 目录名` 的索引供列表匹配。

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cloud::{Result, read_json, write_json};

/// 存档身份文件名，放在存档目录内
pub const SAVE_META_FILE: &str = "cloud_save.json";

/// 实例里的存档身份索引文件名
pub const SAVE_INDEX_FILE: &str = "cloud_saves.json";

/// 一个存档的云端身份
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SaveMeta {
    /// 云端存档 UUID，第一次上传时生成
    pub uuid: String,
    /// 存档显示名，取 level.dat 里的名字；读不到时退回目录名
    #[serde(default)]
    pub name: String,
}

impl SaveMeta {
    /// 读存档目录里的身份文件
    ///
    /// - `dir`: 本地存档目录
    ///
    /// # 返回值
    ///
    /// 身份；没有身份文件或格式不对时返回 `None`
    pub fn read(dir: &Path) -> Option<Self> {
        read_json(&dir.join(SAVE_META_FILE))
    }

    /// 写入存档目录里的身份文件
    ///
    /// - `dir`: 本地存档目录
    ///
    /// # 返回值
    ///
    /// 写入结果
    pub fn write(&self, dir: &Path) -> Result<()> {
        write_json(&dir.join(SAVE_META_FILE), self)
    }

    /// 取存档身份，没有就分配一个新的并写入
    ///
    /// - `dir`: 本地存档目录
    /// - `name`: 显示名，写进身份文件
    ///
    /// # 返回值
    ///
    /// 已存在或新建的身份
    pub fn ensure(dir: &Path, name: &str) -> Result<Self> {
        if let Some(meta) = Self::read(dir) {
            return Ok(meta);
        }
        let meta = Self {
            uuid: Uuid::new_v4().to_string(),
            name: name.to_string(),
        };
        meta.write(dir)?;
        Ok(meta)
    }
}

/// 实例级的存档 uuid → 目录名索引
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SaveIndex {
    /// 存档 UUID 到目录名
    #[serde(default)]
    pub saves: BTreeMap<String, String>,
}

impl SaveIndex {
    /// 读实例根目录下的索引文件
    ///
    /// - `base`: 实例根目录
    ///
    /// # 返回值
    ///
    /// 索引；文件不存在或格式不对时返回空索引
    pub fn read(base: &Path) -> Self {
        read_json(&base.join(SAVE_INDEX_FILE)).unwrap_or_default()
    }

    /// 写回索引文件
    ///
    /// - `base`: 实例根目录
    ///
    /// # 返回值
    ///
    /// 写入结果
    pub fn write(&self, base: &Path) -> Result<()> {
        write_json(&base.join(SAVE_INDEX_FILE), self)
    }

    /// 登记一个 uuid 与目录名的对应
    ///
    /// - `uuid`: 存档 UUID
    /// - `dir`: 本地目录名
    pub fn bind(&mut self, uuid: &str, dir: &str) {
        self.saves.insert(uuid.to_string(), dir.to_string());
    }

    /// 按 uuid 查本地目录名
    ///
    /// - `uuid`: 存档 UUID
    ///
    /// # 返回值
    ///
    /// 目录名；没有这个存档时返回 `None`
    pub fn dir_of(&self, uuid: &str) -> Option<&str> {
        self.saves.get(uuid).map(String::as_str)
    }

    /// 按目录名查 uuid
    ///
    /// - `dir`: 本地目录名
    ///
    /// # 返回值
    ///
    /// 存档 UUID；本地新建还没上传过时返回 `None`
    pub fn uuid_of(&self, dir: &str) -> Option<&str> {
        self.saves
            .iter()
            .find(|(_, value)| value.as_str() == dir)
            .map(|(uuid, _)| uuid.as_str())
    }

    /// 删除一条登记
    ///
    /// - `uuid`: 存档 UUID
    pub fn remove(&mut self, uuid: &str) {
        self.saves.remove(uuid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_is_created_once_and_reused() {
        let dir = crate::testutil::temp_path(format!("cloud-save-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = SaveMeta::ensure(&dir, "世界").unwrap();
        let second = SaveMeta::ensure(&dir, "别的名字").unwrap();
        assert_eq!(first.uuid, second.uuid);
        assert_eq!(second.name, "世界");
        assert!(dir.join(SAVE_META_FILE).is_file());
    }

    #[test]
    fn index_binds_both_directions() {
        let mut index = SaveIndex::default();
        index.bind("uuid-1", "world");
        assert_eq!(index.dir_of("uuid-1"), Some("world"));
        assert_eq!(index.uuid_of("world"), Some("uuid-1"));
        index.remove("uuid-1");
        assert_eq!(index.dir_of("uuid-1"), None);
    }
}
