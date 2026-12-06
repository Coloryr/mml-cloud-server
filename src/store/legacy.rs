//! 老 worlds 布局的动作：只在读老数据时用到

use super::*;

pub(super) fn handle(store: &mut Store, call: &Call<'_>) -> Result<Reply> {
    let action = call.action;
    let headers = call.headers;
    let body = call.body;
    let account = call.account;
    let quota = call.quota;
    let instance = call.instance;
    // 老布局的 worlds 只在读旧数据时需要，没人写就不建目录；写的时候各自补
    let worlds = instance.join("worlds");
    if action == "getworldlist" {
        // 列表只查缓存：扫目录与算哈希都在第一次读或写入时做过了
        let mut list = Vec::new();
        let saves = store.saves_of(&instance)?;
        for (save_uuid, meta) in saves.iter() {
            let backups = store.backups_of(&instance, save_uuid)?.len() as u32;
            list.push(World {
                uuid: save_uuid.clone(),
                name: if meta.info.name.is_empty() {
                    save_uuid.clone()
                } else {
                    meta.info.name.clone()
                },
                time: meta.info.time.clone(),
                icon: meta.icon.clone(),
                files: Manifest::new(),
                file_count: meta.files.len() as u32,
                size: meta.info.size,
                backups,
            });
        }
        // 老布局（worlds/<sha1>）还有数据时一并列出，老客户端读到的东西不变
        if let Ok(entries) = fs::read_dir(&worlds) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    list.push(store.world(&instance, &entry.path())?);
                }
            }
        }
        list.sort_by(|a, b| a.name.cmp(&b.name));
        return Ok(Reply::Json(json!({"res":100,"list":list})));
    }
    let name = name(headers)?;
    let world_key = sha1(name.as_bytes());
    let target = worlds.join(&world_key);
    let files = target.join("files");
    let backup_root = instance.join("backups").join(&world_key);
    match action {
        "getworldfiles" => {
            if !target.is_dir() {
                return Err(Error::new("err.cloudMissing"));
            }
            Ok(Reply::Json(
                json!({"res":100,"list":archive::scan(&files)?}),
            ))
        }
        "getworldbackups" => {
            if !target.is_dir() {
                return Err(Error::new("err.cloudMissing"));
            }
            Ok(Reply::Json(json!({
                "res": 100,
                "list": store.backups(&backup_root)?,
            })))
        }
        "putworldbackup" => {
            if !target.is_dir() {
                return Err(Error::new("err.cloudMissing"));
            }
            let stage = store.staging()?;
            let backup = stage.0.join("backup");
            let upload = body.path(&stage.0.join("body.zip"))?;
            archive::apply_file(
                &backup.join("files"),
                &upload,
                &stage.0.join("apply-backup"),
            )?;
            let manifest = archive::scan(&backup.join("files"))?;
            if manifest.is_empty() {
                return Err(Error::new("err.cloudArchive"));
            }
            let info = BackupMeta {
                time: Utc::now().to_rfc3339(),
                note: text(headers, "note")?,
                files: manifest,
            };
            fs::write(backup.join("backup.json"), serde_json::to_vec(&info)?)?;
            store.check_quota(&account, quota, 0, archive::disk_usage(&backup)?)?;
            let id = Uuid::new_v4();
            let dest = backup_root.join(id.to_string());
            fs::create_dir_all(&backup_root)?;
            store.replace(&stage, &backup, &dest)?;
            let saved = dest.join("files");
            Ok(Reply::Json(json!({"res":100,"backup":{
                "Id": id.to_string(),
                "Time": info.time,
                "Note": info.note,
                "Size": archive::disk_usage(&saved)?,
                "Files": info.files.len(),
                "Icon": icon(&saved)?,
            }})))
        }
        "pullworldbackup" => {
            let (dir, info) = store.backup(&backup_root, &text(headers, "backup")?)?;
            // 元数据丢失时按缺失处理，不能拿空清单去删本地存档
            if info.files.is_empty() {
                return Err(Error::new("err.cloudMissing"));
            }
            // 老客户端不带本地清单，按空清单返回整包，与旧行为一致
            let local: Manifest = if body.is_empty() {
                Manifest::new()
            } else {
                serde_json::from_slice(&body.read()?)?
            };
            match archive::delta(&dir.join("files"), &info.files, &local)? {
                Some(bytes) => Ok(Reply::Zip(bytes)),
                None => Ok(ok()),
            }
        }
        "deleteworldbackup" => {
            let (dir, _) = store.backup(&backup_root, &text(headers, "backup")?)?;
            fs::remove_dir_all(dir)?;
            store.invalidate_usage(&account);
            Ok(ok())
        }
        "putworld" => {
            // 只有真要写老布局时才建目录
            fs::create_dir_all(&worlds)?;
            let current = archive::scan(&files)?;
            if let Some(expected) = headers.get("if-match").and_then(|v| v.to_str().ok())
                && expected != revision(&current)
            {
                return Err(Error::new("err.cloudConflict"));
            }
            let stage = store.staging()?;
            let new_world = stage.0.join("world");
            archive::copy_tree(&files, &new_world.join("files"))?;
            let upload = body.path(&stage.0.join("body.zip"))?;
            archive::apply_file(&new_world.join("files"), &upload, &stage.0.join("backup"))?;
            let info = World {
                uuid: String::new(),
                name,
                time: Utc::now().to_rfc3339(),
                icon: String::new(),
                files: Manifest::new(),
                file_count: 0,
                size: 0,
                backups: 0,
            };
            fs::write(new_world.join("world.json"), serde_json::to_vec(&info)?)?;
            store.check_quota(
                &account,
                quota,
                archive::disk_usage(&target)?,
                archive::disk_usage(&new_world)?,
            )?;
            store.replace(&stage, &new_world, &target)?;
            Ok(ok())
        }
        "pullworld" => {
            if !target.is_dir() {
                return Err(Error::new("err.cloudMissing"));
            }
            let local: Manifest = serde_json::from_slice(&body.read()?)?;
            let current = archive::scan(&files)?;
            match archive::delta(&files, &current, &local)? {
                Some(bytes) => Ok(Reply::Zip(bytes)),
                None => Ok(Reply::Json(json!({"res":103}))),
            }
        }
        "deleteworld" => {
            if !target.is_dir() {
                return Err(Error::new("err.cloudMissing"));
            }
            fs::remove_dir_all(target)?;
            if backup_root.is_dir() {
                fs::remove_dir_all(&backup_root)?;
            }
            store.invalidate_usage(&account);
            Ok(ok())
        }
        _ => Err(Error::new("err.cloudProtocol")),
    }
}

