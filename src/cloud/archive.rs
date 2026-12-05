//! 跨平台路径校验与差异包。先完整验证压缩包，再在隔离目录应用并替换。

use crate::cloud::{
    DELETE_FILE, Error, MAX_ARCHIVE, MAX_FILES, MAX_PACKAGE, MAX_UNPACKED, Manifest, Result,
};
use sha1::{Digest, Sha1};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

/// 校验纯目录名，同时拒绝 Windows 的设备名与备用数据流。
///
/// - `name`: 目录名
///
/// # 返回值
///
/// 名字非法时返回路径错误。
pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 240
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|c| c.is_control() || "/\\:<>\"|?*".contains(c))
        || matches!(name, "." | "..")
    {
        return Err(Error::new("err.cloudPath"));
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
    {
        return Err(Error::new("err.cloudPath"));
    }
    Ok(())
}

/// 校验包内相对路径，所有平台均使用斜杠分隔。
///
/// - `name`: 清单或压缩包内路径
///
/// # 返回值
///
/// 可直接连接到受控目录的相对路径。
pub fn relative_path(name: &str) -> Result<PathBuf> {
    if name.len() > 2048 {
        return Err(Error::new("err.cloudPath"));
    }
    let mut path = PathBuf::new();
    for component in name.split('/') {
        validate_name(component)?;
        path.push(component);
    }
    Ok(path)
}

fn regular_root(root: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(root)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::new("err.cloudPath"));
    }
    Ok(())
}

/// 扫描普通文件并计算 SHA1，不跟随软链接，不同步 session.lock。
///
/// - `root`: 存档或配置目录
///
/// # 返回值
///
/// 文件清单；目录不存在时返回空表。
pub fn scan(root: &Path) -> Result<Manifest> {
    if !root.try_exists()? {
        return Ok(Manifest::new());
    }
    regular_root(root)?;
    let mut files = Manifest::new();
    let mut total = 0;
    scan_dir(root, root, &mut files, &mut total)?;
    validate_manifest(&files)?;
    Ok(files)
}

/// 同步与打差异包时跳过的系统垃圾文件名，大小写不敏感
///
/// 与 `mml-base::archives` 的压缩清单保持一致：macOS 的目录标记、Windows 的缩略图缓存、
/// Linux 的桌面配置都不该跟着存档到处跑。
fn is_junk_name(name: &str) -> bool {
    const NAMES: &[&str] = &[
        ".DS_Store",
        ".localized",
        ".apdisk",
        ".directory",
        "Thumbs.db",
        "ehthumbs.db",
        "desktop.ini",
        ".Spotlight-V100",
        ".Trashes",
        ".fseventsd",
        ".TemporaryItems",
        "$RECYCLE.BIN",
        "System Volume Information",
        "lost+found",
    ];
    const PREFIXES: &[&str] = &["._", ".Trash-"];
    if name == "Icon\r" {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    NAMES.iter().any(|junk| lower == junk.to_ascii_lowercase())
        || PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
}

fn scan_dir(root: &Path, dir: &Path, files: &mut Manifest, total: &mut u64) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // 系统垃圾文件不同步，也不会被写进差异包
        if is_junk_name(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            return Err(Error::new("err.cloudPath"));
        }
        if meta.is_dir() {
            scan_dir(root, &entry.path(), files, total)?;
        } else if meta.is_file() {
            insert_file(root, &entry.path(), files, total)?;
        }
    }
    Ok(())
}

fn insert_file(root: &Path, path: &Path, files: &mut Manifest, total: &mut u64) -> Result<()> {
    let name = path
        .strip_prefix(root)
        .map_err(|_| Error::new("err.cloudPath"))?
        .to_str()
        .ok_or_else(|| Error::new("err.cloudPath"))?
        .replace('\\', "/");
    relative_path(&name)?;
    if name == DELETE_FILE || name == "session.lock" {
        return Ok(());
    }
    let meta = fs::symlink_metadata(path)?;
    *total = total.saturating_add(meta.len());
    if *total > MAX_UNPACKED || files.len() >= MAX_FILES {
        return Err(Error::new("err.cloudLimit"));
    }
    let mut file = File::open(path)?;
    let mut hash = Sha1::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    files.insert(name, crate::cloud::hex(&hash.finalize()));
    Ok(())
}

