//! 路径换算、请求头解码、JSON 读写这类小工具

use super::*;

pub(super) fn remove(path: &Path) -> Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)?;
    } else if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// 配置清单文件名，放在实例根
pub(super) const CONFIG_MANIFEST: &str = "config.json";
/// 旧布局的配置目录名，只在迁移时读取；新布局的配置项直接在实例根
pub(super) const CONFIG_DIR: &str = "config";
/// 模组清单文件名
pub(super) const MODS_MANIFEST: &str = "mods.json";
/// 模组在线信息文件名
pub(super) const MODINFO_FILE: &str = "modinfo.json";
/// 旧布局的模组 / 资源包本体目录名，只在迁移时读取
pub(super) const MODS_DIR: &str = "files";

/// 实例身份文件：存在实例根，不放在配置目录里
pub(super) const IDENTITY_FILES: [&str; 3] = ["game.json", "gui_setting.json", "icon.png"];

/// 一个配置清单键对应的实际文件位置
///
/// 清单键就是实例相对路径，文件直接落在实例根下的同名位置；身份文件不再特殊。
pub(super) fn config_file(instance: &Path, key: &str) -> PathBuf {
    instance.join(key)
}

/// 清单里各键对应文件的字节数之和
///
/// 配置项散落在实例根，只能按清单累加；扫整棵实例树会把存档和备份也算进来。
pub(super) fn manifest_size(root: &Path, manifest: &Manifest) -> u64 {
    manifest
        .keys()
        .filter_map(|key| fs::metadata(root.join(key)).ok())
        .map(|meta| meta.len())
        .sum()
}

/// 模组 / 资源包在云端的落盘路径
///
/// 清单里的键是实例相对路径（`.minecraft/mods/a.jar`），存储时去掉游戏目录那层：
/// 同一个实例只可能有一个游戏目录，再套一层没意义。落到实例根，不另开一级目录。
pub(super) fn mod_file(instance: &Path, relative: &str) -> PathBuf {
    let game = crate::names::names::GAME_DIR;
    let prefix = format!("{game}/");
    let flat = relative.strip_prefix(prefix.as_str()).unwrap_or(relative);
    instance.join(flat)
}

/// 把一个目录树并进另一个目录，同名文件保留已有的
///
/// 两边都有同名目录时递归合并：迁移时 `files/.minecraft/mods` 与 `files/mods` 可能同时存在。
pub(super) fn move_tree(from: &Path, to: &Path) {
    let _ = fs::create_dir_all(to);
    let Ok(entries) = fs::read_dir(from) else {
        return;
    };
    for entry in entries.flatten() {
        let source = entry.path();
        let target = to.join(entry.file_name());
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if target.exists() {
            if is_dir && target.is_dir() {
                move_tree(&source, &target);
            }
            continue;
        }
        let _ = fs::rename(&source, &target);
    }
}

/// 递归删掉已经空了的目录，还有内容的留着等下次启动再迁
pub(super) fn remove_empty_tree(path: &Path) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_empty_tree(&entry.path());
        }
    }
    let _ = fs::remove_dir(path);
}

pub(super) fn header(headers: &HeaderMap, key: &str) -> Result<String> {
    Ok(headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| Error::new("err.cloudProtocol"))?
        .to_string())
}

/// 读取百分号编码的文本请求头，缺省值按空串处理。
pub(super) fn text(headers: &HeaderMap, key: &str) -> Result<String> {
    let Some(value) = headers.get(key).and_then(|v| v.to_str().ok()) else {
        return Ok(String::new());
    };
    let encoded = format!("{key}={value}");
    Ok(url::form_urlencoded::parse(encoded.as_bytes())
        .next()
        .map(|v| v.1.to_string())
        .unwrap_or_default())
}

pub(super) fn name(headers: &HeaderMap) -> Result<String> {
    let decoded = text(headers, "name")?;
    archive::validate_name(&decoded)?;
    Ok(decoded)
}

/// 读取存档图标：存档根目录的 icon.png，超过 1 MiB 就不带。
pub(super) fn icon(files: &Path) -> Result<String> {
    let path = files.join("icon.png");
    if path.metadata().is_ok_and(|meta| meta.len() <= 1024 * 1024) {
        return Ok(STANDARD.encode(fs::read(path)?));
    }
    Ok(String::new())
}

pub(super) fn load<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    if !path.try_exists()? && path.with_extension("json.old").exists() {
        fs::rename(path.with_extension("json.old"), path)?;
    }
    if !path.try_exists()? {
        return Ok(T::default());
    }
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

pub(super) fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    crate::replace_file(path, &serde_json::to_vec(value)?)?;
    Ok(())
}
