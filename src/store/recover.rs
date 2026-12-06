//! 启动时的一次性工作：布局迁移、中断恢复、原子替换

use super::*;

impl Store {
    pub(crate) fn new(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        archive::disk_usage(root)?;
        let lock = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(root.join(".lock"))?;
        lock.try_lock().map_err(|_| Error::new("err.cloudBusy"))?;
        fs::create_dir_all(root.join("accounts"))?;
        fs::create_dir_all(root.join("staging"))?;
        let mut store = Self {
            root: root.to_path_buf(),
            _lock: lock,
            usage: std::collections::HashMap::new(),
            meta: Meta::default(),
        };
        store.recover()?;
        store.migrate_configs();
        store.migrate_layout();
        store.drop_empty_worlds();
        // 启动时把各账号的用量算好：万级文件要一两秒，别让第一次状态查询等这么久
        store.warm_usage();
        Ok(store)
    }

    /// 清掉老布局留下的空 `worlds` 目录
    ///
    /// 存档早就按 UUID 收在 `saves/` 下，`worlds/` 只在读旧的 ColorMC 数据时才用；
    /// 里面没有东西就是一个空壳，留着只会让人以为有两套存档目录。
    fn drop_empty_worlds(&self) {
        let Ok(accounts) = fs::read_dir(self.root.join("accounts")) else {
            return;
        };
        for account in accounts.flatten() {
            let Ok(instances) = fs::read_dir(account.path()) else {
                continue;
            };
            for instance in instances.flatten() {
                let worlds = instance.path().join("worlds");
                let empty = fs::read_dir(&worlds)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false);
                if empty {
                    let _ = fs::remove_dir(&worlds);
                }
            }
        }
    }

    /// 把旧布局迁成实例根镜像
    ///
    /// 老数据把配置放在 `config/`（更早还有 `config/files/`）、模组本体放在 `files/`
    /// （更早是 `files/.minecraft/`）；新布局里清单键就是实例相对路径，文件直接在实例根。
    /// 每次启动都跑，同名文件一律保留已有的一份，失败不致命。
    fn migrate_layout(&self) {
        let Ok(accounts) = fs::read_dir(self.root.join("accounts")) else {
            return;
        };
        for account in accounts.flatten() {
            let Ok(instances) = fs::read_dir(account.path()) else {
                continue;
            };
            for instance in instances.flatten() {
                if !instance.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let dir = instance.path();
                // 配置：config/files/* 提到 config/*，清单提到实例根
                let config = dir.join(CONFIG_DIR);
                let nested = config.join("files");
                if nested.is_dir() {
                    move_tree(&nested, &config);
                    remove_empty_tree(&nested);
                }
                let old_manifest = config.join(CONFIG_MANIFEST);
                if old_manifest.is_file() && !dir.join(CONFIG_MANIFEST).exists() {
                    let _ = fs::rename(&old_manifest, dir.join(CONFIG_MANIFEST));
                }
                // 身份文件曾在 config 目录里，现在直接在实例根
                for name in IDENTITY_FILES {
                    let source = config.join(name);
                    if source.is_file() && !dir.join(name).exists() {
                        let _ = fs::rename(&source, dir.join(name));
                    }
                }
                // 更早的 files-meta/
                let old_meta = dir.join("files-meta");
                if old_meta.is_dir() {
                    for (from, to) in [
                        ("manifest.json", MODS_MANIFEST),
                        ("modfileinfo.json", MODINFO_FILE),
                    ] {
                        let source = old_meta.join(from);
                        if source.is_file() && !dir.join(to).exists() {
                            let _ = fs::rename(&source, dir.join(to));
                        }
                    }
                    let _ = fs::remove_dir_all(&old_meta);
                }
                // 中间布局：mods/files + mods/*.json
                let mods = dir.join("mods");
                let mod_files = mods.join("files");
                let files = dir.join(MODS_DIR);
                if mod_files.is_dir() {
                    if files.is_dir() {
                        move_tree(&mod_files, &files);
                        remove_empty_tree(&mod_files);
                    } else {
                        let _ = fs::rename(&mod_files, &files);
                    }
                }
                for (from, to) in [
                    ("manifest.json", MODS_MANIFEST),
                    ("modfileinfo.json", MODINFO_FILE),
                ] {
                    let source = mods.join(from);
                    if source.is_file() && !dir.join(to).exists() {
                        let _ = fs::rename(&source, dir.join(to));
                    }
                }
                remove_empty_tree(&mods);
                // 最老的布局把模组放在 files/.minecraft/ 下：先并进 files/，再和 files/* 一起上提
                let game_dir = files.join(crate::names::names::GAME_DIR);
                if game_dir.is_dir() {
                    move_tree(&game_dir, &files);
                    remove_empty_tree(&game_dir);
                }
                // 配置项回到实例根：`.minecraft` 与实例根级的 libraries / patches
                for name in [crate::names::names::GAME_DIR, "libraries", "patches"] {
                    let source = config.join(name);
                    if source.try_exists().unwrap_or(false) {
                        move_tree(&source, &dir.join(name));
                    }
                }
                remove_empty_tree(&config);
                // 模组本体回到实例根：files/mods → mods、files/resourcepacks → resourcepacks
                move_tree(&files, &dir);
                remove_empty_tree(&files);
            }
        }
    }

    /// 把旧版单文件 config.zip 迁成可做差异更新的目录。    ///
    /// 迁移失败时保留原压缩包，下一次启动再试，不影响其它实例。
    fn migrate_configs(&self) {
        let Ok(accounts) = fs::read_dir(self.root.join("accounts")) else {
            return;
        };
        for account in accounts.flatten() {
            if !account.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(instances) = fs::read_dir(account.path()) else {
                continue;
            };
            for instance in instances.flatten() {
                if !instance.file_type().is_ok_and(|kind| kind.is_dir())
                    || Uuid::parse_str(&instance.file_name().to_string_lossy()).is_err()
                {
                    continue;
                }
                let zip = instance.path().join("config.zip");
                if !zip.is_file() {
                    continue;
                }
                let dir = instance.path().join("config");
                let files = dir.join("files");
                let migrated = (|| -> Result<()> {
                    fs::create_dir_all(&files)?;
                    let bytes = fs::read(&zip)?;
                    archive::apply(&files, &bytes, &instance.path().join("migrate-backup"))?;
                    let meta = ConfigMeta {
                        time: Utc::now().to_rfc3339(),
                        files: archive::scan(&files)?,
                        size: archive::disk_usage(&files)?,
                    };
                    fs::write(dir.join("config.json"), serde_json::to_vec(&meta)?)?;
                    Ok(())
                })();
                if migrated.is_ok() {
                    let _ = fs::remove_file(zip);
                }
            }
        }
    }

    fn recover(&self) -> Result<()> {
        for entry in fs::read_dir(self.root.join("staging"))? {
            let path = entry?.path();
            // 已隔离的坏事务不再重试，避免每次启动都失败一次
            if path.extension().and_then(|ext| ext.to_str()) == Some("broken") {
                continue;
            }
            let error = match self.recover_staging(&path) {
                Ok(()) => continue,
                Err(error) => error,
            };
            // 单个坏事务不能拖垮整个服务：改名隔离并保留旧副本，继续恢复其它目录
            let broken = path.with_extension("broken");
            let kept = match fs::rename(&path, &broken) {
                Ok(()) => broken,
                Err(_) => path,
            };
            Self::log_recovery(&self.root, &kept, &error);
        }
        Self::recover_metadata(&self.root.join("accounts"))?;
        Ok(())
    }

    /// 恢复一个事务目录：先把旧副本放回目标，再清理目录。
    fn recover_staging(&self, path: &Path) -> Result<()> {
        if path.join("transaction.json").exists() {
            let transaction: Transaction =
                serde_json::from_slice(&fs::read(path.join("transaction.json"))?)?;
            let relative = Self::transaction_path(&transaction.target)?;
            let target = self.root.join(relative);
            let old = path.join("old");
            if !target.exists() && old.exists() {
                fs::rename(&old, &target)?;
            }
        }
        remove(path)?;
        Ok(())
    }

    /// 恢复失败时写日志；服务端没有启动日志系统，这里按需初始化一次。
    fn log_recovery(root: &Path, path: &Path, error: &Error) {
        static LOG: Once = Once::new();
        LOG.call_once(|| {
            let dir = root.join("logs");
            let _ = fs::create_dir_all(&dir);
            // 日志起不来也要继续恢复，不能因为记日志失败再挂一次
            let _ = crate::log::start(dir);
        });
        let detail = if error.detail.is_empty() {
            error.key.to_string()
        } else {
            error.detail.clone()
        };
        crate::log::error_type(ErrorType::FileSystemError(FileSystemErrorData {
            path: path.to_path_buf(),
            error: detail,
        }));
    }

    pub(super) fn transaction_path(value: &str) -> Result<PathBuf> {
        let relative = archive::relative_path(value)?;
        let parts: Vec<_> = value.split('/').collect();
        let digest = |s: &str| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit());
        let allowed = match parts.len() {
            4 => parts[3] == "config" || parts[3] == "config.zip",
            5 => parts[3] == "worlds" && digest(parts[4]),
            6 => parts[3] == "backups" && digest(parts[4]) && Uuid::parse_str(parts[5]).is_ok(),
            7 => {
                parts[3] == "worlds"
                    && digest(parts[4])
                    && parts[5] == "backups"
                    && Uuid::parse_str(parts[6]).is_ok()
            }
            _ => false,
        };
        if parts.len() < 4
            || parts[0] != "accounts"
            || !digest(parts[1])
            || Uuid::parse_str(parts[2]).is_err()
            || !allowed
        {
            return Err(Error::new("err.cloudPath"));
        }
        Ok(relative)
    }

    fn recover_metadata(accounts: &Path) -> Result<()> {
        // 只处理账号下实例这一层，存档内允许出现同名文件。
        for account in fs::read_dir(accounts)? {
            let account = account?;
            if !account.file_type()?.is_dir() {
                continue;
            }
            for instance in fs::read_dir(account.path())? {
                let instance = instance?;
                if !instance.file_type()?.is_dir()
                    || Uuid::parse_str(&instance.file_name().to_string_lossy()).is_err()
                {
                    continue;
                }
                let target = instance.path().join("instance.json");
                let old = target.with_extension("json.old");
                if old.exists() {
                    if !target.exists() {
                        fs::rename(&old, &target)?;
                    } else {
                        fs::remove_file(&old)?;
                    }
                }
                let pending = target.with_extension("json.new");
                if pending.exists() {
                    fs::remove_file(pending)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn replace(&self, stage: &Staging, source: &Path, target: &Path) -> Result<()> {
        let transaction = Transaction {
            target: target
                .strip_prefix(&self.root)
                .map_err(|_| Error::new("err.cloudPath"))?
                .to_str()
                .ok_or_else(|| Error::new("err.cloudPath"))?
                .replace('\\', "/"),
        };
        let mut marker = File::create(stage.0.join("transaction.json"))?;
        use std::io::Write;
        marker.write_all(&serde_json::to_vec(&transaction)?)?;
        marker.sync_all()?;
        let old = stage.0.join("old");
        if target.exists() {
            fs::rename(target, &old)?;
        }
        if let Err(error) = fs::rename(source, target) {
            if old.exists() {
                fs::rename(&old, target)?;
            }
            fs::remove_file(stage.0.join("transaction.json"))?;
            return Err(error.into());
        }
        // 新副本已提交，启动恢复会清理未删完的旧目录。
        remove(&old)?;
        fs::remove_file(stage.0.join("transaction.json"))?;
        Ok(())
    }

    pub(super) fn staging(&self) -> Result<Staging> {
        let path = self.root.join("staging").join(Uuid::new_v4().to_string());
        fs::create_dir_all(&path)?;
        Ok(Staging(path))
    }
}
