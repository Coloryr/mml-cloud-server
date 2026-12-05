//! 实例的云同步文件清单：勾选了哪些文件、上次上传时它们长什么样。
//!
//! 清单放在实例根目录的 `cloud_files.json`：勾选是用户的长期选择，换窗口、重开启动器都要还在；
//! 「已同步」靠体积与修改时间跟上次上传时比对，不为它重算哈希。

use std::{collections::BTreeMap, path::Path};

use serde::{Deserialize, Serialize};

use crate::cloud::{Result, read_json, write_json};

/// 清单文件名，放在实例根目录
pub const SELECTION_FILE: &str = "cloud_files.json";

/// 一个文件上次上传时的样子
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SyncedFile {
    /// 上传时的字节数
    pub size: u64,
    /// 上传时的修改时间，UTC RFC3339；取不到时为空串
    pub modified: String,
}

/// 实例的云同步文件清单
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct FileSelection {
    /// 用户是不是真的选过：界面上点过「上传选中」才置位。
    /// 新建实例时上传身份文件也会写出清单，那时候并没有选过，界面要按默认全勾展示
    pub chosen: bool,
    /// 勾选的文件，相对实例根目录
    pub checked: Vec<String>,
    /// 上次上传时的体积与修改时间，键是相对路径
    pub synced: BTreeMap<String, SyncedFile>,
}

impl FileSelection {
    /// 读实例根目录下的清单
    ///
    /// - `base`: 实例根目录
    ///
    /// # 返回值
    ///
    /// 清单；还没有清单文件时返回 `None`，调用方据此决定默认勾选
    pub fn read(base: &Path) -> Option<Self> {
        read_json(&base.join(SELECTION_FILE))
    }

    /// 写回清单，先写临时文件再改名
    ///
    /// - `base`: 实例根目录
    ///
    /// # 返回值
    ///
    /// 写入结果
    pub fn write(&self, base: &Path) -> Result<()> {
        write_json(&base.join(SELECTION_FILE), self)
    }

    /// 这份清单是不是用户真选过
    ///
    /// # 返回值
    ///
    /// 只有上传记录、没记过勾选的老清单返回 `false`，调用方据此按默认全选
    pub fn has_choice(&self) -> bool {
        self.chosen || !self.checked.is_empty()
    }

    /// 记下一个文件当前的样子，算作已同步
    ///
    /// - `path`: 相对实例根目录的路径
    /// - `size`: 当前字节数
    /// - `modified`: 当前修改时间，UTC RFC3339
    pub fn mark(&mut self, path: &str, size: u64, modified: &str) {
        self.synced.insert(
            path.to_string(),
            SyncedFile {
                size,
                modified: modified.to_string(),
            },
        );
    }

    /// 本地文件是不是跟上次上传时一样
    ///
    /// - `path`: 相对实例根目录的路径
    /// - `size`: 当前字节数
    /// - `modified`: 当前修改时间，UTC RFC3339
    ///
    /// # 返回值
    ///
    /// 没记录过、体积或修改时间对不上都返回 `false`
    pub fn is_synced(&self, path: &str, size: u64, modified: &str) -> bool {
        self.synced
            .get(path)
            .is_some_and(|item| item.size == size && item.modified == modified)
    }

    /// 把某几类路径从「已同步」记录里剔掉，写回时一起清掉历史遗留
    ///
    /// - `skip`: 不该记进清单的路径判断
    pub fn prune(&mut self, skip: impl Fn(&str) -> bool) {
        self.synced.retain(|path, _| !skip(path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn selection_roundtrips_and_reports_synced() {
        let dir = crate::testutil::temp_path(format!("cloud-selection-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // 还没有清单：调用方据此默认全选
        assert!(FileSelection::read(&dir).is_none());

        let mut selection = FileSelection::default();
        // 没记过勾选：界面按默认全选，不能当成"用户一个都没勾"
        assert!(!selection.has_choice());
        selection.chosen = true;
        assert!(selection.has_choice());
        selection.checked = vec!["game.json".to_string(), ".minecraft/config/a.toml".to_string()];
        selection.mark("game.json", 12, "2026-12-04T00:00:00+00:00");
        selection.write(&dir).unwrap();

        let read = FileSelection::read(&dir).unwrap();
        assert_eq!(read.checked, selection.checked);
        assert!(read.is_synced("game.json", 12, "2026-12-04T00:00:00+00:00"));
        // 体积或修改时间变了就不再算已同步
        assert!(!read.is_synced("game.json", 13, "2026-12-04T00:00:00+00:00"));
        assert!(!read.is_synced("game.json", 12, "2026-12-05T00:00:00+00:00"));
        assert!(!read.is_synced(".minecraft/config/a.toml", 12, "2026-12-04T00:00:00+00:00"));
        // 剪枝：身份文件不进清单
        let mut pruned = read.clone();
        pruned.prune(|path| path == "game.json");
        assert!(pruned.synced.is_empty());
    }
}