/// 计算单个文件的 SHA1，供按文件上传使用。
///
/// - `path`: 本地文件
///
/// # 返回值
///
/// 40 位十六进制 SHA1；文件超过单次解包上限时返回 `err.cloudLimit`
pub fn hash_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > MAX_UNPACKED {
            return Err(Error::new("err.cloudLimit"));
        }
        hasher.update(&buffer[..n]);
    }
    Ok(crate::cloud::hex(&hasher.finalize()))
}

/// 只扫描指定的相对路径，用于实例配置同步。
///
/// - `root`: 实例根目录
/// - `paths`: 相对路径，可以是目录或单个文件；不存在的条目直接跳过
///
/// # 返回值
///
/// 这些路径下的普通文件清单，相对 `root` 且统一用斜杠。
pub fn scan_paths(root: &Path, paths: &[&str]) -> Result<Manifest> {
    regular_root(root)?;
    let mut files = Manifest::new();
    let mut total = 0;
    for item in paths {
        let relative = relative_path(item)?;
        let path = root.join(&relative);
        if !path.try_exists()? {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(Error::new("err.cloudPath"));
        }
        if meta.is_dir() {
            scan_dir(root, &path, &mut files, &mut total)?;
        } else if meta.is_file() {
            insert_file(root, &path, &mut files, &mut total)?;
        }
    }
    validate_manifest(&files)?;
    Ok(files)
}

/// 验证清单中的路径、SHA1 与数量。
///
/// - `manifest`: 来自网络或本地的清单
///
/// # 返回值
///
/// 任一字段非法时返回错误。
pub fn validate_manifest(manifest: &Manifest) -> Result<()> {
    if manifest.len() > MAX_FILES {
        return Err(Error::new("err.cloudLimit"));
    }
    let mut names = HashSet::new();
    for (name, hash) in manifest {
        relative_path(name)?;
        if !names.insert(name.to_lowercase())
            || hash.len() != 40
            || !hash.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err(Error::new("err.cloudProtocol"));
        }
    }
    Ok(())
}

/// 文件夹总大小，拒绝链接。
///
/// - `root`: 要统计的目录
///
/// # 返回值
///
/// 普通文件大小之和，单位字节。
pub fn disk_usage(root: &Path) -> Result<u64> {
    if !root.try_exists()? {
        return Ok(0);
    }
    regular_root(root)?;
    let mut total = 0u64;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            return Err(Error::new("err.cloudPath"));
        }
        total = total.saturating_add(if meta.is_dir() {
            disk_usage(&entry.path())?
        } else {
            meta.len()
        });
    }
    Ok(total)
}

/// 带输出大小限制的 ZIP 写入器。
struct LimitedWriter(Cursor<Vec<u8>>);
impl Write for LimitedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.0.position().saturating_add(data.len() as u64) > MAX_ARCHIVE as u64 {
            return Err(io::Error::other("err.cloudLimit"));
        }
        self.0.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Seek for LimitedWriter {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.0.seek(position)
    }
}

/// 比较源目录与远端清单，生成包含删除清单的增量包。
///
/// - `root`: 源目录
/// - `local`: 源目录清单
/// - `remote`: 目标目录当前清单
///
/// # 返回值
///
/// 没有差异时返回 None，否则返回 ZIP 字节。
pub fn delta(root: &Path, local: &Manifest, remote: &Manifest) -> Result<Option<Vec<u8>>> {
    delta_inner(root, local, remote, true)
}

/// 与 delta 相同，但不重新校验文件哈希
///
/// 调用方刚算过一遍哈希（例如「只上传选中的文件」），这里再读一遍纯属浪费；
/// 代价是打包期间文件被改动不会被发现，由调用方自己保证。
pub fn delta_trusted(
    root: &Path,
    local: &Manifest,
    remote: &Manifest,
) -> Result<Option<Vec<u8>>> {
    delta_inner(root, local, remote, false)
}

