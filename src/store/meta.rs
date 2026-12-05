//! 元数据缓存：存档清单、配置、备份表与实例状态
//!
//! 读请求只查这里，写入路径负责更新；不在缓存里时现读一次目录。

use super::*;

impl Store {
    /// 实例目录名，作为缓存的键
    pub(super) fn key_of(instance: &Path) -> String {
        instance
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    /// 取实例状态；不在缓存里就现读一次
    pub(super) fn instance_of(&mut self, path: &Path) -> Result<Arc<Instance>> {
        let key = path.to_string_lossy().to_string();
        if let Some(meta) = self.meta.instances.get(&key) {
            return Ok(meta.clone());
        }
        let meta: Arc<Instance> = Arc::new(load::<Instance>(path)?);
        self.meta.instances.insert(key, meta.clone());
        Ok(meta)
    }

    /// 覆盖实例状态
    pub(super) fn set_instance(&mut self, path: &Path, meta: &Instance) {
        self.meta
            .instances
            .insert(path.to_string_lossy().to_string(), Arc::new(meta.clone()));
    }

    /// 取实例的配置元数据；不在缓存里就现读一次
    pub(super) fn config_meta(&mut self, instance: &Path) -> Result<Arc<ConfigMeta>> {
        let key = Self::key_of(instance);
        if let Some(meta) = self.meta.config.get(&key) {
            return Ok(meta.clone());
        }
        let meta: Arc<ConfigMeta> = Arc::new(load::<ConfigMeta>(&instance.join(CONFIG_MANIFEST))?);
        self.meta.config.insert(key, meta.clone());
        Ok(meta)
    }

    /// 覆盖实例的配置元数据
    pub(super) fn set_config_meta(&mut self, instance: &Path, meta: ConfigMeta) {
        self.meta
            .config
            .insert(Self::key_of(instance), Arc::new(meta));
    }

    /// 取实例的存档表；不在缓存里就扫一次
    pub(super) fn saves_of(
        &mut self,
        instance: &Path,
    ) -> Result<Arc<BTreeMap<String, Arc<SaveMeta>>>> {
        let key = Self::key_of(instance);
        if let Some(index) = self.meta.saves.get(&key) {
            return Ok(index.clone());
        }
        let index = Arc::new(Self::read_saves(instance)?);
        self.meta.saves.insert(key, index.clone());
        Ok(index)
    }

    /// 把一份存档的元数据放进缓存
    pub(super) fn cache_save(&mut self, instance: &Path, uuid: &str, meta: SaveMeta) {
        let key = Self::key_of(instance);
        let index = self
            .meta
            .saves
            .entry(key)
            .or_insert_with(|| Arc::new(BTreeMap::new()));
        Arc::make_mut(index).insert(uuid.to_string(), Arc::new(meta));
    }

    /// 刷新一份存档的缓存，存档已经不存在时删掉
    pub(super) fn refresh_save(&mut self, instance: &Path, uuid: &str) -> Result<()> {
        let entry = Self::read_save(instance, uuid)?;
        let key = Self::key_of(instance);
        let index = self
            .meta
            .saves
            .entry(key)
            .or_insert_with(|| Arc::new(BTreeMap::new()));
        match entry {
            Some(meta) => {
                Arc::make_mut(index).insert(uuid.to_string(), Arc::new(meta));
            }
            None => {
                Arc::make_mut(index).remove(uuid);
            }
        }
        Ok(())
    }

    /// 丢掉一份存档的缓存
    pub(super) fn drop_save(&mut self, instance: &Path, uuid: &str) {
        let key = Self::key_of(instance);
        if let Some(index) = self.meta.saves.get_mut(&key) {
            Arc::make_mut(index).remove(uuid);
        }
    }

    /// 删掉整个实例的缓存
    pub(super) fn drop_instance(&mut self, instance: &Path) {
        let key = Self::key_of(instance);
        self.meta.config.remove(&key);
        if let Some(index) = self.meta.saves.remove(&key) {
            for uuid in index.keys() {
                self.meta.backups.remove(&format!("{key}/{uuid}"));
            }
        }
        self.meta
            .instances
            .remove(&instance.join("instance.json").to_string_lossy().to_string());
    }

    /// 取一份存档的历史备份；不在缓存里就现读一次
    pub(super) fn backups_of(
        &mut self,
        instance: &Path,
        uuid: &str,
    ) -> Result<Arc<Vec<BackupInfo>>> {
        let key = format!("{}/{uuid}", Self::key_of(instance));
        if let Some(list) = self.meta.backups.get(&key) {
            return Ok(list.clone());
        }
        let list = Arc::new(Self::read_backups(instance, uuid)?);
        self.meta.backups.insert(key, list.clone());
        Ok(list)
    }

    /// 重读一份存档的历史备份
    pub(super) fn refresh_backups(&mut self, instance: &Path, uuid: &str) -> Result<()> {
        let list = Arc::new(Self::read_backups(instance, uuid)?);
        let key = format!("{}/{uuid}", Self::key_of(instance));
        self.meta.backups.insert(key, list);
        Ok(())
    }

    /// 丢掉一份存档的历史备份缓存
    pub(super) fn drop_backups(&mut self, instance: &Path, uuid: &str) {
        let key = format!("{}/{uuid}", Self::key_of(instance));
        self.meta.backups.remove(&key);
    }

    /// 扫一遍实例下的全部存档
    pub(super) fn read_saves(instance: &Path) -> Result<BTreeMap<String, Arc<SaveMeta>>> {
        let mut map = BTreeMap::new();
        let Ok(entries) = fs::read_dir(instance.join("saves")) else {
            return Ok(map);
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if Uuid::parse_str(&name).is_err() {
                continue;
            }
            if let Some(meta) = Self::read_save(instance, &name)? {
                map.insert(name, Arc::new(meta));
            }
        }
        Ok(map)
    }

    /// 读一份存档的元数据；既没有文件也没有备份时返回 None
    pub(super) fn read_save(instance: &Path, uuid: &str) -> Result<Option<SaveMeta>> {
        let dir = instance.join("saves").join(uuid);
        let files = dir.join("files");
        // 只传过历史备份、还没传过存档的记录也要列出来
        if !files.is_dir() && Self::read_backups(instance, uuid)?.is_empty() {
            return Ok(None);
        }
        let mut info: SaveInfo = load(&dir.join("save.json"))?;
        let manifest = if files.is_dir() {
            archive::scan(&files)?
        } else {
            Manifest::new()
        };
        // 老数据没记体积：算一次写回去，之后只查缓存
        if info.size == 0 && files.is_dir() {
            info.size = archive::disk_usage(&files).unwrap_or(0);
            let _ = save(&dir.join("save.json"), &info);
        }
        Ok(Some(SaveMeta {
            info,
            files: manifest,
            icon: icon(&files).unwrap_or_default(),
        }))
    }

    /// 读一份存档下的历史备份
    pub(super) fn read_backups(instance: &Path, uuid: &str) -> Result<Vec<BackupInfo>> {
        let dir = instance.join("backup").join("saves").join(uuid);
        let Ok(entries) = fs::read_dir(&dir) else {
            return Ok(Vec::new());
        };
        let mut list = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(".zip") {
                continue;
            }
            let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            // 时间与备注写在同名的 .json 里，没有时退回文件修改时间
            let sidecar = dir.join(format!("{}.json", name.trim_end_matches(".zip")));
            let meta: Value = fs::read(&sidecar)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            let time = meta["Time"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| {
                    entry
                        .metadata()
                        .ok()
                        .and_then(|meta| meta.modified().ok())
                        .map(|time| chrono::DateTime::<Utc>::from(time).to_rfc3339())
                        .unwrap_or_default()
                });
            let note = meta["Note"].as_str().unwrap_or_default().to_string();
            list.push(BackupInfo {
                name,
                size,
                time,
                note,
            });
        }
        list.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(list)
    }
}