impl Store {
    fn world(&self, instance: &Path, path: &Path) -> Result<World> {
        let mut world: World = serde_json::from_slice(&fs::read(path.join("world.json"))?)?;
        let files = path.join("files");
        world.files = archive::scan(&files)?;
        world.file_count = world.files.len() as u32;
        world.size = archive::disk_usage(&files)?;
        let key = path.file_name().unwrap_or_default();
        world.backups = Self::backup_count(&instance.join("backups").join(key));
        world.icon = icon(&files)?;
        Ok(world)
    }

    fn backup_count(dir: &Path) -> u32 {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| {
                        entry.file_type().is_ok_and(|kind| kind.is_dir())
                            && Uuid::parse_str(&entry.file_name().to_string_lossy()).is_ok()
                    })
                    .count() as u32
            })
            .unwrap_or(0)
    }

    fn backups(&self, dir: &Path) -> Result<Vec<Value>> {
        let mut list = Vec::new();
        if !dir.is_dir() {
            return Ok(list);
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir()
                || Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err()
            {
                continue;
            }
            let meta: BackupMeta = load(&entry.path().join("backup.json"))?;
            let files = entry.path().join("files");
            list.push(json!({
                "Id": entry.file_name().to_string_lossy(),
                "Time": meta.time,
                "Note": meta.note,
                "Size": archive::disk_usage(&files)?,
                "Files": meta.files.len(),
                "Icon": icon(&files)?,
            }));
        }
        list.sort_by(|left, right| {
            right["Time"]
                .as_str()
                .unwrap_or("")
                .cmp(left["Time"].as_str().unwrap_or(""))
        });
        Ok(list)
    }

    fn backup(&self, root: &Path, id: &str) -> Result<(PathBuf, BackupMeta)> {
        let id = Uuid::parse_str(id).map_err(|_| Error::new("err.cloudPath"))?;
        let dir = root.join(id.to_string());
        if !dir.is_dir() {
            return Err(Error::new("err.cloudMissing"));
        }
        let meta: BackupMeta = load(&dir.join("backup.json"))?;
        Ok((dir, meta))
    }
}