/// 与 delta 相同，但文件位置由调用方决定
///
/// 服务端把配置拆成两处存放（游戏目录在 config/，身份文件在实例根），
/// 打包差异时没法只给一个根目录，用这个版本按清单键现算路径。
///
/// - `local`: 源清单
/// - `remote`: 目标目录当前清单
/// - `resolve`: 清单键 → 实际文件路径
///
/// # 返回值
///
/// 没有差异时返回 None，否则返回 ZIP 字节。
pub fn delta_where(
    local: &Manifest,
    remote: &Manifest,
    resolve: impl Fn(&str) -> Result<PathBuf>,
) -> Result<Option<Vec<u8>>> {
    delta_resolved(local, remote, &resolve, true)
}

fn delta_inner(
    root: &Path,
    local: &Manifest,
    remote: &Manifest,
    verify: bool,
) -> Result<Option<Vec<u8>>> {
    delta_resolved(local, remote, &|name| Ok(root.join(relative_path(name)?)), verify)
}

fn delta_resolved(
    local: &Manifest,
    remote: &Manifest,
    resolve: &dyn Fn(&str) -> Result<PathBuf>,
    verify: bool,
) -> Result<Option<Vec<u8>>> {
    validate_manifest(local)?;
    validate_manifest(remote)?;
    let changed: Vec<_> = local
        .iter()
        .filter(|(name, hash)| remote.get(*name) != Some(*hash))
        .collect();
    let deleted: Vec<_> = remote
        .keys()
        .filter(|name| !local.contains_key(*name))
        .collect();
    if changed.is_empty() && deleted.is_empty() {
        return Ok(None);
    }
    let mut zip = ZipWriter::new(LimitedWriter(Cursor::new(Vec::new())));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, hash) in changed {
        let path = resolve(name)?;
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(Error::new("err.cloudPath"));
        }
        zip.start_file(name, options)?;
        let mut file = File::open(path)?;
        let mut hasher = Sha1::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut count = 0u64;
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            count += n as u64;
            if count > MAX_PACKAGE {
                return Err(Error::new("err.cloudLimit"));
            }
            hasher.update(&buffer[..n]);
            zip.write_all(&buffer[..n])?;
        }
        if verify && &crate::cloud::hex(&hasher.finalize()) != hash {
            return Err(Error::new("err.cloudConflict"));
        }
    }
    if !deleted.is_empty() {
        zip.start_file(DELETE_FILE, options)?;
        zip.write_all(&serde_json::to_vec(&deleted)?)?;
    }
    Ok(Some(zip.finish()?.0.into_inner()))
}

/// 已验证的差异包，内容在写磁盘前全部读取完成。
struct Patch {
    /// 新增及修改的文件。
    files: BTreeMap<String, Vec<u8>>,
    /// 相对源目录的待删除文件。
    deleted: Vec<String>,
}

fn unpack(bytes: &[u8]) -> Result<Patch> {
    if bytes.len() > MAX_ARCHIVE {
        return Err(Error::new("err.cloudLimit"));
    }
    let mut zip = ZipArchive::new(Cursor::new(bytes))?;
    if zip.len() > MAX_FILES {
        return Err(Error::new("err.cloudLimit"));
    }
    let mut patch = Patch {
        files: BTreeMap::new(),
        deleted: Vec::new(),
    };
    let mut total = 0u64;
    let mut names = HashSet::new();
    for index in 0..zip.len() {
        let mut item = zip.by_index(index)?;
        let name = item.name()?.trim_end_matches('/').to_string();
        relative_path(&name)?;
        if !names.insert(name.to_lowercase())
            || item
                .unix_mode()
                .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err(Error::new("err.cloudPath"));
        }
        if item.is_dir() {
            continue;
        }
        if item.size() > MAX_PACKAGE.saturating_sub(total) {
            return Err(Error::new("err.cloudLimit"));
        }
        let mut data = Vec::new();
        (&mut item)
            .take(MAX_PACKAGE.saturating_sub(total) + 1)
            .read_to_end(&mut data)?;
        total = total.saturating_add(data.len() as u64);
        if total > MAX_PACKAGE {
            return Err(Error::new("err.cloudLimit"));
        }
        if name == DELETE_FILE {
            patch.deleted = serde_json::from_slice(&data)?;
            if patch.deleted.len() > MAX_FILES {
                return Err(Error::new("err.cloudLimit"));
            }
            for deleted in &patch.deleted {
                relative_path(deleted)?;
            }
        } else if name != "session.lock" {
            patch.files.insert(name, data);
        }
    }
    Ok(patch)
}

