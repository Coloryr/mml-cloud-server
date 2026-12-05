//! 测试专用工具：把临时目录统一放到仓库的 `target/temp` 下
//!
//! **为什么不用 `std::env::temp_dir()`**，即系统 `%TEMP%` / `/tmp`：
//! - 项目约定就是"临时文件放 `target/temp`"，见 AGENTS.md §6，不放系统盘 ——
//!   系统临时目录会被清理，测试留下的样本下次就找不到了；
//! - 测试产物散在 `%TEMP%` 里，一个用例一个随机名，排查时根本找不到；
//! - `target/` 已在 `.gitignore` 里，放这儿天然不会被误提交。
//!
//! **为什么单独成模块**："仓库根在哪"必须只有一份实现 —— 各处自己拼路径迟早写歪。
//! 只在测试里用，但 `#[cfg(test)]` 收不住：`tests/` 下的集成测试链接的是普通编译的
//! 本库，所以模块保持无条件公开（体积可忽略）。

use std::path::{Path, PathBuf};

/// 项目根目录
///
/// 单包项目的清单目录就是项目根，编译期直接取 `CARGO_MANIFEST_DIR`；
/// 这样得到的路径**不含 `..`**，写进日志、做前缀比较都干净。
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// 测试临时目录的根：`<仓库根>/target/temp`
///
/// 只返回路径，**不创建目录** —— 各用例本来就会 `create_dir_all`，
/// 有些还要先 `remove_dir_all` 清掉上一次的残留，这里替它们建反而碍事。
///
/// # 返回值
///
/// `<仓库根>/target/temp`
pub fn temp_dir() -> PathBuf {
    repo_root().join("target").join("temp")
}

/// 测试临时目录下的一个路径，目录名 / 文件名由调用方给
///
/// 一般用法：`mml_cloud_server::testutil::temp_path(format!("mml-xxx-{}", Uuid::new_v4()))`
///
/// - `name`: 目录名或文件名，相对临时目录
///
/// # 返回值
///
/// 临时目录下拼出来的路径，不创建目录
pub fn temp_path(name: impl AsRef<Path>) -> PathBuf {
    temp_dir().join(name)
}

#[cfg(test)]
#[path = "../tests/unit/testutil_tests.rs"]
mod tests;
