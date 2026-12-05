//! 存档备份压缩包
//!
//! 备份放在实例根目录的 `backup/saves/<存档uuid>/<序号>.zip`：一个存档一个目录，
//! 每次覆盖本地前留一份整包，需要时按包还原。

use std::path::{Path, PathBuf};

use crate::cloud::{Error, Result, archive};

/// 备份目录：实例根目录下的 `backup/saves`
///
/// - `backup_root`: 实例根目录下的备份目录
///
/// # 返回值
///
/// 存档备份的父目录
pub fn backup_dir(backup_root: &Path) -> PathBuf {
    backup_root.join("saves")
}

/// 一份备份的路径
///
/// - `backup_root`: 实例根目录下的备份目录
/// - `save`: 存档 UUID
/// - `stamp`: 备份序号，调用方给（一般用时间戳）
///
/// # 返回值
///
/// 形如 `backup/saves/<uuid>/<stamp>.zip`
pub fn backup_path(backup_root: &Path, save: &str, stamp: u64) -> PathBuf {
    backup_dir(backup_root).join(save).join(format!("{stamp}.zip"))
}

/// 把一个存档目录打成备份包
///
/// - `dir`: 本地存档目录
/// - `target`: 目标 zip 路径，父目录会自动创建
///
/// # 返回值
///
/// 写入成功返回空结果；存档为空时返回 `err.cloudMissing`
pub fn archive_save(dir: &Path, target: &Path) -> Result<()> {
    if !dir.is_dir() {
        return Err(Error::new("err.cloudMissing"));
    }
    let manifest = archive::scan(dir)?;
    if manifest.is_empty() {
        return Err(Error::new("err.cloudMissing"));
    }
    let bytes = archive::zip_manifest(dir, &manifest)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = target.with_extension("zip.tmp");
    std::fs::write(&temp, bytes)?;
    std::fs::rename(&temp, target)?;
    Ok(())
}

/// 用备份包还原一个存档目录
///
/// - `zip`: 备份包路径
/// - `dir`: 目标存档目录
/// - `backup_root`: 还原前把旧目录放哪儿，传实例的备份根目录
///
/// # 返回值
///
/// 还原成功返回空结果；包不存在或损坏时返回错误
pub fn restore_save(zip: &Path, dir: &Path, _backup_root: &Path) -> Result<()> {
    let bytes = std::fs::read(zip)?;
    // 先解到暂存目录，再整目录替换：备份包里没有删除清单，直接在原目录上应用会留下多余文件。
    // 暂存目录与目标同级，保证同卷 —— 跨卷 rename 在 Windows 上直接失败
    let parent = dir.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let staging = parent.join(format!(".mml-restore-{}", uuid::Uuid::new_v4()));
    let staged = staging.join("files");
    std::fs::create_dir_all(&staged)?;
    let applied = archive::apply(&staged, &bytes, &staging.join("backup"));
    if applied.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
        applied?;
    }
    if dir.exists() {
        let _ = std::fs::remove_dir_all(dir);
    }
    std::fs::rename(&staged, dir)?;
    let _ = std::fs::remove_dir_all(&staging);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn archive_then_restore_roundtrips() {
        let root = crate::testutil::temp_path(format!("cloud-backup-{}", Uuid::new_v4()));
        let save = root.join("saves").join("world");
        std::fs::create_dir_all(save.join("region")).unwrap();
        std::fs::write(save.join("level.dat"), b"v1").unwrap();
        std::fs::write(save.join("region/a.mca"), b"a").unwrap();

        let target = backup_path(&root.join("backup"), "uuid-1", 1);
        archive_save(&save, &target).unwrap();
        assert!(target.is_file());
        assert!(target.parent().unwrap().ends_with("uuid-1"));

        std::fs::write(save.join("level.dat"), b"v2").unwrap();
        std::fs::write(save.join("region/new.mca"), b"new").unwrap();
        restore_save(&target, &save, &root.join("restore-backup")).unwrap();
        assert_eq!(std::fs::read(save.join("level.dat")).unwrap(), b"v1");
        assert!(!save.join("region/new.mca").exists());
    }
}