/// 把一份目录复制到隔离目录，不复制链接。
///
/// - `source`: 原目录
/// - `target`: 新建目录
///
/// # 返回值
///
/// 文件读取失败时返回错误。
pub fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    fs::create_dir_all(target)?;
    for name in scan(source)?.keys() {
        let relative = relative_path(name)?;
        let destination = target.join(&relative);
        fs::create_dir_all(
            destination
                .parent()
                .ok_or_else(|| Error::new("err.cloudPath"))?,
        )?;
        fs::copy(source.join(relative), destination)?;
    }
    Ok(())
}

/// 删除备份目录里上一次中断的下载留下的中转目录
///
/// - `backup_root`: 备份父目录
fn clear_staging(backup_root: &Path) {
    let Ok(entries) = fs::read_dir(backup_root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(".cloud-stage-")
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// 在备份目录的中转副本上应用差异包，完整成功后整体替换；原目录保留为备份。
///
/// - `target`: 目标存档或配置目录
/// - `bytes`: ZIP 差异包
/// - `backup_root`: 原目录备份的父目录
///
/// # 返回值
///
/// 存在旧目录时返回备份路径；任一步失败不覆盖原目录。
pub fn apply(target: &Path, bytes: &[u8], backup_root: &Path) -> Result<Option<PathBuf>> {
    let patch = unpack(bytes)?;
    let parent = target.parent().ok_or_else(|| Error::new("err.cloudPath"))?;
    fs::create_dir_all(parent)?;
    fs::create_dir_all(backup_root)?;
    // 中转目录放备份目录：建在存档目录里的话，中断留下的目录会被存档列表当成一个存档
    clear_staging(backup_root);
    let staging = backup_root.join(format!(".cloud-stage-{}", Uuid::new_v4()));
    let result = (|| {
        copy_tree(target, &staging)?;
        for name in patch.deleted {
            let path = staging.join(relative_path(&name)?);
            if path.is_file() {
                fs::remove_file(path)?;
            }
        }
        for (name, data) in patch.files {
            let path = staging.join(relative_path(&name)?);
            fs::create_dir_all(path.parent().ok_or_else(|| Error::new("err.cloudPath"))?)?;
            fs::write(path, data)?;
        }
        commit(&staging, target, backup_root)
    })();
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

/// 从磁盘上的 ZIP 应用差异包，条目逐个流式写盘，整包不进内存。
///
/// - `target`: 目标存档或配置目录
/// - `zip`: 已经落盘的 ZIP
/// - `backup_root`: 原目录备份的父目录
///
/// # 返回值
///
/// 存在旧目录时返回备份路径；任一步失败不覆盖原目录。
pub fn apply_file(target: &Path, zip: &Path, backup_root: &Path) -> Result<Option<PathBuf>> {
    let file = File::open(zip)?;
    let mut archive = ZipArchive::new(io::BufReader::new(file))?;
    if archive.len() > MAX_FILES {
        return Err(Error::new("err.cloudLimit"));
    }
    let parent = target.parent().ok_or_else(|| Error::new("err.cloudPath"))?;
    fs::create_dir_all(parent)?;
    fs::create_dir_all(backup_root)?;
    clear_staging(backup_root);
    let staging = backup_root.join(format!(".cloud-stage-{}", Uuid::new_v4()));
    let result = (|| {
        copy_tree(target, &staging)?;
        let mut total = 0u64;
        let mut names = HashSet::new();
        for index in 0..archive.len() {
            let mut item = archive.by_index(index)?;
            let name = item.name()?.trim_end_matches('/').to_string();
            relative_path(&name)?;
            if !names.insert(name.to_lowercase())
                || item
                    .unix_mode()
                    .is_some_and(|mode| mode & 0o170000 == 0o120000)
            {
                return Err(Error::new("err.cloudPath"));
            }
            if item.is_dir() {
                continue;
            }
            if name == DELETE_FILE {
                let mut data = Vec::new();
                (&mut item)
                    .take(MAX_PACKAGE)
                    .read_to_end(&mut data)?;
                let deleted: Vec<String> = serde_json::from_slice(&data)?;
                if deleted.len() > MAX_FILES {
                    return Err(Error::new("err.cloudLimit"));
                }
                for key in deleted {
                    let path = staging.join(relative_path(&key)?);
                    if path.is_file() {
                        fs::remove_file(path)?;
                    }
                }
                continue;
            }
            if name == "session.lock" {
                continue;
            }
            total = total.saturating_add(item.size());
            if total > MAX_UNPACKED {
                return Err(Error::new("err.cloudLimit"));
            }
            let path = staging.join(relative_path(&name)?);
            fs::create_dir_all(path.parent().ok_or_else(|| Error::new("err.cloudPath"))?)?;
            let mut output = File::create(&path)?;
            io::copy(&mut item, &mut output)?;
        }
        commit(&staging, target, backup_root)
    })();
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

/// 把中转目录整体换到目标位置，旧目录留作备份
fn commit(staging: &Path, target: &Path, backup_root: &Path) -> Result<Option<PathBuf>> {
    scan(staging)?;
    let backup = if target.try_exists()? {
        regular_root(target)?;
        let backup = backup_root.join(Uuid::new_v4().to_string());
        fs::rename(target, &backup)?;
        Some(backup)
    } else {
        None
    };
    if let Err(err) = fs::rename(staging, target) {
        if let Some(path) = &backup {
            // 回滚失败时仍保留备份，不删除唯一的旧副本。
            fs::rename(path, target)?;
        }
        return Err(err.into());
    }
    Ok(backup)
}

/// 校验一段 ZIP 能打开且至少有一个条目
///
/// 只读目录结构，不解压：客户端直接把本地存档打好的包传上来时，用它挡掉半截上传。
///
/// - `bytes`: ZIP 字节
///
/// # 返回值
///
/// 能正常打开且非空时返回空结果，否则返回协议错误
pub fn validate_zip(bytes: &[u8]) -> Result<()> {
    let archive = ZipArchive::new(Cursor::new(bytes))?;
    if archive.is_empty() {
        return Err(Error::new("err.cloudProtocol"));
    }
    Ok(())
}

/// 校验磁盘上的 ZIP 能打开且至少有一个条目
///
/// - zip: 已经落盘的 ZIP
pub fn validate_zip_file(zip: &Path) -> Result<()> {
    let file = File::open(zip)?;
    let archive = ZipArchive::new(io::BufReader::new(file))?;
    if archive.is_empty() {
        return Err(Error::new("err.cloudProtocol"));
    }
    Ok(())
}

/// 把一份清单打成完整 ZIP，用于配置同步与备份下载。
///
/// - `root`: 清单对应的目录
/// - `manifest`: 要打包的文件清单
///
/// # 返回值
///
/// ZIP 字节；清单为空时返回缺失错误。
pub fn zip_manifest(root: &Path, manifest: &Manifest) -> Result<Vec<u8>> {
    delta(root, manifest, &Manifest::new())?.ok_or_else(|| Error::new("err.cloudMissing"))
}

/// 把一份清单直接打成 ZIP 写进文件，大存档的历史备份走这里（不进内存）。
///
/// - root: 清单对应的目录
/// - manifest: 要打包的文件清单
/// - target: 目标 ZIP 路径，父目录会自动创建
pub fn zip_manifest_to(root: &Path, manifest: &Manifest, target: &Path) -> Result<()> {
    validate_manifest(manifest)?;
    let parent = target.parent().ok_or_else(|| Error::new("err.cloudPath"))?;
    fs::create_dir_all(parent)?;
    let mut zip = ZipWriter::new(io::BufWriter::new(File::create(target)?));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for name in manifest.keys() {
        let path = root.join(relative_path(name)?);
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(Error::new("err.cloudPath"));
        }
        zip.start_file(name.as_str(), options)?;
        let mut file = File::open(&path)?;
        io::copy(&mut file, &mut zip)?;
    }
    zip.finish()?;
    Ok(())
}

/// 下载应用后把实例身份改回本机
///
/// `game.json` 会跟着云同步走，但里面的 UUID / Name / DirName 属于**本机**：
/// 直接采用云端那份会让实例在重启后换掉 uuid，分组、选中项、实例锁全部对不上。
///
/// - `root`: 实例根目录
/// - `uuid`: 本地实例 UUID
/// - `name`: 本地实例名
/// - `dir`: 本地实例目录名
///
/// # 返回值
///
/// 没有 `game.json` 或字段本来就一致时返回 `Ok(())`
pub fn restore_instance_identity(root: &Path, uuid: &str, name: &str, dir: &str) -> Result<()> {
    let file = root.join(crate::names::names::GAME_FILE);
    if !file.is_file() {
        return Ok(());
    }
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&file)?)?;
    let Some(map) = value.as_object_mut() else {
        return Ok(());
    };
    let mut changed = false;
    for (key, want) in [("UUID", uuid), ("Name", name), ("DirName", dir)] {
        if map.get(key).and_then(|item| item.as_str()) != Some(want) {
            map.insert(key.to_string(), serde_json::Value::String(want.to_string()));
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    let temporary = file.with_extension("identity.tmp");
    fs::write(&temporary, serde_json::to_vec(&value)?)?;
    fs::rename(&temporary, &file)?;
    Ok(())
}

/// 把差异包直接应用到已有目录，只触碰包里列出的文件。
///
/// 实例同步的目录里混着游戏本体与存档，不能整目录替换；被覆盖或删除的旧文件
/// 先复制到 `backup_root/<uuid>/<相对路径>`，需要时可以手工还原。
///
/// - `root`: 目标根目录
/// - `bytes`: 差异包
/// - `backup_root`: 旧文件备份的父目录
///
/// # 返回值
///
/// 有文件被改动时返回本次备份目录，否则返回 `None`。
pub fn apply_scoped(root: &Path, bytes: &[u8], backup_root: &Path) -> Result<Option<PathBuf>> {
    let patch = unpack(bytes)?;
    fs::create_dir_all(root)?;
    let backup = backup_root.join(Uuid::new_v4().to_string());
    let mut touched = false;

    let backup_file = |relative: &str| -> Result<()> {
        let source = root.join(relative_path(relative)?);
        if !source.is_file() {
            return Ok(());
        }
        let target = backup.join(relative_path(relative)?);
        fs::create_dir_all(target.parent().ok_or_else(|| Error::new("err.cloudPath"))?)?;
        fs::copy(&source, &target)?;
        Ok(())
    };

    for name in &patch.deleted {
        let path = root.join(relative_path(name)?);
        if path.is_file() {
            backup_file(name)?;
            fs::remove_file(path)?;
            touched = true;
        }
    }
    for (name, data) in &patch.files {
        let path = root.join(relative_path(name)?);
        if path.exists() {
            backup_file(name)?;
        }
        fs::create_dir_all(path.parent().ok_or_else(|| Error::new("err.cloudPath"))?)?;
        // 先写临时文件再替换，写一半失败不会毁掉原文件
        let temporary = path.with_extension(format!("cloud-{}.tmp", Uuid::new_v4()));
        fs::write(&temporary, data)?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        fs::rename(&temporary, &path)?;
        touched = true;
    }
    Ok(touched.then_some(backup))
}
